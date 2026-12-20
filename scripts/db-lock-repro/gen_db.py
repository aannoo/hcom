#!/usr/bin/env python3
"""Synthetic hcom database for the db-lock reproduction.

  gen_db.py --bin BIN --seats N [--seed 241] [--events 340000] [--size-mb 566]
            [--mean-len 380] [--behind 3000]

HCOM_DIR and HOME come from the environment (run.sh sets both under scratch).
The schema is created by the binary itself (`BIN list`); rows are added with
python3 sqlite3. Event mix: 85 % status / 10 % message / 5 % life, padded to the
target size. Content is random words from a seeded generator, no real data.
Simulated seats are `sim1..simN` with seeded identity rows (instance, session
and process bindings, lineage-validated kv) in place of the launcher and the
SessionStart hook, and their cursors leaving exactly `--behind` messages unread.
"""
import argparse
import json
import os
import random
import sqlite3
import subprocess
import sys
import time


def fts5_available():
    try:
        sqlite3.connect(":memory:").execute("CREATE VIRTUAL TABLE t USING fts5(x)")
        return True
    except sqlite3.Error:
        return False


def words(rng, n):
    return " ".join("".join(rng.choices("abcdefghijklmnopqrstuvwxyz", k=rng.randint(3, 9))) for _ in range(n))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--seats", type=int, required=True)
    ap.add_argument("--seed", type=int, default=241)
    ap.add_argument("--events", type=int, default=340_000)
    ap.add_argument("--size-mb", type=int, default=566)
    ap.add_argument("--mean-len", type=int, default=380)
    ap.add_argument("--behind", type=int, default=3000)
    a = ap.parse_args()

    if not fts5_available():
        sys.exit("python3 sqlite3 lacks FTS5")
    hcom_dir = os.environ["HCOM_DIR"]
    db_path = os.path.join(hcom_dir, "hcom.db")
    if os.path.exists(db_path):
        sys.exit(f"{db_path} exists; regenerate from an empty scratch dir")
    subprocess.run([a.bin, "list"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    rng = random.Random(a.seed)

    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA synchronous=OFF")
    conn.execute("PRAGMA journal_mode=WAL")
    now = time.time()
    target = a.size_mb * 1024 * 1024

    def event(i):
        r = rng.random()
        ts = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - (a.events - i) * 2))
        pad = words(rng, max(1, int(rng.gauss(a.mean_len, a.mean_len / 4)) // 7))
        if r < 0.85:
            data = {"status": rng.choice(["active", "listening"]), "context": "tool:synthetic", "detail": pad}
            return ("status", ts, f"n{rng.randint(1, 60)}", json.dumps(data))
        if r < 0.95:
            data = {"from": "synth", "text": pad, "scope": "broadcast", "delivered_to": [], "mentions": []}
            return ("message", ts, "synth", json.dumps(data))
        data = {"action": rng.choice(["started", "stopped"]), "by": "synth", "reason": pad[:60]}
        return ("life", ts, f"n{rng.randint(1, 60)}", json.dumps(data))

    sql = "INSERT INTO events (type, timestamp, instance, data) VALUES (?, ?, ?, ?)"
    i = 0
    while True:
        conn.executemany(sql, [event(i + j) for j in range(5000)])
        conn.commit()
        i += 5000
        if i >= a.events and os.path.getsize(db_path) >= target:
            break
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")

    msg_ids = [r[0] for r in conn.execute("SELECT id FROM events WHERE type='message' ORDER BY id")]
    # The consumer reads `id > cursor`: the cursor is the message just before the
    # last --behind ones (0 = all unread, latest id = none unread).
    idx = len(msg_ids) - a.behind - 1
    cursor = msg_ids[idx] if idx >= 0 else 0
    for k in range(1, a.seats + 1):
        name = f"sim{k}"
        conn.execute(
            "INSERT INTO instances (name, session_id, tool, status, status_context, status_time,"
            " last_stop, tcp_mode, created_at, last_event_id, directory)"
            " VALUES (?, ?, 'claude', 'listening', 'start', ?, ?, 0, ?, ?, '/')",
            (name, f"sess-{k}", int(now), int(now), now, cursor),
        )
        conn.execute("INSERT INTO session_bindings (session_id, instance_name, created_at) VALUES (?, ?, ?)",
                     (f"sess-{k}", name, now))
        conn.execute("INSERT INTO process_bindings (process_id, session_id, instance_name, updated_at)"
                     " VALUES (?, ?, ?, ?)", (f"proc-{name}", f"sess-{k}", name, now))
        conn.execute("INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)",
                     (f"claude_lineage_validated:sess-{k}", name))
    conn.commit()
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    conn.close()
    print(f"gen_db: events={i} size_mb={os.path.getsize(db_path) // (1024 * 1024)} seats={a.seats} cursor={cursor}")


if __name__ == "__main__":
    main()
