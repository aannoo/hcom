#!/usr/bin/env bash
# Emulates the mod's JS poller for one simulated seat: sequential
# `claude-mod-poll`, 0.25 s apart, 5 s backoff after a failure.
#   modpoll-loop.sh BIN K RUN_DIR
# A failed poll appends one line to $RUN_DIR/modpoll_fail.K, a successful one to
# modpoll_ok.K, each holding the epoch second the attempt STARTED; the loop ends
# when $RUN_DIR/stop exists. TERM/INT are forwarded to the running command.
set -u
BIN=$1 K=$2 RUN=$3
export HCOM_PROCESS_ID="proc-sim$K"
child=""
trap '[ -z "$child" ] || kill "$child" 2>/dev/null; exit 143' TERM INT
nap() { sleep "$1" & child=$!; wait "$child"; }
while [ ! -e "$RUN/stop" ]; do
    started=$(date +%s)
    timeout 30 "$BIN" claude-mod-poll --session-id "sess-$K" >/dev/null 2>>"$RUN/modpoll.err.$K" &
    child=$!
    if wait "$child"; then
        echo "$started" >>"$RUN/modpoll_ok.$K"
    else
        echo "$started" >>"$RUN/modpoll_fail.$K"
        nap 5
    fi
    nap 0.25
done
