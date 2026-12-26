# Browser tests

The console and the WebIDE in a real, headless Chromium against the real `edger`
binary. No AI model is involved. Each test starts its own EdgeR on a free port of 127.0.0.1,
with a root key made on the spot and every file in one temporary directory
that is removed at the end, so the tests run in any order. An interrupted run
(Ctrl-C, SIGTERM) also ends EdgeR and removes the directory; SIGKILL on the
runner does not, and leaves `edger-browser-*` in the temporary directory.

Each journey of `workers/core/cpanel/e2e/flows/`, and each of the three of
`workers/core/webide/e2e/flows/` that its README lists, has one test or more;
their titles start with the `id` of the journey. `service-worker-scope`,
`apps-address` and `apps-address-switch` are not journeys: they test rules of the
server that only a browser can show. The last two give the apps an address of
their own, `apps.localhost`, which the browser takes to this machine without DNS;
`apps-address-switch` starts EdgeR without it and then again with it, on the same
port.

## Prepare

Node 24, Bun, Deno 2.9.8 on `PATH` (or `EDGER_DENO_BIN`), Rust and Linux.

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
