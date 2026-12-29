# Browser tests

The console and the WebIDE in a real, headless Chromium against the real `edger`
binary. The tests use no AI model. Each test starts its own EdgeR on a free port of 127.0.0.1,
with a root key made on the spot and every file in one temporary directory
that is removed at the end, so the tests run in any order. An interrupted run
(Ctrl-C, SIGTERM) also ends EdgeR and removes the directory; SIGKILL on the
runner does not, and leaves `edger-browser-*` in the temporary directory.

Each journey of `workers/core/cpanel/e2e/flows/`, and each of those of
`workers/core/webide/e2e/flows/` that its README lists, has one test or more;
their titles start with the `id` of the journey. `service-worker-scope`,
`apps-address` and `apps-address-switch` are not journeys: they test rules of the
server that only a browser can show. The last two give the apps an address of
their own, `apps.localhost`, which the browser takes to this machine without DNS;
`apps-address-switch` starts EdgeR without it and then again with it, on the same
port.

## Prepare

Node 24, Bun, Deno 2.9.10 on `PATH` (or `EDGER_DENO_BIN`), Rust and Linux.

```sh
cargo build -p edger-orchestrator --bin edger
(cd workers && bun install --frozen-lockfile && bun run build)
cd tests/browser
bun install --frozen-lockfile
npx e2e-web install chromium   # on a bare Linux: add --with-deps
```

After a change in the console, in the WebIDE or in the server, build that part
again. To test another binary, set `EDGER_BIN` (a relative path starts at the repository root).

## Run

```sh
bun run test                                     # everything
bun run test tests/publish-an-app.e2e.ts         # one file
bun run typecheck
```

## See a failure

- `.e2e/results/<test>/trace.md`: each step, the screen and the screenshot at the failure.
- `.logs/<journey>-<n>.log`: the output of one EdgeR. `n` counts the tests of
  that journey in the order they ran. `bun run test` starts with an empty `.logs`.

`bun run redact` removes the generated keys, passwords and sessions from those
files. CI runs it before the upload of the `browser-tests` artifact, which
exists only for a failed run.

A test marked `test.fail` describes a known defect of the product. It starts to
fail when the defect is fixed: remove the mark then.

Everything after the mark may fail, an EdgeR that crashed included. So call
`await edger.stop()` right before it: a crash is then still a failure.

## Explore with an AI model

`explore/run.ts` sends a model through one journey of the console, to look for what
the tests did not think of. It starts an EdgeR of its own on this machine, with the
start state and the accounts of `explore/charters.ts`, and removes it at the end. CI never runs it.

```sh
export E2E_MODEL_ID=<model>
export E2E_MODEL_BASE_URL=<OpenAI-compatible address> E2E_MODEL_API_KEY=<key>
# or, for a provider of your OpenCode profile: export E2E_MODEL_PROVIDER=<name>
npx e2e doctor --config e2e.explore.config.ts --check-model
node explore/run.ts sign-in-and-out --max-steps 20 --timeout 3600000
```

The findings are in `.e2e/explore-<journey>/report.json`, with a screenshot of each.
Each one is a claim of the model until a test shows it: write that test, or say why it is no defect.
The exit code is 0 with findings too. Read the steps before recording: they have to go through the journey.

To count what the exploration used, and keep the record in Git, from the root of the repository:

```sh
node tools/coverage/coverage.mjs run --only explore --journey sign-in-and-out -- \
  node tools/coverage/server.mjs run node tests/browser/measured/run.mjs \
  explore sign-in-and-out --max-steps 20 --timeout 3600000
node tools/coverage/coverage.mjs record --journey sign-in-and-out
```
