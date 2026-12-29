// Explores one journey of the console with an AI model, against an EdgeR of its
// own on this machine: node explore/run.ts <journey> [options of `e2e explore`]
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { constants } from "node:os";
import { resolve } from "node:path";

import { CONSOLE_PATH } from "../lib/console.ts";
import { startRuntime } from "../lib/journey.ts";
import { CHARTERS, writePackages } from "./charters.ts";

const [id = "", ...options] = process.argv.slice(2);
const charter = Object.hasOwn(CHARTERS, id) ? CHARTERS[id] : undefined;
if (!charter) throw new Error(`usage: node explore/run.ts <${Object.keys(CHARTERS).join(" | ")}> [options of e2e explore]`);
if (charter.goal.length > 2000) throw new Error(`the charter of ${id} has ${charter.goal.length} characters`);

const root = resolve(import.meta.dirname, "..");
writePackages(id);
const output = process.env.EXPLORE_OUTPUT ?? `.e2e/explore-${id}`;

// An interruption ends the model, and then what is below cleans up as at any other end.
let explorer: ChildProcess | undefined;
let interrupted: NodeJS.Signals | undefined;
const endExplorer = (signal: NodeJS.Signals) => {
  if (explorer?.pid === undefined || explorer.exitCode !== null || explorer.signalCode !== null) return;
  // Its group: the browser is in it.
  process.kill(-explorer.pid, signal);
};
for (const signal of ["SIGHUP", "SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => {
    if (interrupted) return;
    interrupted = signal;
    endExplorer(signal);
    setTimeout(() => endExplorer("SIGKILL"), 10_000).unref();
  });
}

const edger = await startRuntime(id);
let status = 1;
try {
  const accounts = {
    root: { password: edger.rootPassword, username: "root" },
    token: { password: edger.rootKey, username: "token" },
    ...(await charter.prepare?.(edger)),
  };
  const users = Object.entries(accounts).flatMap(([name, { password, username }]) => [
    [`E2E_USER_${name.toUpperCase()}_USERNAME`, username],
    [`E2E_USER_${name.toUpperCase()}_PASSWORD`, password],
  ]);
  const args = ["explore", "--config", "e2e.explore.config.ts", "--output", output, ...options, charter.goal];
  const ended = new Promise<number>((done, fail) => {
    if (interrupted) return done(1);
    explorer = spawn(resolve(root, "node_modules/.bin/e2e"), args, {
      cwd: root,
      detached: true,
      env: {
        ...process.env,
        ...Object.fromEntries(users),
        EXPLORE_ACCOUNTS: Object.keys(accounts).join(","),
        EXPLORE_URL: edger.url + CONSOLE_PATH,
      },
      stdio: "inherit",
    });
    explorer.once("error", fail).once("exit", (code) => done(code ?? 1));
  });
  status = await ended;
  // 1 also means that there are findings, which is what an exploration is for.
  // Who records it says whether its steps went through the journey.
  if (status === 1 && !interrupted) {
    const { errors, explore } = JSON.parse(readFileSync(resolve(root, output, "report.json"), "utf8")).run;
    if (["finished", "step-limit"].includes(explore.ended) && errors.length === 0) status = 0;
  }
} finally {
  try {
    await edger.stop();
  } finally {
    // Nothing with a key stays on disk, however the exploration and EdgeR ended.
    // Only the files of this one: another can be running.
    const left = [output, edger.logFile].filter((path) => existsSync(resolve(root, path)));
    const cleaned = spawnSync("node", ["lib/redact-results.ts", ...left], { cwd: root, stdio: "inherit" });
    if (cleaned.status !== 0) status = 1;
  }
}
process.exitCode = interrupted ? 128 + constants.signals[interrupted] : status;
