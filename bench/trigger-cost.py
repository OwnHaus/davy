"""What the triggers on events cost an insert and a delete. Copies a fresh
store, made by bench/trigger-cost.sh, into memory or into a file, and times
a loop of inserts, then deletes by id, one statement each, PER to a
transaction, with every trigger, without migration 42's (event_hourly) and
without migration 41's and 42's (issue_days too). An insert also bumps
issue_hourly, as the store does. See "Errors" and "Comparing cohorts" in
docs/design.md.

python3 -I bench/trigger-cost.py STORE RUNS [EVENTS] [PER]

EVENTS defaults to 200,000 and PER, the events of one transaction, to
1,000, a bulk load. The server's writer commits at most 64 jobs to a
transaction (BATCH in src/store/writer.rs), and an ingest job holds the
events of one request, so it commits up to 64 when busy and 1 when
quiet. Each commit waits for the disk, as synchronous is FULL in both.

The events are received over 30 days in 100 issues of one project, round
robin, with 3 releases, 2 environments and a level of error for three in
four. A statement that fires triggers keeps a statement journal. In memory
it stays in memory too. In a file, "writer" keeps it in memory with
temp_store=MEMORY, as the server's writer does (Writer::start_with), and
"file" keeps SQLite's default temp_store, which writes the journal to a
temporary file once it outgrows 64 KiB.
"""

import os
import sqlite3
import statistics
import sys
import tempfile
import time

DAY = 86_400_000
NOW = 1_765_800_000_000
ISSUES = 100
WITHOUT = {
    "all triggers": [],
    "without 42": ["events_hourly_insert", "events_hourly_delete", "events_hourly_update"],
    "without 41, 42": [
        "events_hourly_insert", "events_hourly_delete", "events_hourly_update",
        "events_days_insert", "events_days_delete", "events_days_update",
    ],
}
# Where the copy goes, and its temp_store.
PLACES = {"memory": None, "writer": "MEMORY", "file": "DEFAULT"}


def copy(store, where, temp):
    src = sqlite3.connect(store)
    dst = sqlite3.connect(where, isolation_level=None)
    src.backup(dst)
    src.close()
    if where != ":memory:":
        dst.execute("PRAGMA journal_mode=WAL")
        dst.execute(f"PRAGMA temp_store={temp}")
    dst.execute("PRAGMA foreign_keys=ON")
    return dst


def prepare(c, drop):
    for name in drop:
        c.execute(f"DROP TRIGGER {name}")
    project = c.execute("SELECT id FROM projects").fetchone()[0]
    c.execute("BEGIN")
    for i in range(ISSUES):
        c.execute(
            "INSERT INTO issues(project_id, grouping_version, fingerprint, title, culprit, level, first_seen,"
            " last_seen, event_count, status) VALUES (?, 1, ?, 'ValueError', 'app', 'error', ?, ?, 0, 'unresolved')",
            (project, f"bench-{i}", NOW, NOW),
        )
    c.execute("COMMIT")
    return project, [r[0] for r in c.execute("SELECT id FROM issues ORDER BY id")]


def inserts(c, project, issues, n, per):
    rows = []
    for i in range(n):
        at = NOW - 30 * DAY + 30 * DAY * i // n
        rows.append((project, issues[i % ISSUES], f"{i:032x}", at, at,
                     "warning" if i % 4 == 0 else "error", f"app@1.0.{i % 3}",
                     "staging" if i % 10 == 0 else "production"))
    t = time.perf_counter()
    for start in range(0, n, per):
        c.execute("BEGIN")
        for r in rows[start:start + per]:
            c.execute("INSERT INTO events(project_id, issue_id, event_id, timestamp, received_at, level, release, environment)"
                      " VALUES (?, ?, ?, ?, ?, ?, ?, ?)", r)
            c.execute("INSERT INTO issue_hourly VALUES (?, ? - ? % 3600000, 1)"
                      " ON CONFLICT DO UPDATE SET count=count+1", (r[1], r[3], r[3]))
        c.execute("COMMIT")
    return (time.perf_counter() - t) / n * 1e6


def deletes(c, n, per):
    ids = [r[0] for r in c.execute("SELECT id FROM events ORDER BY id")]
    t = time.perf_counter()
    for start in range(0, n, per):
        c.execute("BEGIN")
        for i in ids[start:start + per]:
            c.execute("DELETE FROM events WHERE id=?", (i,))
        c.execute("COMMIT")
    return (time.perf_counter() - t) / n * 1e6


def main():
    store, runs = sys.argv[1], int(sys.argv[2])
    n = int(sys.argv[3]) if len(sys.argv) > 3 else 200_000
    per = int(sys.argv[4]) if len(sys.argv) > 4 else 1_000
    print(f"SQLite {sqlite3.sqlite_version}, {runs} runs of {n:,} inserts and deletes,"
          f" {per:,} to a transaction, us per event")
    with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(store))) as work:
        for where, temp in PLACES.items():
            for label, drop in WITHOUT.items():
                ins, dels = [], []
                for run in range(runs):
                    path = ":memory:" if where == "memory" else os.path.join(work, f"t{run}.sqlite")
                    c = copy(store, path, temp)
                    project, issues = prepare(c, drop)
                    ins.append(inserts(c, project, issues, n, per))
                    dels.append(deletes(c, n, per))
                    c.close()
                    if path != ":memory:":
                        for suffix in ("", "-wal", "-shm"):
                            if os.path.exists(path + suffix):
                                os.remove(path + suffix)
                print(f"{where:6} {label:15} insert {min(ins):5.1f} to {max(ins):5.1f}"
                      f" (median {statistics.median(ins):5.1f}), delete {min(dels):5.1f} to {max(dels):5.1f}"
                      f" (median {statistics.median(dels):5.1f})")


main()
