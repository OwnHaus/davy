#!/bin/bash
# Usage: bench/rule-eval.sh [events] [issues] [logs] [rounds] [spans]
# e.g. nice -n 10 bench/rule-eval.sh 10000000 10000 10000000
# Times the alert rule evaluator (docs/design.md, "Alert rules and
# integrations", "Evaluation"): one pass over 50 issue.frequency rules, one
# over 50 log.count rules and one over the 25 rules of each span kind, 10
# rules of each class in each of 5 projects, then the writer's job for what
# each pass found (examples/rule_eval.rs). Each
# project also has 2 more frequency rules: one at level fatal, which no
# issue has, so its read walks every unresolved issue of the window, and
# one live with a webhook, so the job queues notices and reads the cap.
# Events are spread evenly over the last 24 hours across the issues, so
# every issue had an event in the last minutes and every frequency rule
# reads the 200 candidates it reads at most. Logs are one day, the last 24
# hours, in the same 5 projects: 20,000,000 by default, 3.4 GB, as a
# day of 50,000,000 takes about 9 GB. Spans are one day too, 5,000,000 by
# default in traces of ten (examples/fill_spans.rs). Needs no network and no server.
# Run it with `nice -n 10`, not under `taskpolicy -b`, which stalls cargo.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
EVENTS="${1:-10000000}"; ISSUES="${2:-10000}"; LOGS="${3:-20000000}"; ROUNDS="${4:-5}"
SPANS="${5:-5000000}"
cargo build --release -j 4 --bin davy --example fill_logs --example fill_spans --example rule_eval 2>&1 | tail -1
BIN="$ROOT/target/release/davy"
SCRATCH="$ROOT/.scratch/rule-eval-$$"
DATA="$SCRATCH/data"
URL="https://davy.example"
mkdir -p "$SCRATCH"
trap 'rm -rf "$SCRATCH"' EXIT
PROJECTS="web api worker mobile admin"
for P in $PROJECTS; do
  "$BIN" project create "$P" --data "$DATA" --public-url "$URL" > /dev/null
done
t=$(date +%s)
"$ROOT/target/release/examples/fill_logs" "$DATA" "$LOGS" 24 5 > /dev/null
echo "filled $LOGS logs in $(( $(date +%s) - t ))s"
"$ROOT/target/release/examples/fill_spans" "$DATA" "$SPANS" 24 5
# Issues and events go in through SQL, so the store's triggers fill
# issue_tags and event_hourly; issue_hourly is the writer's, so it is
# summed here.
python3 -I - "$DATA/davy.sqlite" "$EVENTS" "$ISSUES" <<'PY'
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1]); events, n = int(sys.argv[2]), int(sys.argv[3]); t = time.time()
per = events // n
span = 86400000
c.executescript(f"""
BEGIN;
CREATE TEMP TABLE n(i INTEGER PRIMARY KEY);
WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<{n}) INSERT INTO n SELECT i FROM s;
CREATE TEMP TABLE k(k INTEGER PRIMARY KEY);
WITH RECURSIVE s(k) AS (SELECT 0 UNION ALL SELECT k+1 FROM s WHERE k<{per - 1}) INSERT INTO k SELECT k FROM s;
INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,culprit,level,status,first_seen,last_seen,event_count)
SELECT i, 1+i%5, 1, 'fp'||i, 'Error: request '||i||' to upstream timed out', 'fn'||(i%97),
  CASE WHEN i%9=0 THEN 'warning' ELSE 'error' END,
  CASE WHEN i%20=0 THEN 'resolved' ELSE 'unresolved' END, 0, 0, {per}
FROM n;
WITH e AS MATERIALIZED (
  SELECT i.project_id p, i.id id, i.level lv, k.k kk,
    CAST(strftime('%s','now') AS INTEGER)*1000 - {span} + abs(random()) % {span} AS t
  FROM issues i, k)
INSERT INTO events(project_id,issue_id,event_id,timestamp,received_at,level,release,environment)
SELECT p, id, printf('%032x', id*{per}+kk), t, t, lv, 'v1.'||(kk%10),
  CASE abs(random())%10 WHEN 0 THEN 'staging' ELSE 'production' END
FROM e;
UPDATE issues SET first_seen=(SELECT min(timestamp) FROM events WHERE issue_id=issues.id),
                  last_seen=(SELECT max(timestamp) FROM events WHERE issue_id=issues.id);
INSERT INTO issue_hourly(issue_id,hour,count)
SELECT issue_id, timestamp/3600000*3600000, count(*) FROM events GROUP BY 1, 2;
COMMIT;
""")
print(f"filled {n} issues and {per*n} events in {time.time()-t:.1f}s")
PY
# 10 rules of each kind per project, drafts, so they need no channel and
# record what they would send, and the 2 more frequency rules. Nothing
# sends: no server runs. The frequency rules mix windows and
# thresholds: some read only the hourly sums, some read up to `threshold`
# index entries of most candidates and fire for them.
FREQ="5m:5 10m:100 30m:10 1h:30 1h:60 2h:50 6h:200 12h:1000 24h:500 24h:5000"
LOGQ="timeout|10m request|60m ETIMEDOUT|60m slow|30m tenant|5m attributes.res.statusCode:500|60m attributes.req.method:post|60m database|15m refreshed|60m nothingmatchesthis|60m"
# The span rules mix windows, queries that read every span, requests only
# and the few of one name that failed, and thresholds some reach.
SPANQ="latency|segment:true|5m|500 latency|segment:true|60m|5000 latency|name:checkout|30m|500 latency|release:shop@1.1.0|60m|500 latency||60m|500 error_rate|segment:true|5m|1 error_rate|segment:true|60m|5 error_rate|status:error|60m|100 error_rate|service:checkout|30m|5 error_rate||60m|2"
for P in $PROJECTS; do
  HOOK=$("$BIN" channel add --data "$DATA" --project "$P" webhook "https://hooks.example/$P" | cut -f1)
  "$BIN" rule add --data "$DATA" --project "$P" --name "frequent fatal 24h" \
    --when issue.frequency --level fatal --window 24h --threshold 2 --draft > /dev/null
  "$BIN" rule add --data "$DATA" --project "$P" --name "live 1h" \
    --when issue.frequency --window 1h --threshold 30 --to "$HOOK" > /dev/null
  for f in $FREQ; do
    "$BIN" rule add --data "$DATA" --project "$P" --name "frequent $f" \
      --when issue.frequency --level warning --window "${f%%:*}" --threshold "${f##*:}" --draft > /dev/null
  done
  for q in $LOGQ; do
    "$BIN" rule add --data "$DATA" --project "$P" --name "logs ${q%%|*}" \
      --when log.count --query "${q%%|*}" --window "${q##*|}" --threshold 100 --draft > /dev/null
  done
  for s in $SPANQ; do
    IFS='|' read -r KIND QUERY WINDOW THRESHOLD <<< "$s"
    "$BIN" rule add --data "$DATA" --project "$P" --name "spans $s" \
      --when "span.$KIND" ${QUERY:+--query "$QUERY"} --window "$WINDOW" --threshold "$THRESHOLD" --draft > /dev/null
  done
done
echo "log store: $(du -sh "$DATA/logs" | cut -f1), traces: $(du -sh "$DATA/traces" | cut -f1), sqlite: $(du -sh "$DATA/davy.sqlite" | cut -f1)"
echo "load before: $(sysctl -n vm.loadavg)"
"$ROOT/target/release/examples/rule_eval" "$DATA" "$URL" "$ROUNDS"
echo "load after: $(sysctl -n vm.loadavg)"
