#!/usr/bin/env bash
# Runs the `#[ignore]` tests of the workspace: the ones that need a real Deno, a
# real sqld, a real workerd, a real OpenBao or the Go modules of scripts/build-wasm-fixtures.sh.
#
#   scripts/real-tests.sh [--check] [group...]     no group = all of them
#
# --check only compares the lists below with the tests that exist.
#
# Variables: EDGER_BAO_BIN, EDGER_SQLD_BIN, EDGER_WORKERD_BIN and the four EDGER_GO_WASM_* that
# build-wasm-fixtures.sh prints, each one only for the groups that use it (TOOLS);
# EDGER_DENO_BIN (default: the deno on PATH);
# REAL_TESTS_OUT, the directory of the logs (default: target/real-tests);
# REAL_TESTS_THREADS (default 3).
#
# It fails when a test fails, when a target that is listed here runs nothing, and
# when an ignored test is neither in a group nor in EXCLUDED: a new one cannot be
# left out in silence.
set -euo pipefail

# <group> <crate>/<test target>. Every ignored test of the target runs, except
# the EXCLUDED ones. The library target is named after its crate.
TARGETS='
runtime  edger-isolation/bundle_limits
runtime  edger-isolation/managed_database_process
runtime  edger-orchestrator/boot_app_failure
runtime  edger-orchestrator/bundle_cache_e2e
runtime  edger-orchestrator/compression_e2e
runtime  edger-orchestrator/deno_cache_persistent
runtime  edger-orchestrator/conditional_e2e
runtime  edger-orchestrator/egress_e2e
runtime  edger-orchestrator/external_secrets
runtime  edger-orchestrator/framework_compat
runtime  edger-orchestrator/known_secrets
runtime  edger-orchestrator/leadership_handover
runtime  edger-orchestrator/min_processes_e2e
runtime  edger-orchestrator/outside_symlinks
runtime  edger-orchestrator/request_url_origin_e2e
runtime  edger-orchestrator/saved_output
runtime  edger-orchestrator/spare_instance
runtime  edger-orchestrator/sse_pipeline
runtime  edger-orchestrator/stream_abandon_drain_e2e
runtime  edger-orchestrator/stream_cancel_e2e
runtime  edger-orchestrator/stream_detach_e2e
runtime  edger-orchestrator/stream_frame_timeout_e2e
runtime  edger-orchestrator/stream_max_duration_e2e
runtime  edger-orchestrator/streaming_e2e
runtime  edger-orchestrator/worker_metrics_e2e
sqld     edger-orchestrator/edger_orchestrator
sqld     edger-orchestrator/managed_database_egress
sqld     edger-orchestrator/managed_database_isolate
sqld     edger-orchestrator/sqld_admin
sqld     edger-orchestrator/sqld_managed_binary
sqld     edger-orchestrator/sqld_managed_cli_e2e
sqld     edger-orchestrator/sqld_provision
sqld     edger-orchestrator/sqld_quota
wasm     edger-orchestrator/go_wasm_http
wasm     edger-orchestrator/go_wasm_sqld
wasm     edger-orchestrator/sse_binary_e2e
wasm     edger-orchestrator/wasm_fullstack_binary
workerd  edger-isolation/workerd_data
workerd  edger-orchestrator/workerd_e2e
workerd  edger-orchestrator/workerd_data_e2e
workerd  edger-orchestrator/workerd_forward_e2e
workerd  edger-orchestrator/workerd_ops_e2e
workerd  edger-orchestrator/workerd_restore_e2e
workerd  edger-orchestrator/workerd_network_e2e
workerd  edger-orchestrator/workerd_websocket_e2e
workerd  edger-orchestrator/spare_workerd_e2e
'

# <group> <variable that names a file>. EDGER_DENO_BIN is of every group.
TOOLS='
runtime  EDGER_BAO_BIN
sqld     EDGER_SQLD_BIN
sqld     EDGER_GO_WASM_FIXTURE
sqld     EDGER_GO_WASM_CRUD_FIXTURE
wasm     EDGER_SQLD_BIN
wasm     EDGER_GO_WASM_FIXTURE
wasm     EDGER_GO_WASM_SSE_FIXTURE
wasm     EDGER_GO_WASM_FULLSTACK_ZIP
workerd  EDGER_WORKERD_BIN
'

