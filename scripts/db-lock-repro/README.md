# db-lock-repro

Synthetic reproduction of `database is locked` under many idle seats, for
comparing builds. Linux only (`LD_PRELOAD`, `/proc`). It never touches a real
`~/.hcom`: everything lives under a scratch directory.

## What it models

- **Seats.** The real `hcom pty claude` delivery loop (native delivery) runs
  against a dummy tool (`dummy-tool.sh`, prints the ready pattern and sleeps), in
  a private `tmux -L repro-<label>` server. `modpoll-loop.sh` emulates the mod's
  JS poller: sequential `claude-mod-poll`, 0.25 s apart, 5 s backoff on failure.
  Two things are substituted, neither on the lock path: seeded rows replace the
  launcher and the SessionStart identity (instance, session and process bindings,
  the lineage-validated kv key), and the dummy replaces the Claude TUI.
- **Database.** `gen_db.py --seed 241`: schema created by the binary under test,
  about 340k events (85 % status / 10 % message / 5 % life) padded to about
  566 MB, synthetic content only, seat cursors 3,000 messages behind.
  Regenerated for every run.
- **Stressor.** `fsync_stall.c` is preloaded into every harness process. Each
  `fsync`/`fdatasync` on `hcom.db*` is counted and sleeps `--stall-ms` (default
  15) instead of syncing, and `--spike-ms` (default 1000) during the first second
  of each wall-clock minute. Every build sees the same latency and no sync I/O
  reaches the disk. `--stall io` is refused (see `run.sh`).
- **Load.** `hcom send --from repro @simK -- ...` every 20 s, round-robin.

## Production durability

Use **release** binaries (`cargo build --release --locked`). A `cargo test`
build forces `synchronous=OFF` (`cfg!(test)`), and `HCOM_TEST_DB_NOSYNC` is
refused. FULL connections therefore take SQLite's real sync path; the shim only
replaces the device sync, and `fsyncs=` (intercepted calls in the measured
slice) must be above 0.

## Guards (exit 3)

Not Linux; `HCOM_TEST_DB_NOSYNC` set; binary not dynamic, or under
`target/debug` or `*/deps/`; `HOME`/`HCOM_DIR` not under scratch; scratch on the
same filesystem as the real hcom directory; shim self-test intercepts 0 fsyncs;
tmpfs scratch with `MemAvailable` < 2 GB, or another filesystem with < 2 GB free.

## Run

```sh
./run.sh --label base --bin $BASE --seats 22 --secs 600 --scratch $S
./run.sh --label ab   --bin $AB   --seats 22 --secs 600 --scratch $S
./run.sh --label abc  --bin $ABC  --seats 22 --secs 600 --scratch $S
./run.sh --label base --bin $BASE --seats 1  --secs 300 --scratch $S   # control
./run.sh --label abc  --bin $ABC  --seats 1  --secs 300 --scratch $S   # control
```

Last line: `RESULT label= bin_sha= seats= secs= stall_ms= locked= modpoll_fail= stale= fsyncs=`
(`locked`: `database is locked` lines in the measured slice of the hcom log and
its rotated backups plus sender stderr; `modpoll_fail`: failed polls started in
the measured slice; `stale`: seats minus simulated seats listening at the end of the slice, sampled before the load stops).
Exit 4 (`NOT EXERCISED`) when no log exists, fewer than N pty seats are alive or
logged `delivery.plugin_mode`, `list --json` yields no seat rows, or a rotation
dropped lines. A result with 0 observations is never green.

## Key (fixed before any run)

| run | expect |
|---|---|
| base, 22 seats | `locked >= 1` and `fsyncs > 0`. `locked = 0` exits 2 (stressor ineffective), `fsyncs = 0` exits 2 (fsync path not exercised); neither is a pass |
| fix A+B (busy 5 s everywhere), 22 seats | `locked = 0`, `stale = 0` |
| fix A+B+C, 22 seats | `locked = 0`, `stale = 0` |
| base and fix, 1 seat, 300 s | `locked = 0` |
| every run | `fsyncs > 0` (sends stay FULL) |

Calibrate `--stall-ms` (at most 30) on the base build only, then freeze it.
Roughly 16 minutes per 22-seat run, 10 for the one-seat control.
