#!/usr/bin/env bash
# The tests that depend on the machine as much as on the code: the ones that start the
# real `edger`, with its ports, locks and signals, and the queue of the processes. A
# release repeats them even when its files were already tested (EDG-194). `--list`
# prints the targets and runs nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

starts='CARGO_BIN_EXE_edger'
tests=crates/edger-orchestrator/tests
for lab in $(cd "$tests" && grep -l "$starts" ./*/mod.rs); do
  starts+="|^mod $(basename "$(dirname "$lab")");"
done
targets=()
while read -r file; do
  targets+=(--test "$(basename "$file" .rs)")
done < <(grep -lE "$starts" "$tests"/*.rs)
[ "${#targets[@]}" -gt 0 ]

if [ "${1:-}" = --list ]; then
  printf '%s\n' "${targets[@]}" | grep -vx -- --test
  exit
fi
cargo test -p edger-worker
cargo test -p edger-orchestrator "${targets[@]}"
