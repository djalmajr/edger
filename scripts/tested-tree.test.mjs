import assert from "node:assert/strict";
import { test } from "node:test";

import { needsNewCache, testedBefore } from "./tested-tree.mjs";

const TREE = "a".repeat(40);
const URL = "https://github.com/o/r/actions/runs/7";

/** A push to `main` of a tree that a complete run proved, but for `changes`. */
function push({ artifact, packages = "", run, workflow = "", ...changes } = {}) {
  const asked = [];
  const record = {
    expired: false,
    name: `tested-${TREE}`,
    workflow_run: { head_repository_id: 1, id: 7, repository_id: 1 },
    ...artifact,
  };
  return {
    asked,
    before: "b".repeat(40),
    get: async (path) => {
      asked.push(path);
      return path.includes("/artifacts?")
        ? { artifacts: [record] }
        : {
            conclusion: "success",
            head_commit: { tree_id: TREE },
            html_url: URL,
            path: ".github/workflows/ci.yml",
            ...run,
          };
    },
    git: (command, ...args) => {
      if (command === "rev-parse") return `${TREE}\n`;
      if (command !== "diff") return "";
      return args.includes("*Cargo.lock") ? packages : workflow;
    },
    ref: "refs/heads/main",
    repository: "o/r",
    ...changes,
  };
}

test("a tree that passed is not tested again, on main and on a tag", async () => {
  for (const ref of ["refs/heads/main", "refs/tags/v1.0.0"]) {
    const input = push({ ref });
    assert.deepEqual(await testedBefore(input), {
      passed: true,
      reason: `the tree ${TREE} passed in ${URL}`,
    });
    assert.equal(
      input.asked[0],
      `/repos/o/r/actions/artifacts?name=tested-${TREE}&per_page=20`,
    );
  }
});

const REFUSED = {
  "a tree without a record": { get: async () => ({ artifacts: [] }) },
  "a record of another tree": { artifact: { name: `tested-${"c".repeat(40)}` } },
  "an expired record": { artifact: { expired: true } },
  "a record of a fork": {
    artifact: { workflow_run: { head_repository_id: 2, id: 7, repository_id: 1 } },
  },
  "a record without a run": { artifact: { workflow_run: null } },
  "a run that failed": { run: { conclusion: "failure" } },
  "a run that has not ended": { run: { conclusion: null } },
  "a run for another tree": { run: { head_commit: { tree_id: "d".repeat(40) } } },
  "a run without a commit": { run: { head_commit: null } },
  "a run of another workflow": { run: { path: ".github/workflows/other.yml" } },
  "other packages, on main": { packages: '-checksum = "1"\n+checksum = "2"\n' },
  "another Rust, on main": { workflow: "+      - uses: dtolnay/rust-toolchain@2.0\n" },
};
for (const [name, changes] of Object.entries(REFUSED))
  test(`${name}: the tests run`, async () => {
    assert.equal((await testedBefore(push(changes))).passed, false);
  });

test("other packages do not matter to a tag, which writes no cache", async () => {
  const input = push({ packages: '+checksum = "2"\n', ref: "refs/tags/v1.0.0" });
  assert.equal((await testedBefore(input)).passed, true);
});

test("everything but the versions of the workspace asks for a new cache", () => {
  const release = [
    "diff --git a/Cargo.lock b/Cargo.lock",
    "--- a/Cargo.lock",
    "+++ b/Cargo.lock",
    '@@ -1 +1 @@ name = "edger-core"',
    '-version = "0.3.1"',
    '+version = "0.3.2"',
    "",
  ].join("\n");
  assert.equal(needsNewCache(release, ""), false);
  for (const line of [
    '+checksum = "2"',
    '+source = "git+https://github.com/a/b#1"',
    '+ "tower-http",',
    '-tokio = { version = "1", features = ["rt"] }',
    '+features = ["fs"]',
    "+[profile.dev]",
  ])
    assert.equal(needsNewCache(`${release}${line}\n`, ""), true, line);
  assert.equal(needsNewCache("", "+      - uses: actions/checkout@v8\n"), false);
  assert.equal(needsNewCache("", "-      - uses: dtolnay/rust-toolchain@1.99\n"), true);
});
