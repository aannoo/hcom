#!/usr/bin/env bash
# Synthetic reproduction of "database is locked" for hcom (Linux only).
#
#   run.sh --label L --bin BIN --seats N --secs S --scratch DIR
#          [--stall shim|io] [--stall-ms 15] [--spike-ms 1000] [--warmup 60]
#          [--seed 241] [--stagger 0.5]
#
# Starts N simulated Claude seats (the real `hcom pty claude` loop on a dummy
# tool, plus an emulated mod poller each) against a generated database under
# DIR, sends a message every 20 s round-robin, and counts `database is locked`
# in the measured slice. Output (last line):
#   RESULT label= bin_sha= seats= secs= stall_ms= locked= modpoll_fail= stale= fsyncs=
# Exit: 0 ok, 3 guard refused, 2 stressor ineffective (see README.md).
set -u

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
LABEL="" BIN="" SEATS="" SECS="" SCRATCH="" STALL=shim STALL_MS=15 SPIKE_MS=1000 WARMUP=60 SEED=241 STAGGER=0.5
while [ $# -gt 0 ]; do
    case $1 in
        --label) LABEL=$2; shift 2 ;;
        --bin) BIN=$2; shift 2 ;;
        --seats) SEATS=$2; shift 2 ;;
        --secs) SECS=$2; shift 2 ;;
        --scratch) SCRATCH=$2; shift 2 ;;
        --stall) STALL=$2; shift 2 ;;
        --stall-ms) STALL_MS=$2; shift 2 ;;
        --spike-ms) SPIKE_MS=$2; shift 2 ;;
        --warmup) WARMUP=$2; shift 2 ;;
        --seed) SEED=$2; shift 2 ;;
        --stagger) STAGGER=$2; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 64 ;;
    esac
done
for v in LABEL BIN SEATS SECS SCRATCH; do
    [ -n "${!v}" ] || { echo "missing --$(echo "$v" | tr 'A-Z' 'a-z')" >&2; exit 64; }
done

refuse() { echo "REFUSED: $*" >&2; exit 3; }

# The label becomes a directory name that is later deleted: one plain path
# component only (no '/', no '..', not empty, no leading '-' or '.').
case $LABEL in
    "" | -* | .* | *[!A-Za-z0-9._-]* | *..*) refuse "--label must be one path component of [A-Za-z0-9._-] not starting with '-' or '.'" ;;
esac

