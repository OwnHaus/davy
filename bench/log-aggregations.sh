#!/bin/bash
# Usage: bench/log-aggregations.sh [logs] [days] [requests per case]
# Times count_logs with by over MCP on a store of examples/fill_logs.rs:
# logs spread evenly over the last days in 4 projects. The cases run first
# with every day hot, then with a server on --hot-days 1 that turned each
# day before yesterday cold, so the window of the two days before
# yesterday is read from one tier and then the other. Each case runs once
# ("first"), then N times. Run it at normal priority. See "Aggregations
# over logs" in docs/design.md for the numbers.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
LOGS="${1:-4000000}"; DAYS="${2:-4}"; N="${3:-5}"
cargo build --release -j 4 --bin davy --example fill_logs 2>&1 | tail -1
BIN="$ROOT/target/release/davy"
SCRATCH="$ROOT/.scratch/log-aggregations-$$"
mkdir -p "$SCRATCH"
PID=''
cleanup() {
  if [ -n "$PID" ]; then kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; fi
  rm -rf "$SCRATCH"
}
trap cleanup EXIT
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
URL="http://127.0.0.1:$PORT"
TOKEN=$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')
for P in web api worker mobile; do
  "$BIN" project create "$P" --data "$SCRATCH/data" --public-url "$URL" > /dev/null
done
"$ROOT/target/release/examples/fill_logs" "$SCRATCH/data" "$LOGS" "$((DAYS * 24))" 4
echo "log store: $(du -sh "$SCRATCH/data/logs" | cut -f1), days: $(ls "$SCRATCH/data/logs" | grep '^20' | tr '\n' ' ')"
up() {
  DAVY_TOKEN="$TOKEN" "$BIN" serve --data "$SCRATCH/data" --listen "127.0.0.1:$PORT" --public-url "$URL" \
    --log-retention-days "$((DAYS + 10))" "$@" >>"$SCRATCH/server.log" 2>&1 &
  PID=$!
  for i in {1..100}; do curl -s -o /dev/null "$URL/" && break; sleep 0.1; done
}
down() { kill "$PID"; wait "$PID" || true; PID=''; }
hot_days() { find "$SCRATCH/data/logs" -maxdepth 1 -name '20*' | wc -l | tr -d ' '; }
times() {
  python3 -I - "$PORT" "$TOKEN" "$N" "$1" <<'PY'
import http.client, json, statistics, sys, time
port, token, n, label = int(sys.argv[1]), sys.argv[2], int(sys.argv[3]), sys.argv[4]
c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
session = None
def rpc(method, params, id=1):
  global session
  h = {"Authorization": f"Bearer {token}", "Content-Type": "application/json",
       "Accept": "application/json, text/event-stream"}
  if session: h["Mcp-Session-Id"] = session
  body = {"jsonrpc": "2.0", "method": method, "params": params}
  if id is not None: body["id"] = id
  c.request("POST", "/mcp", json.dumps(body), h)
  r = c.getresponse(); raw = r.read()
  assert r.status in (200, 202), (method, r.status, raw[:300])
  session = session or r.getheader("Mcp-Session-Id")
  return json.loads(raw) if raw else None
def call(args):
  out = rpc("tools/call", {"name": "count_logs", "arguments": args})
  assert "result" in out and not out["result"].get("isError"), (args, str(out)[:400])
  return json.loads(out["result"]["content"][0]["text"])
rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "log-aggregations-bench", "version": "1"}})
rpc("notifications/initialized", {}, id=None)
window = {"since": f"{24 * 3}h", "until": "48h"}
cases = [
  ("count, no by", {}),
  ("by level", {"by": "level"}),
  ("by project", {"by": "project"}),
  ("by service", {"by": "service"}),
  ("by pattern", {"by": "pattern"}),
  ("by service, level warn", {"by": "service", "level": "warn"}),
  ("by service, text timeout", {"by": "service", "query": "timeout"}),
  ("by service, per_bucket", {"by": "service", "per_bucket": True}),
  ("by attributes.res.statusCode", {"by": "attributes.res.statusCode"}),
  ("by attributes.res.statusCode, error", {"by": "attributes.res.statusCode", "level": "error"}),
  ("by attributes.user (many values)", {"by": "attributes.user", "level": "info", "query": "cache"}),
]
for name, args in cases:
  args = {**window, **args}
  t = time.perf_counter(); body = call(args); first = (time.perf_counter() - t) * 1000
  ts = []
  for _ in range(n):
    t = time.perf_counter(); call(args); ts.append((time.perf_counter() - t) * 1000)
  top = " ".join(f"{g['value'][:12]}={g['count']}" for g in body.get("groups", [])[:3])
  notes = " ".join(f"{k}" for k in ("capped", "unscanned_to") if body.get(k))
  print(f"{label:5s} {name:40s} total {body['total']:8d}  first {first:7.1f} ms  p50 {statistics.median(ts):7.1f} ms  max {max(ts):7.1f} ms  {top} {notes}", flush=True)
PY
}
up
echo "load before: $(sysctl -n vm.loadavg)"
times hot
down
up --hot-days 1
started=$(date +%s)
until [ "$(hot_days)" -le 2 ]; do
  [ $(($(date +%s) - started)) -lt 3600 ] || { echo 'the days did not turn cold within an hour'; exit 1; }
  sleep 1
done
echo "turned cold in $(($(date +%s) - started)) s, hot days left: $(hot_days), cold: $(du -sh "$SCRATCH/data/logs/cold" | cut -f1)"
times cold
echo "load after: $(sysctl -n vm.loadavg)"
grep -i "warn\|error" "$SCRATCH/server.log" | head -5 || true
