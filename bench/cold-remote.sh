#!/bin/bash
# Usage: bench/cold-remote.sh [logs] [days] [requests per case]
# Times what an agent asks of cold days over MCP, with the cold files on the
# local disk and then in an object store: the fake of examples/fake_s3.rs on
# the loopback address, with 0, 30 and 100 ms added to every answer. Logs are
# spread evenly over the last days in 4 projects, and a server with
# --hot-days 1 turns every day before yesterday cold before the timings.
# Each case runs once ("first"), then N times. No block cache outlives a
# search, so every remote call fetches its blocks again. See "Object
# storage" in docs/design.md for the numbers.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
LOGS="${1:-4000000}"; DAYS="${2:-14}"; N="${3:-10}"
cargo build --release -j 4 --features fake-store --bin davy --example fill_logs --example fake_s3 2>&1 | tail -1
BIN="$ROOT/target/release/davy"
SCRATCH="$ROOT/.scratch/cold-remote-$$"
mkdir -p "$SCRATCH"
PID=''
FAKE=''
cleanup() {
  if [ -n "$PID" ]; then kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; fi
  if [ -n "$FAKE" ]; then kill "$FAKE" 2>/dev/null || true; wait "$FAKE" 2>/dev/null || true; fi
  rm -rf "$SCRATCH"
}
trap cleanup EXIT
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'; }
PORT=$(free_port)
URL="http://127.0.0.1:$PORT"
TOKEN=$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')
for P in web api worker mobile; do
  "$BIN" project create "$P" --data "$SCRATCH/data" --public-url "$URL" > /dev/null
done
"$ROOT/target/release/examples/fill_logs" "$SCRATCH/data" "$LOGS" "$((DAYS * 24))" 4
up() {
  DAVY_TOKEN="$TOKEN" "$BIN" serve --data "$SCRATCH/data" --listen "127.0.0.1:$PORT" --public-url "$URL" \
    --hot-days 1 --log-retention-days "$((DAYS + 10))" "$@" >>"$SCRATCH/server.log" 2>&1 &
  PID=$!
  for i in {1..100}; do curl -s -o /dev/null "$URL/" && break; sleep 0.1; done
}
down() { kill "$PID"; wait "$PID" || true; PID=''; }
# Days before yesterday turn cold one at a time.
hot_days() { find "$SCRATCH/data/logs" -maxdepth 1 -name '20*' | wc -l | tr -d ' '; }
up
started=$(date +%s)
until [ "$(hot_days)" -le 2 ]; do
  [ $(($(date +%s) - started)) -lt 3600 ] || { echo 'the days did not turn cold within an hour'; exit 1; }
  sleep 1
done
sizes() {
  python3 -I - "$SCRATCH/data/logs/cold" <<'PY'
import os, sys
n = {".dlc": [0, 0], ".dlr": [0, 0]}
for d, _, files in os.walk(sys.argv[1]):
  for f in files:
    ext = os.path.splitext(f)[1]
    if ext in n:
      n[ext][0] += 1; n[ext][1] += os.path.getsize(os.path.join(d, f))
print(f"cold files {n['.dlc'][0]} of {n['.dlc'][1] / 1e6:.1f} MB, stubs {n['.dlr'][0]} of {n['.dlr'][1] / 1e3:.1f} KB")
PY
}
echo "cold: $(sizes), hot days left: $(hot_days)"
times() {
  python3 -I - "$PORT" "$TOKEN" "$N" "$1" "${2:-}" <<'PY'
import http.client, json, statistics, sys, time
port, token, n, label, objects = int(sys.argv[1]), sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5]
def ranges():
  # The fake prints its count of ranged GETs every 50 ms.
  if not objects: return 0
  time.sleep(0.2)
  lines = [l for l in open(objects) if l.startswith("ranges ")]
  return int(lines[-1].split()[1]) if lines else 0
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
def call(tool, args):
  out = rpc("tools/call", {"name": tool, "arguments": args})
  assert "result" in out and not out["result"].get("isError"), (tool, args, str(out)[:400])
  content = out["result"]["content"]
  body = json.loads(content[0]["text"])
  note = json.loads(content[1]["text"]).get("cold") if len(content) > 1 else None
  if tool == "count_logs":
    note = body.get("cold")
    return body["total"], note
  return len(body), note
rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "cold-remote-bench", "version": "1"}})
rpc("notifications/initialized", {}, id=None)
cases = [
  ("search_logs", "one cold day, warn, newest 100", {"since": "6d", "until": "5d", "level": "warn"}),
  ("search_logs", "one cold hour, newest 100", {"since": "121h", "until": "120h"}),
  ("search_logs", "one cold day, text (timeout)", {"since": "6d", "until": "5d", "query": "timeout"}),
  ("count_logs", "one cold day, count and histogram", {"since": "6d", "until": "5d"}),
  ("search_logs", "all cold days, no hit", {"since": "30d", "until": "2d", "query": "nothingmatchesthis", "limit": 10}),
]
for tool, name, args in cases:
  before = ranges()
  t = time.perf_counter(); rows, note = call(tool, args); first = (time.perf_counter() - t) * 1000
  ts = []
  for _ in range(n):
    t = time.perf_counter(); call(tool, args); ts.append((time.perf_counter() - t) * 1000)
  gets = (ranges() - before) / (n + 1)
  ts.sort(); p95 = ts[max(0, int(len(ts) * 0.95) - 1)]
  flags = " ".join(k for k in ("unscanned_to", "store_failed", "corrupt_files", "corrupt_blocks") if note and note.get(k))
  print(f"{label:12s} {tool:12s} {name:36s} rows {rows:7d}  first {first:7.1f} ms  p50 {statistics.median(ts):7.1f} ms  p95 {p95:7.1f} ms  GETs {gets:5.1f}  {flags}", flush=True)
PY
}
echo "load before: $(sysctl -n vm.loadavg)"
times local
down
FPORT=$(free_port)
echo 0 > "$SCRATCH/latency"
"$ROOT/target/release/examples/fake_s3" "$FPORT" "$SCRATCH/latency" >"$SCRATCH/objects.log" 2>&1 &
FAKE=$!
for i in {1..100}; do grep -q '^ready ' "$SCRATCH/objects.log" && break; sleep 0.1; done
(umask 077 && printf 'DAVYFAKEKEY:fake/secret+of+the+test+store\n' >"$SCRATCH/data/cold-store-key")
up --cold-store s3://bench/logs --cold-store-endpoint "http://127.0.0.1:$FPORT" --cold-store-region us-east-1
started=$(date +%s)
until [ -z "$(find "$SCRATCH/data/logs/cold" -name '*.dlc' -print -quit)" ]; do
  [ $(($(date +%s) - started)) -lt 1800 ] || { echo 'the cold files did not move within 30 min'; exit 1; }
  sleep 1
done
echo "moved in $(($(date +%s) - started)) s: $(sizes), $(grep -c '^+ ' "$SCRATCH/objects.log") objects"
for ms in 0 30 100; do
  echo "$ms" > "$SCRATCH/latency"
  sleep 0.2
  times "remote $ms ms" "$SCRATCH/objects.log"
done
echo "load after: $(sysctl -n vm.loadavg)"
grep -i "warn\|error" "$SCRATCH/server.log" | head -5 || true
