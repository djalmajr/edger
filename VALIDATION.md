# Validation

What has to be proved before a change of EdgeR is done.

## Scope

Every change of the server, the console, the WebIDE, the chart, the image and the scripts. It adds to the review and to green CI, and replaces neither. A change of documentation alone needs only `contract`.

A layer that the change does not touch is `n/a`, with the reason. CI runs all of them on every pull request; here, run the ones that the change touches.

## Preconditions

- The version of Rust of `rust-toolchain@` in `.github/workflows/ci.yml`: `rustc --version`. An older or newer one may give other warnings.
- `deno --version`, for `unit` and `integration`: some tests of the workspace start a real Deno.
- For `integration`, the programs that `scripts/real-tests.sh` names in its first lines (sqld, workerd and the Go modules), in the versions of the CI.
- For `contract`: Helm 4 (`helm version`), Bun, ripgrep, and `bun install --frozen-lockfile` in `workers/`.
- For `e2e`: what `tests/browser/README.md` asks for.

## Test layers

- unit: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt -- --check`
- integration: manual: `scripts/real-tests.sh`, with the variables that it names; in CI, the job `Tests with the real binary`
- contract: `bash charts/edger/tests/render-check.sh && planning/edger/scripts/cpanel-ui-gate.sh`
- e2e: manual: `bun run test` in `tests/browser`, with the server and the console compiled; in CI, the job `Browser tests`
- mutation: manual: break the rule that the new test protects, see the test fail, and put the rule back; one line in the report for each
- properties: `cd tests/properties && cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt -- --check`
- image: manual: `scripts/image-smoke.sh <image>`; in CI, the job `Container image`
- coverage: manual: the weekly workflow `coverage.yml`, also by hand; a number, never a gate (`planning/edger/docs/coverage.md`)

## Items

1. The layers above that the change touches (required).
2. A corrected defect has a test that fails without the correction (required).
3. A change of a rule of access, of a path or of the text of a request: the refusal is tested, and not only what is accepted (required when it applies).
4. A change of the queue of the processes or of the handover between instances: `tests/properties/tests/pool.rs` or `leader.rs` knows the new state (required when it applies).
5. A change of a journey of the console or of the WebIDE: the file of the journey and its browser test change together (required when it applies).
6. A new variable or option: its default keeps what an installed version does, and the chart and the guide in `planning/edger/docs/` say it (required when it applies).
7. All the jobs of `.github/workflows/ci.yml` pass on the commit that goes in (required).

## Evidence

The report of the change has the commands, how many tests ran and what failed, with secrets and private addresses removed. A skipped or ignored test is said by its name. The logs of the real and of the browser tests stay in the artifacts of the CI run.

## Results

- PASS: ran and passed.
- FAIL: ran and failed.
- NOT RUN: could run, and did not.
- BLOCKED: a precondition is missing; the item names which.

The overall result is the worst one, in this order: FAIL, BLOCKED, NOT RUN, PASS. A command that ends well and exercised nothing is NOT RUN.

## What this does not prove

- An installation: the update of a running EdgeR, its data and its proxy are checked where it is installed.
- Another system than Linux on x86-64.
- The engine workerd beyond the group `workerd` of the real tests: it is experimental.
- How much the server holds: no layer measures load.
