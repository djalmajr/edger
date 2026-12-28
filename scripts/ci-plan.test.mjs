import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { test } from "node:test";

import { affected, plan } from "./ci-plan.mjs";

const TREE = "a".repeat(40);
const RUN = {
  conclusion: "success",
  head_commit: { tree_id: TREE },
  html_url: "https://github.com/o/r/actions/runs/7",
  path: ".github/workflows/ci.yml",
};
const RECORD = {
  expired: false,
  name: `tested-${TREE}`,
  workflow_run: { head_repository_id: 1, id: 7, repository_id: 1 },
};

function run({ files = ["README.md"], recorded = false, ...changes }) {
  return plan({
    base: "main",
    before: "b".repeat(40),
    draft: false,
    event: "pull_request",
    get: async (path) =>
      path.includes("/artifacts?") ? { artifacts: recorded ? [RECORD] : [] } : RUN,
    git: (command, option) => {
      if (command === "rev-parse") return `${TREE}\n`;
      return option === "--name-only" ? files.map((file) => `${file}\0`).join("") : "";
    },
    ref: "refs/pull/1/merge",
    repository: "o/r",
    ...changes,
  });
}

/** Everything runs: no job is skipped, and none is added. */
function assertEverything(answer) {
  const { reason, ...rest } = answer;
  assert.deepEqual(
    rest,
    { browser: false, passed: false, real: false, rust: [], skip: false },
    reason,
  );
}

test("a pull request to main runs everything", async () => {
  assertEverything(await run({}));
  // Also the one of the release, out of the draft, whatever it changes.
  assertEverything(await run({ files: ["docs/a.md"], draft: false }));
});

test("a draft runs nothing slow, and files that passed are not repeated", async () => {
  const draft = await run({ draft: true });
  assert.equal(draft.skip, true);
  assert.equal(draft.passed, false);
  const slice = await run({
    base: "release/1.0.0",
    draft: true,
    files: ["crates/edger-orchestrator/src/deploy.rs"],
  });
  assert.deepEqual([slice.skip, slice.rust, slice.browser], [true, [], false]);
  for (const event of ["push", "pull_request"]) {
    const again = await run({ event, recorded: true });
    assert.equal(again.passed && again.skip, true);
  }
});

test("a push without a record and a run asked by hand run everything", async () => {
  assertEverything(await run({ event: "push", ref: "refs/tags/v1.0.0" }));
  assertEverything(await run({ event: "workflow_dispatch", recorded: true }));
});

test("a pull request to a release runs what its files reach", async () => {
  const base = "release/1.0.0";
  const docs = await run({ base, files: ["docs/a.md", "CHANGELOG.md"] });
  assert.deepEqual([docs.skip, docs.rust, docs.browser], [true, [], false]);

  const console_ = await run({ base, files: ["workers/core/cpanel/src/main.tsx"] });
  assert.deepEqual([console_.skip, console_.browser], [true, true]);
  assert.equal(console_.rust.at(-1), "cargo test -p edger-orchestrator --test deploy_entry_file");

  const matrix = await run({ base, files: ["planning/edger/docs/compat-matrix.md"] });
  assert.equal(matrix.rust.at(-1), "cargo test -p edger-orchestrator --test compat_matrix");
  const guide = await run({ base, files: ["planning/edger/docs/workerd.md"] });
  assert.deepEqual([guide.real, guide.rust], [true, []]);

  const one = await run({ base, files: ["crates/edger-orchestrator/tests/key_hosts.rs"] });
  assert.equal(one.rust.at(-1), "cargo test -p edger-orchestrator --test key_hosts");
  assert.equal(one.rust[0], "cargo fmt -- --check");
  assert.equal(one.real, false);

  const server = await run({ base, files: ["crates/edger-orchestrator/src/deploy.rs"] });
  assert.ok(server.rust.includes("cargo test -p edger-orchestrator") && server.browser);

  const engine = await run({ base, files: ["crates/edger-isolation/src/workerd/visit.rs"] });
  assert.ok(engine.rust.includes("cargo test --workspace") && engine.real);
  const queue = await run({ base, files: ["crates/edger-worker/src/pool.rs"] });
  assert.ok(queue.real && !server.real);

  // Nothing twice: the wider command has the others.
  const both = await run({
    base,
    files: [
      "crates/edger-orchestrator/tests/key_hosts.rs",
      "crates/edger-orchestrator/src/deploy.rs",
      "crates/edger-worker/src/pool.rs",
    ],
  });
  assert.deepEqual(
    both.rust.filter((command) => command.startsWith("cargo test")),
    ["cargo test --workspace"],
  );
  assert.ok(both.rust.some((command) => command.includes("tests/properties")));
});

test("one file that reaches more makes the pull request to a release run everything", async () => {
  for (const file of [
    "Cargo.lock",
    "Cargo.toml",
    "crates/edger-worker/Cargo.toml",
    "crates/edger-core/src/lib.rs",
    "crates/edger-isolation/src/multiproc_harness.mjs",
    "crates/edger-orchestrator/tests/support/edger_port.rs",
    "crates/edger-orchestrator/tests/spare_lab/mod.rs",
    ".github/workflows/ci.yml",
    "Dockerfile",
    "scripts/real-tests.sh",
    "tests/properties/Cargo.toml",
    "workers/bun.lock",
    "workers/examples/sse-deno/index.ts",
    "a-new-folder/file.txt",
    "crates/edger-orchestrator/tests/a b;c.rs",
  ])
    assertEverything(await run({ base: "release/1.0.0", files: ["docs/a.md", file] }));
  assertEverything(await run({ base: "release/1.0.0", files: [] }));
});

test("the commands name things that exist", () => {
  const files = execFileSync("git", ["ls-files", "-z"], { encoding: "utf8" }).split("\0");
  const commands = new Set(files.filter(Boolean).flatMap((file) => affected([file]).rust ?? []));
  assert.ok(commands.size > 50);
  for (const command of commands) {
    const [, crate, target] = command.match(/^cargo test -p (\S+)(?: --test (\S+))?/) ?? [];
    if (crate) assert.ok(existsSync(`crates/${crate}/Cargo.toml`), command);
    if (target) assert.ok(existsSync(`crates/${crate}/tests/${target}.rs`), command);
  }
});