# <crate>/<test target> <test>: <why it does not run here>
EXCLUDED='
edger-isolation/outside_links cost_of_the_check_with_20_thousand_files: measurement, by hand in release
edger-isolation/uds_roundtrip warm_worker_latency_probe: measurement
edger-orchestrator/perf_harness concurrent_worker_pool_1_vs_n_scale_harness: measurement
edger-orchestrator/perf_harness persistent_worker_warm_hit_baseline: measurement
edger-orchestrator/sqld_managed_cli_e2e diagnostic_one_gib_backup_progress_and_other_app_latency: one-off diagnostic
edger-orchestrator/sqld_managed_cli_e2e five_gib_budget_and_one_gib_guest_fill_preserve_other_apps: writes about 1 GiB
edger-orchestrator/sqld_managed_cli_e2e one_gib_backup_completes_restores_and_keeps_other_app_responsive: writes about 1 GiB
edger-orchestrator/edger_orchestrator sqld_registry::tests::r38::child_full_path_file_prefix: child process of another test
edger-orchestrator/edger_orchestrator sqld_registry::tests::r38::child_relative_special_names: child process of another test
edger-orchestrator/edger_orchestrator sqld_registry::tests::r38::child_try_write_lock: child process of another test
edger-orchestrator/clean_env child_prints_a_clean_environment: child process of other tests
edger-orchestrator/egress_e2e bind_failure_child: child process of another test
edger-orchestrator/sqld_admin child_no_proxy_helper: child process of another test
edger-orchestrator/sqld_managed_binary subreaper_helper_process: child process of other tests
edger-orchestrator/sqld_managed_cli_e2e subreaper_helper_process: child process of other tests
edger-orchestrator/sse_binary_e2e subreaper_helper_process: child process of other tests
'

# A target that hangs is stopped and counts as a failure.
TARGET_TIMEOUT=900

fail() {
  echo "real-tests: $*" >&2
  exit 1
}

cd "$(dirname "${BASH_SOURCE[0]}")/.."
root="$PWD"

check_only=false
if [ "${1:-}" = --check ]; then
  check_only=true
  shift
fi
known_groups="$(awk 'NF { print $1 }' <<<"$TARGETS" | sort -u)"
groups="${*:-$known_groups}"
for group in $groups; do
  grep -qxF -- "$group" <<<"$known_groups" || fail "unknown group $group (there are: ${known_groups//$'\n'/, })"
done

out="${REAL_TESTS_OUT:-$root/target/real-tests}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

# ── What exists ──
# The whole workspace in one build, as `cargo test --workspace`: alone, a crate
# would be built without the features that the others turn on, and its tests
# would not be there. The executables then run from the directory of their crate.
# The dependencies are optimized: without it, wasmtime takes longer to compile a
# Go module on four cores than the 30 s that an example gives to a request.
echo "building the tests"
cargo test --config 'profile.dev.package."*".opt-level=1' --workspace --no-run --message-format=json-render-diagnostics >"$out/build.json"
jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null)
  | [(.manifest_path | split("/") | .[-2]) + "/" + .target.name, .executable, .manifest_path] | @tsv' \
  "$out/build.json" | sort -u >"$out/targets.tsv"
[ -s "$out/targets.tsv" ] || fail "cargo listed no test target"

: >"$out/ignored.txt"
while IFS=$'\t' read -r target exe _; do
  "$exe" --ignored --list --format terse >"$out/list.txt" </dev/null || fail "$target does not list its tests"
  sed -n "s|^\(.*\): test\$|$target \1|p" "$out/list.txt" >>"$out/ignored.txt"
done <"$out/targets.tsv"
sort -u -o "$out/ignored.txt" "$out/ignored.txt"

# ── Lists against reality ──
sed -n 's/^\([^ ]* [^ ]*\): .*$/\1/p' <<<"$EXCLUDED" | sort >"$out/excluded.txt"
[ "$(awk 'NF' <<<"$EXCLUDED" | wc -l)" -eq "$(wc -l <"$out/excluded.txt")" ] ||
  fail "a line of EXCLUDED is not '<target> <test>: <reason>'"
