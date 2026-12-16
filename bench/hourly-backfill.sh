#!/bin/bash
# Usage: bench/hourly-backfill.sh [events] [runs]
# Times migration 42's backfill of event_hourly: makes a store of schema 41
# with EVENTS synthetic error events (bench/hourly-backfill.py), then RUNS
# times starts `davy serve` on it and times the start until /healthz
# answers, taking migration 42 out again between runs. The first run reads
# a file the fill just wrote, the later ones a file in the OS cache. Needs
# free disk of about 1 GB per 2,000,000 events. Run it at normal priority:
# under `taskpolicy -b` it measures the scheduler. See "Comparing cohorts"
# in docs/design.md.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
EVENTS="${1:-10000000}"; RUNS="${2:-4}"
cargo build --release -j 4 --bin davy 2>&1 | tail -1
BIN="$ROOT/target/release/davy"
SCRATCH="${BENCH_DIR:-$ROOT/.scratch}/hourly-backfill-$$"
mkdir -p "$SCRATCH"
PID=''
stop() {
  if [ -n "$PID" ]; then kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; PID=''; fi
}
trap 'stop; rm -rf "$SCRATCH"' EXIT
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
URL="http://127.0.0.1:$PORT"
STORE="$SCRATCH/data/davy.sqlite"
"$BIN" project create bench --data "$SCRATCH/data" --public-url "$URL" > /dev/null
START=$(python3 -c 'import time; print(time.time())')
python3 -I "$ROOT/bench/hourly-backfill.py" fill "$STORE" "$EVENTS"
echo "filled $EVENTS events in $(python3 -c "import time; print(round(time.time() - $START))") s, store $(du -sh "$SCRATCH/data" | cut -f1)"
echo "load before: $(sysctl -n vm.loadavg)"
for run in $(seq "$RUNS"); do
  [ "$run" = 1 ] || python3 -I "$ROOT/bench/hourly-backfill.py" undo "$STORE"
  START=$(python3 -c 'import time; print(time.time())')
  DAVY_TOKEN=$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))') \
    "$BIN" serve --data "$SCRATCH/data" --listen "127.0.0.1:$PORT" --public-url "$URL" >"$SCRATCH/server.log" 2>&1 &
  PID=$!
  until curl -sf -o /dev/null "$URL/healthz"; do
    kill -0 "$PID" 2>/dev/null || { cat "$SCRATCH/server.log"; exit 1; }
    sleep 0.1
  done
  echo "run $run: /healthz after $(python3 -c "import time; print(round(time.time() - $START, 1))") s"
  stop
done
python3 -I "$ROOT/bench/hourly-backfill.py" rows "$STORE"
echo "load after: $(sysctl -n vm.loadavg)"
