#!/usr/bin/env bash
# Emulates the mod's JS poller for one simulated seat: sequential
# `claude-mod-poll`, 0.25 s apart, 5 s backoff after a failure.
#   modpoll-loop.sh BIN K RUN_DIR
# A failed poll appends one line to $RUN_DIR/modpoll_fail.K, a successful one to
# modpoll_ok.K; the loop ends when
# $RUN_DIR/stop exists.
set -u
BIN=$1 K=$2 RUN=$3
export HCOM_PROCESS_ID="proc-sim$K"
while [ ! -e "$RUN/stop" ]; do
    if timeout 30 "$BIN" claude-mod-poll --session-id "sess-$K" >/dev/null 2>>"$RUN/modpoll.err.$K"; then
        date +%s >>"$RUN/modpoll_ok.$K"
    else
        date +%s >>"$RUN/modpoll_fail.$K"
        sleep 5
    fi
    sleep 0.25
done
