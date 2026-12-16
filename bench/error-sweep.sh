#!/bin/bash
# Usage: bench/error-sweep.sh [runs]
# Times the error sweep on 300,000 events received over 100 days, kept 10
# days, with the events in one issue and spread round robin over 1,000,
# each with the delete triggers of issue_days and event_hourly and without
# them (examples/error_sweep.rs), RUNS times each. Run it at normal
# priority: under `taskpolicy -b` it measures the scheduler. See "Errors"
# in docs/design.md.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
RUNS="${1:-3}"
cargo build --release -j 4 --example error_sweep 2>&1 | tail -1
SCRATCH="${BENCH_DIR:-$ROOT/.scratch}/error-sweep-$$"
trap 'rm -rf "$SCRATCH"' EXIT
echo "load before: $(sysctl -n vm.loadavg)"
for issues in 1 1000; do
  for mode in with bare; do
    for _ in $(seq "$RUNS"); do
      rm -rf "$SCRATCH" && mkdir -p "$SCRATCH"
      if [ "$mode" = bare ]; then set -- bare; else set --; fi
      "$ROOT/target/release/examples/error_sweep" "$SCRATCH" "$issues" "$@" | tail -1 | sed "s/^/$issues issues, /"
    done
  done
done
echo "load after: $(sysctl -n vm.loadavg)"
