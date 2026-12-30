# Validation

What has to be proved before a change of EdgeR is done.

## Scope

Every change of the server, the console, the WebIDE, the chart, the image and the scripts. It adds to the review and to green CI, and replaces neither. A change of documentation alone needs only `contract`.

A layer that the change does not touch is `n/a`, with the reason.

## When each thing runs

- **While you work:** the tests by name of what changed, with at least one through what a person uses (the route, the binary or the screen). The report says what did not run.
- **A pull request to `release/X.Y.Z`:** what its files reach (`scripts/ci-plan.mjs`), which is what lets it in, with the review closed. A file that reaches more than its own tests, or that no rule knows, runs everything. A change of the server runs all of its tests, and one of the engines, of the queue of the processes, or of what the server does with sqld, WASM, the egress, SSE or the secrets also runs the ones marked `#[ignore]`.
- **The end of a release:** everything, once, with all of it inside. The sign is the pull request of the release to `main` leaving the draft; in the draft nothing slow runs. Only that run lets the release into `main`. Nothing is published or installed from the branch before it.
- **A pull request straight to `main`:** everything, once.
- **`main`:** CI compares the tree of Git with the ones that passed (`scripts/tested-tree.mjs`) and does not repeat the tests of the same files. It repeats them when the files are others, when it cannot tell, and when a `Cargo.toml`, a `Cargo.lock` or the version of Rust changed for more than a release, because the pull requests start from the cache of `main`.
- **A tag:** the same comparison. It always builds and visits the image, checks the chart, the secrets and the advisories, and, when it does not repeat all the tests, runs `scripts/process-tests.sh`.
- **By hand** (`gh workflow run ci.yml --ref <ref>`): everything, whatever passed before.

GitHub takes a skipped check for a green one. Before a merge to `main`, read the run of that very commit, started after the draft: for some seconds the skipped checks of the draft still show. A change of the title or of the text of a pull request starts its run again.

What passed counts for 14 days. A skipped or cancelled run counts for nothing.

### What always asks for everything

A change of `Cargo.lock`, of a `Cargo.toml`, of the version or features of Rust, of `crates/edger-core`, of what the tests share (`tests/support/` and the folders next to it), of `multiproc_harness.mjs`, of the versions of Deno, workerd, sqld or Go, of the image, of the examples or of `.github/`. The rules are in `RULES` of `scripts/ci-plan.mjs`. In a release these changes go in first.

### What costs the most

In CI: `Rust workspace` 16 to 20 min, `Tests with the real binary` 20 to 24, `Optional OTLP integration` 12 to 15, `Browser tests` and `Container image` 6 to 7 each.

### Tests that depend on the machine

The ones that start the real `edger`, with its ports, locks and signals, and the queue of the processes: `scripts/process-tests.sh --list` names them. They run again in each release. The browser tests start it too, and a release of files already tested repeats neither them nor the ones marked `#[ignore]`, which need sqld, workerd or Go. One that fails now and then is not green because it passed at the second try: find the cause.

## Preconditions

- The version of Rust of `rust-toolchain@` in `.github/workflows/ci.yml`: `rustc --version`. An older or newer one may give other warnings.
- `deno --version`, for `unit` and `integration`: some tests of the workspace start a real Deno.
- For `integration`, the programs that `scripts/real-tests.sh` names in its first lines (sqld, workerd, OpenBao and the Go modules), in the versions of the CI.
- For `contract`: Helm 4 (`helm version`), Bun, ripgrep, and `bun install --frozen-lockfile` in `workers/`.
- For `e2e`: what `tests/browser/README.md` asks for.

## Test layers

- unit: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt -- --check`
- integration: manual: `scripts/real-tests.sh`, with the variables that it names; in CI, the job `Tests with the real binary`
- contract: `node --test scripts/*.test.mjs && bash charts/edger/tests/render-check.sh && planning/edger/scripts/cpanel-ui-gate.sh`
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
