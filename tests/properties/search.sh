#!/usr/bin/env bash
# The long search of the weekly workflow: many more cases of every test than a
# pull request runs. A new test file is taken by itself.
set -euo pipefail
cd "$(dirname "$0")"
status=0
for file in tests/*.rs; do
  test="$(basename "$file" .rs)"
  case "$test" in
    leader) cases=2000 ;; # each one starts instances over a real directory
    files) cases=50000 ;; # each one writes a directory
    *) cases=200000 ;;
  esac
  PBT_MAX_RUNS="$cases" cargo test --test "$test" || status=1
done
exit "$status"
