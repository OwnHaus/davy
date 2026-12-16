"""Turns a fresh store, made by bench/hourly-backfill.sh, into one of
schema 41 holding synthetic error events, for timing migration 42's
backfill of event_hourly, and reads what the backfill wrote.

python3 -I bench/hourly-backfill.py fill STORE EVENTS
python3 -I bench/hourly-backfill.py undo STORE
python3 -I bench/hourly-backfill.py rows STORE

fill undoes migration 42 and adds EVENTS events received evenly over 30
days, without payloads, in 1,000 issues of one project: event i is in issue
i mod 1,000, release i mod 10 and environment i mod 3, so every hour holds
3,000 keys of event_hourly, 2,160,000 rows in all. undo takes migration 42
out again, so the next start runs it once more; rows prints the rows and
bytes of event_hourly.
"""

import sqlite3
import sys

DAY = 86_400_000
NOW = 1_765_800_000_000
ISSUES = 1_000
CHUNK = 1_000_000
UNDO = """DROP TRIGGER events_hourly_update; DROP TRIGGER events_hourly_delete;
DROP TRIGGER events_hourly_insert; DROP TABLE event_hourly; PRAGMA user_version=41;"""


def undo(c):
    assert c.execute("PRAGMA user_version").fetchone()[0] == 42, "the store is not at schema 42"
    c.executescript(UNDO)


def fill(c, n):
    undo(c)
    project = c.execute("SELECT id FROM projects").fetchone()[0]
    c.execute("BEGIN")
    for i in range(ISSUES):
        c.execute(
            "INSERT INTO issues(project_id, grouping_version, fingerprint, title, culprit, level, first_seen,"
            " last_seen, event_count, status) VALUES (?, 1, ?, 'ValueError', 'app', 'error', ?, ?, 0, 'unresolved')",
            (project, f"bench-{i}", NOW - 30 * DAY, NOW),
        )
    first = c.execute("SELECT min(id) FROM issues").fetchone()[0]
    c.execute("COMMIT")
    for start in range(0, n, CHUNK):
        c.execute("BEGIN")
        c.execute(
            """WITH RECURSIVE k(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM k WHERE i<?2)
            INSERT INTO events(project_id, issue_id, event_id, timestamp, received_at, level, release, environment)
            SELECT ?3, ?4 + i % ?5, printf('%032x', i), ?6 + 30 * ?7 * i / ?8, ?6 + 30 * ?7 * i / ?8,
                   CASE WHEN i % 4 = 0 THEN 'warning' ELSE 'error' END,
                   'app@1.0.' || (i % 10), CASE i % 3 WHEN 0 THEN 'production' WHEN 1 THEN 'staging' ELSE 'dev' END
            FROM k""",
            (start, min(start + CHUNK, n) - 1, project, first, ISSUES, NOW - 30 * DAY, DAY, n),
        )
        c.execute("COMMIT")
    c.execute("UPDATE issues SET event_count=(SELECT count(*) FROM events WHERE issue_id=issues.id)")


def rows(c):
    count = c.execute("SELECT count(*) FROM event_hourly").fetchone()[0]
    size = c.execute("SELECT sum(pgsize) FROM dbstat WHERE name='event_hourly'").fetchone()[0]
    print(f"event_hourly: {count:,} rows, {size / 1e6:.0f} MB")


def main():
    what, store = sys.argv[1], sys.argv[2]
    c = sqlite3.connect(store, isolation_level=None)
    if what == "fill":
        fill(c, int(sys.argv[3]))
    elif what == "undo":
        undo(c)
    elif what == "rows":
        rows(c)
    else:
        sys.exit(f"unknown command {what}")
    c.close()


main()
