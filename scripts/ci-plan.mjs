// What a CI run has to test (EDG-194).
//
// - The files already passed (`tested-tree.mjs`): nothing again.
// - A pull request to `release/**`: only what its files reach. The complete run comes
//   once, at the end, in the pull request of the release to `main`.
// - A draft: nothing that is slow. Out of the draft, the complete run starts.
// - Everything else, and any doubt: everything.
import { execFileSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

import { testedBefore } from "./tested-tree.mjs";

const CHECKS = [
  "cargo fmt -- --check",
  "cargo clippy --workspace --all-targets -- -D warnings",
];
const PROPERTIES =
  "(cd tests/properties && cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt -- --check)";
const SERVER = ["cargo test -p edger-orchestrator", PROPERTIES];
// Of all the crates at once: alone, one of them is built without the features that the
// server asks of it, and the tests of those features do not exist.
const WORKSPACE = "cargo test --workspace";

/** The first rule that a path matches says what it reaches. No rule: everything. */
const RULES = [
  // Rust tests read these two, and the apps of the console below.
  [/^planning\/edger\/docs\/workerd\.md$/, () => ({ real: true })],
  [
    /^planning\/edger\/docs\/compat-matrix\.md$/,
    () => ({ rust: ["cargo test -p edger-orchestrator --test compat_matrix"] }),
  ],
  // The other jobs read them, and those run always.
  [/^(planning|docs|skills|follow-ups|coverage-records|tools\/coverage)\//, () => ({})],
  [/^[^/]+\.md$|^LICENSE$/, () => ({})],
  // The harness of every JS app, and what the tests share.
  [/^crates\/.*\.mjs$|^crates\/[^/]+\/tests\/.+\//, () => undefined],
  [
    /^crates\/edger-orchestrator\/tests\/([a-z0-9_]+)\.rs$/,
    ([, name]) => ({ rust: [`cargo test -p edger-orchestrator --test ${name}`] }),
  ],
  // What only the tests marked `#[ignore]` see: the engines, the queue of their processes,
  // and the parts of the server that talk to another program.
  [
    /^crates\/((edger-isolation|edger-worker)\/src\/|edger-orchestrator\/src\/.*(workerd|sqld|wasm|egress|sse|database|secret))/,
    () => ({ browser: true, real: true, rust: [WORKSPACE, PROPERTIES] }),
  ],
  [/^crates\/edger-orchestrator\/src\//, () => ({ browser: true, rust: SERVER })],
  [
    /^crates\/(edger-isolation|edger-worker|edger-mcp)\/(src|tests)\//,
    () => ({ browser: true, rust: [WORKSPACE, PROPERTIES] }),
  ],
  [/^tests\/properties\/(tests|src)\//, () => ({ rust: [PROPERTIES] })],
  // Rust tests compare constants of the server with the values of the chart.
  [/^charts\//, () => ({ rust: ["cargo test -p edger-orchestrator --test boot_app_failure"] })],
  [
    /^workers\/(core|ui)\//,
    () => ({
      browser: true,
      rust: ["cargo test -p edger-orchestrator --test deploy_entry_file"],
    }),
  ],
  [/^tests\/browser\//, () => ({ browser: true })],
];

/** The commands and jobs that a list of changed files asks for. */
export function affected(files) {
  if (files.length === 0) return { all: "no file changed" };
  const rust = new Set();
  let browser = false;
  let real = false;
  for (const file of files) {
    const rule = RULES.find(([pattern]) => pattern.test(file));
    const reached = rule?.[1](file.match(rule[0]));
    if (!reached) return { all: file };
    for (const command of reached.rust ?? []) rust.add(command);
    browser ||= reached.browser === true;
    real ||= reached.real === true;
  }
  // The tests of the workspace have the ones of each crate, and those of a crate each file.
  const wider = [WORKSPACE, SERVER[0]].find((command) => rust.has(command));
  const commands = [...rust].filter(
    (command) => !wider || command === wider || !command.startsWith("cargo test"),
  );
  return { browser, real, rust: commands.length > 0 ? [...CHECKS, ...commands] : [] };
}

const EVERYTHING = { browser: false, passed: false, real: false, rust: [], skip: false };

export async function plan({ base, draft, event, git, ...rest }) {
  if (event !== "push" && event !== "pull_request")
    return { ...EVERYTHING, reason: `everything: the event is ${event}` };
  const before = await testedBefore({ git, ...rest });
  if (before.passed)
    return { ...EVERYTHING, passed: true, reason: `nothing again: ${before.reason}`, skip: true };
  if (event === "pull_request" && draft)
    return { ...EVERYTHING, reason: "nothing slow: it is a draft", skip: true };
  if (event === "pull_request" && base.startsWith("release/")) {
    // The commit that GitHub made to test the pull request on top of its base.
    const files = git("diff", "--name-only", "-z", "--no-renames", "HEAD^1", "HEAD");
    const reached = affected(files.split("\0").filter(Boolean));
    if (reached.all)
      return { ...EVERYTHING, reason: `everything: ${reached.all} reaches more than its own tests` };
    return { ...EVERYTHING, ...reached, reason: "what the files reach, for a release", skip: true };
  }
  return { ...EVERYTHING, reason: `everything: ${before.reason}` };
}

async function main(env) {
  const get = async (path) => {
    const answer = await fetch(`${env.GITHUB_API_URL}${path}`, {
      headers: {
        accept: "application/vnd.github+json",
        authorization: `Bearer ${env.GITHUB_TOKEN}`,
      },
      signal: AbortSignal.timeout(20_000),
    });
    if (!answer.ok) throw new Error(`HTTP ${answer.status}`);
    return answer.json();
  };
  let answer;
  try {
    answer = await plan({
      base: env.GITHUB_BASE_REF,
      before: env.BEFORE,
      draft: env.DRAFT === "true",
      event: env.GITHUB_EVENT_NAME,
      get,
      git: (...args) => execFileSync("git", args, { encoding: "utf8" }),
      ref: env.GITHUB_REF,
      repository: env.GITHUB_REPOSITORY,
    });
  } catch (error) {
    answer = { ...EVERYTHING, reason: `everything: could not tell, ${error.message}` };
  }
  console.log(`CI plan: ${answer.reason}`);
  if (answer.rust.length > 0) console.log(answer.rust.join("\n"));
  const outputs = [
    `passed=${answer.passed}`,
    `skip=${answer.skip}`,
    `browser=${answer.browser}`,
    `real=${answer.real}`,
    `rust=${answer.rust.join(" && ")}`,
  ];
  appendFileSync(env.GITHUB_OUTPUT, `${outputs.join("\n")}\n`);
  appendFileSync(env.GITHUB_STEP_SUMMARY, `CI plan: ${answer.reason}\n`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) await main(process.env);