# ---- guards ----------------------------------------------------------------
[ "$(uname -s)" = Linux ] || refuse "Linux only (LD_PRELOAD, /proc)"
[ -z "${HCOM_TEST_DB_NOSYNC:-}" ] || refuse "HCOM_TEST_DB_NOSYNC is set: not production durability"
[ -x "$BIN" ] || refuse "binary not executable: $BIN"
case $(readlink -f "$BIN") in
    */target/debug/* | */deps/*) refuse "debug/test binary: synchronous is forced OFF under cfg!(test)" ;;
esac
ldd "$BIN" 2>&1 | grep -q "not a dynamic executable" && refuse "binary is not dynamic: LD_PRELOAD cannot reach it"
[ "$STALL" = shim ] || [ "$STALL" = io ] || refuse "--stall must be shim or io"

mkdir -p "$SCRATCH" || refuse "cannot create scratch"
SCRATCH=$(cd "$SCRATCH" && pwd -P)
RUN=$SCRATCH/$LABEL
REAL_HOME=$(getent passwd "$(id -u)" | cut -d: -f6)
case $RUN in "$REAL_HOME/.hcom"*) refuse "scratch is inside the real hcom dir" ;; esac
if [ -d "$REAL_HOME/.hcom" ]; then
    # Directory metadata only; nothing under it is read.
    [ "$(stat -c %d "$SCRATCH")" != "$(stat -c %d "$REAL_HOME/.hcom")" ] ||
        refuse "scratch is on the same filesystem as the real hcom dir"
fi
[ "$STALL" = shim ] || refuse "--stall io is not implemented: a disk stressor would also stall anything sharing the disk; use the shim"
if [ "$(df --output=target "$SCRATCH" | tail -1)" = /dev/shm ] || [ "$(stat -f -c %T "$SCRATCH")" = tmpfs ]; then
    avail_kb=$(awk '/MemAvailable/ {print $2}' /proc/meminfo)
    [ "$avail_kb" -ge 2097152 ] || refuse "tmpfs scratch with MemAvailable < 2 GB"
else
    free_kb=$(df --output=avail -k "$SCRATCH" | tail -1)
    [ "$free_kb" -ge 2097152 ] || refuse "scratch filesystem has < 2 GB free"
fi

# Resolved containment check before anything is deleted.
[ "$(dirname "$RUN")" = "$SCRATCH" ] && [ ! -L "$RUN" ] || refuse "run dir $RUN is not a direct, non-symlink child of scratch"
rm -rf "$RUN"
mkdir -p "$RUN/home" "$RUN/hcom"
export HOME="$RUN/home" HCOM_DIR="$RUN/hcom"
case $HCOM_DIR in "$SCRATCH"/*) ;; *) refuse "HCOM_DIR not under scratch" ;; esac
BIN_SHA=$(sha256sum "$BIN" | cut -c1-8)

# ---- shim ------------------------------------------------------------------
SHIM=$RUN/fsync_stall.so
cc -O2 -fPIC -shared -o "$SHIM" "$HERE/fsync_stall.c" -ldl || refuse "cannot build the fsync shim"
export FSYNC_COUNT_FILE=$RUN/fsync.count FSYNC_STALL_MS=$STALL_MS FSYNC_SPIKE_MS=$SPIKE_MS
head -c 8 /dev/zero >"$FSYNC_COUNT_FILE"
fsyncs_now() {
    local v
    v=$(od -An -t u8 -N 8 "$FSYNC_COUNT_FILE" 2>/dev/null | tr -d ' ')
    echo "${v:-0}"
}

# Self-test: an fsync on a file named hcom.db must be intercepted and counted.
before=$(fsyncs_now)
LD_PRELOAD=$SHIM python3 -I -c "
import os, sys
fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT)
os.write(fd, b'x'); os.fsync(fd); os.close(fd)" "$RUN/hcom.db"
rm -f "$RUN/hcom.db"
[ "$(fsyncs_now)" -gt "$before" ] || refuse "shim self-test intercepted 0 fsyncs"

# ---- cleanup trap ----------------------------------------------------------
TMUX_SOCK=repro-$LABEL
PIDS=()
POLL_PIDS=()
cleanup() {
    touch "$RUN/stop"
    tmux -L "$TMUX_SOCK" kill-server 2>/dev/null
    # The wrappers forward TERM to the command they are running (see
    # modpoll-loop.sh and the sender below), then we wait for them.
    for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
    wait 2>/dev/null
}
# Cleanup runs once, on EXIT; a signal only has to end the script.
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ---- database --------------------------------------------------------------
python3 -I "$HERE/gen_db.py" --bin "$BIN" --seats "$SEATS" --seed "$SEED" || { echo "gen_db failed" >&2; exit 1; }

# ---- seats -----------------------------------------------------------------
tmux -L "$TMUX_SOCK" -f /dev/null new-session -d -s main "sleep 100000" || { echo "tmux failed" >&2; exit 1; }
for k in $(seq 1 "$SEATS"); do
    cmd=$(printf 'exec env HOME=%q HCOM_DIR=%q HCOM_CLAUDE_DELIVERY=native HCOM_INSTANCE_NAME=sim%s HCOM_PROCESS_ID=proc-sim%s LD_PRELOAD=%q FSYNC_COUNT_FILE=%q FSYNC_STALL_MS=%q FSYNC_SPIKE_MS=%q nice -n 10 %q pty claude --hcom-tool-path %q' \
        "$HOME" "$HCOM_DIR" "$k" "$k" "$SHIM" "$FSYNC_COUNT_FILE" "$STALL_MS" "$SPIKE_MS" "$BIN" "$HERE/dummy-tool.sh")
    tmux -L "$TMUX_SOCK" new-window -d -n "sim$k" "$cmd"
    sleep "$STAGGER"   # a simultaneous start makes the pty spawns themselves hit "database is locked"
done
for k in $(seq 1 "$SEATS"); do
    LD_PRELOAD=$SHIM nice -n 10 "$HERE/modpoll-loop.sh" "$BIN" "$k" "$RUN" &
    PIDS+=($!)
    POLL_PIDS+=($!)
    sleep "$STAGGER"
done

SEND_ERR=$RUN/send.err
: >"$SEND_ERR"
(
    child=""
    trap '[ -z "$child" ] || kill "$child" 2>/dev/null; exit 143' TERM INT
    n=0
    while [ ! -e "$RUN/stop" ]; do
        k=$(( n % SEATS + 1 ))
        LD_PRELOAD=$SHIM "$BIN" send --from repro "@sim$k" -- "load $n" >/dev/null 2>>"$SEND_ERR" &
        child=$!
        if wait "$child"; then
            date +%s >>"$RUN/send_ok"
        fi
        n=$((n + 1))
        sleep 20 &
        child=$!
        wait "$child"
    done
) &
PIDS+=($!)

# ---- measure ---------------------------------------------------------------
LOG=$HCOM_DIR/.tmp/logs/hcom.log
# Count over the live log and its rotated backups, so a rotation inside the
# slice cannot hide lines.
count_log() { cat "$LOG"* 2>/dev/null | grep -c "$1"; }
seats_up() { tmux -L "$TMUX_SOCK" list-windows -F '#{window_name}' 2>/dev/null | grep -c '^sim'; }
not_exercised() { echo "NOT EXERCISED: $*" >&2; exit 4; }

sleep "$WARMUP"
[ -f "$LOG" ] || not_exercised "no hcom.log under scratch after warmup ($LOG)"
[ "$(seats_up)" -eq "$SEATS" ] || not_exercised "only $(seats_up)/$SEATS pty seats alive after warmup"
[ "$(count_log delivery.plugin_mode)" -ge "$SEATS" ] || not_exercised "fewer than $SEATS native delivery loops logged delivery.plugin_mode"
locked_start=$(count_log 'database is locked')
# Rotation renames the live log (new inode) and may evict the oldest backup, so
# the count delta alone cannot show lost lines: any rotation inside the slice
# makes the measurement unusable.
log_ino_start=$(stat -c %i "$LOG")
send_off=$(stat -c %s "$SEND_ERR")
t_start=$(date +%s)
fs_start=$(fsyncs_now)
sleep "$SECS"
fs_end=$(fsyncs_now)
t_end=$(date +%s)
for p in "${POLL_PIDS[@]}"; do
    kill -0 "$p" 2>/dev/null || not_exercised "a poll loop (pid $p) died before the end of the slice"
done
[ "$(seats_up)" -eq "$SEATS" ] || not_exercised "only $(seats_up)/$SEATS pty seats alive at the end"

[ "$(stat -c %i "$LOG" 2>/dev/null)" = "$log_ino_start" ] || not_exercised "hcom.log rotated inside the slice; lines may have been discarded"
locked_log=$(( $(count_log 'database is locked') - locked_start ))
[ "$locked_log" -ge 0 ] || not_exercised "log rotation dropped lines inside the slice"
locked_send=$(tail -c +"$((send_off + 1))" "$SEND_ERR" | grep -c 'database is locked')
locked=$((locked_log + locked_send))
# stale = seats that are not listening (a reaped seat counts); NA if no sim row parses.
# Sampled at slice end, before the load is stopped: seats must not recover
# under the reduced load while the polls drain.
stale=$(LD_PRELOAD=$SHIM "$BIN" list --json 2>/dev/null | python3 -I -c '
import json, sys
seats = int(sys.argv[1])
raw = sys.stdin.read()
try:
    rows = json.loads(raw)
except ValueError:
    rows = [json.loads(l) for l in raw.splitlines() if l.strip().startswith("{")]
if isinstance(rows, dict):
    rows = rows.get("instances", [rows])
sims = [r for r in rows if str(r.get("base_name", r.get("name", ""))).startswith("sim")]
if not sims:
    print("NA")
else:
    print(seats - sum(1 for r in sims if r.get("status") == "listening"))' "$SEATS")
[ "${stale:-NA}" != NA ] || not_exercised "hcom list --json returned no sim rows"
# Let in-flight polls finish (at most the 30 s timeout) so every attempt that
# started inside the slice has its outcome recorded, then count by start time.
touch "$RUN/stop"
wait "${POLL_PIDS[@]}" 2>/dev/null
in_slice() { cat "$@" 2>/dev/null | awk -v a="$t_start" -v b="$t_end" '$1 >= a && $1 <= b' | wc -l; }
modpoll_fail=$(in_slice "$RUN"/modpoll_fail.*)
for k in $(seq 1 "$SEATS"); do
    [ "$(in_slice "$RUN/modpoll_ok.$k")" -ge 1 ] || not_exercised "seat sim$k made no successful poll inside the slice"
done
fsyncs=$((fs_end - fs_start))

# Evidence that the seats were exercised (stderr, before RESULT).
{
    echo "EVIDENCE log_lines=$(cat "$LOG"* 2>/dev/null | wc -l) plugin_mode=$(count_log delivery.plugin_mode) seats_up=$(seats_up)"
    echo "EVIDENCE polls_ok=$(in_slice "$RUN"/modpoll_ok.*) polls_fail=$modpoll_fail"
    echo "EVIDENCE sends_ok=$(wc -l <"$RUN/send_ok" 2>/dev/null || echo 0) send_err_bytes=$(stat -c %s "$SEND_ERR")"
    echo "EVIDENCE fsync_duty=$(awk -v n="$fsyncs" -v ms="$STALL_MS" -v s="$SECS" 'BEGIN { printf "%.3f", n * ms / 1000 / s }') (stall seconds per wall second, spikes excluded)"
    echo "EVIDENCE db_sends_delivered=$(python3 -I -c '
import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
print(c.execute("SELECT count(*) FROM events WHERE type=? AND instance=? AND data LIKE ?", ("message", "ext_repro", "%\"delivered_to\":[\"sim%")).fetchone()[0])' "$HCOM_DIR/hcom.db" 2>&1)"
    echo "EVIDENCE list_json_head:"
    LD_PRELOAD=$SHIM "$BIN" list --json 2>/dev/null | head -c 1200
    echo
} >&2

echo "RESULT label=$LABEL bin_sha=$BIN_SHA seats=$SEATS secs=$SECS stall_ms=$STALL_MS locked=$locked modpoll_fail=$modpoll_fail stale=$stale fsyncs=$fsyncs"
if [ "$LABEL" = base ] && [ "$SEATS" -ge 22 ]; then
    [ "$locked" -ge 1 ] || { echo "STRESSOR INEFFECTIVE: base saw no lock" >&2; exit 2; }
fi
if [ "$fsyncs" -eq 0 ]; then
    echo "FSYNC PATH NOT EXERCISED" >&2
    exit 2
fi
exit 0