gone="$(comm -13 "$out/ignored.txt" "$out/excluded.txt")"
[ -z "$gone" ] || fail "in EXCLUDED but not an ignored test any more:"$'\n'"$gone"
comm -23 "$out/ignored.txt" "$out/excluded.txt" >"$out/to-run.txt"

awk 'NF { print $2 }' <<<"$TARGETS" | sort >"$out/grouped.txt"
twice="$(uniq -d "$out/grouped.txt")"
[ -z "$twice" ] || fail "in more than one group: $twice"
orphans="$(awk 'NR == FNR { grouped[$1]; next } !($1 in grouped)' "$out/grouped.txt" "$out/to-run.txt")"
[ -z "$orphans" ] || fail "ignored tests in no group and not in EXCLUDED:"$'\n'"$orphans"
empty="$(awk 'NR == FNR { has[$1]; next } !($1 in has)' "$out/to-run.txt" "$out/grouped.txt")"
[ -z "$empty" ] || fail "targets of a group with no ignored test to run:"$'\n'"$empty"

echo "$(wc -l <"$out/ignored.txt") ignored tests: $(wc -l <"$out/to-run.txt") in groups, $(wc -l <"$out/excluded.txt") excluded"
if "$check_only"; then exit 0; fi

# ── Tools ──
EDGER_DENO_BIN="${EDGER_DENO_BIN:-$(command -v deno || true)}"
tools="$(for group in $groups; do awk -v group="$group" '$1 == group { print $2 }' <<<"$TOOLS"; done | sort -u)"
for name in EDGER_DENO_BIN $tools; do
  [ -f "${!name:-}" ] || fail "$name does not name a file"
  export "$name=$(realpath "${!name}")"
done
# Some tests look for deno on PATH.
PATH="$(dirname "$EDGER_DENO_BIN"):$PATH"
export PATH
"$EDGER_DENO_BIN" --version | head -1
for name in $tools; do
  case "$name" in *_BIN) "${!name}" --version | head -1 ;; esac
done

# ── Run ──
failed=()
for group in $groups; do
  group_start=$SECONDS
  group_tests=0
  for target in $(awk -v group="$group" '$1 == group { print $2 }' <<<"$TARGETS"); do
    IFS=$'\t' read -r _ exe manifest < <(awk -F '\t' -v target="$target" '$1 == target' "$out/targets.tsv")
    expected="$(awk -v target="$target" '$1 == target' "$out/to-run.txt" | wc -l)"
    skips=()
    while read -r _ test; do
      skips+=(--skip "$test")
    done < <(awk -v target="$target" '$1 == target' "$out/excluded.txt")
    log="$out/${target//\//-}.log"
    start=$SECONDS
    status=0
    # --exact: a skip leaves out that test and not the ones that contain its name.
    (cd "$(dirname "$manifest")" && CARGO_MANIFEST_DIR="$PWD" timeout --kill-after=30 "$TARGET_TIMEOUT" \
      "$exe" --ignored --exact --test-threads="${REAL_TESTS_THREADS:-3}" "${skips[@]}") \
      >"$log" 2>&1 </dev/null || status=$?
    # The last line that starts so is the one of the whole target.
    passed="$(sed -n 's/^test result: [^ ]* \([0-9]*\) passed.*/\1/p' "$log" | tail -1)"
    passed="${passed:-0}"
    group_tests=$((group_tests + passed))
    verdict=ok
    if [ "$status" -ne 0 ]; then
      verdict="FAILED (exit $status)"
    elif [ "$passed" -eq 0 ] || [ "$passed" -ne "$expected" ]; then
      verdict="FAILED (ran $passed of $expected)"
    fi
    printf '%-8s %-46s %3s/%-3s %4ss  %s\n' "$group" "$target" "$passed" "$expected" "$((SECONDS - start))" "$verdict"
    if [ "$verdict" != ok ]; then
      failed+=("$target")
      tail -n 80 "$log"
    fi
  done
  printf '%-8s %s tests in %ss\n' "$group" "$group_tests" "$((SECONDS - group_start))"
done

[ "${#failed[@]}" -eq 0 ] || fail "failed: ${failed[*]} (logs in $out)"
echo "all the real tests passed"
