#!/bin/bash
# Usage: bench/trigger-cost.sh [runs] [events] [per-transaction]
# Makes a fresh store with one project and times what the triggers on
# events cost an insert and a delete, in memory and in a file, with the
# writer's temp_store and SQLite's default (bench/trigger-cost.py), with
# per-transaction events to a transaction, 1,000 by default. Run it
# at normal priority: under `taskpolicy -b` it measures the scheduler. See
# "Errors" and "Comparing cohorts" in docs/design.md.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
RUNS="${1:-5}"; EVENTS="${2:-200000}"; PER="${3:-1000}"
cargo build --release -j 4 --bin davy 2>&1 | tail -1
SCRATCH="${BENCH_DIR:-$ROOT/.scratch}/trigger-cost-$$"
mkdir -p "$SCRATCH"
trap 'rm -rf "$SCRATCH"' EXIT
"$ROOT/target/release/davy" project create bench --data "$SCRATCH/data" --public-url http://localhost > /dev/null
echo "load before: $(sysctl -n vm.loadavg)"
python3 -I "$ROOT/bench/trigger-cost.py" "$SCRATCH/data/davy.sqlite" "$RUNS" "$EVENTS" "$PER"
echo "load after: $(sysctl -n vm.loadavg)"
