// The sources `console` and `explore` of coverage.config.json: builds the console with counters
// and runs its journeys, or explores one, against a measured EdgeR. tools/coverage/server.mjs
// starts it, after it built that EdgeR.
import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const browser = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const repo = resolve(browser, "../..");
const cpanel = join(repo, "workers/core/cpanel");

if (!process.env.COVERAGE_DIR) throw new Error("COVERAGE_DIR is not set: node tools/coverage/coverage.mjs run --only console");
// Of this run alone: another one can be going on.
const core = join(resolve(process.env.COVERAGE_DIR), "core");

function run(command, args, options) {
  const { error, status } = spawnSync(command, args, { stdio: "inherit", ...options });
  if (error) throw error;
  if (status !== 0) process.exit(status ?? 1);
}

process.once("exit", () => rmSync(core, { force: true, recursive: true }));
for (const app of ["cpanel", "webide"]) {
  mkdirSync(join(core, app, "dist"), { recursive: true });
  cpSync(join(repo, "workers/core", app, "manifest.yaml"), join(core, app, "manifest.yaml"));
}
// The journeys of the console open no page of the WebIDE, which is not measured.
writeFileSync(join(core, "webide/dist/index.html"), "<!doctype html><title>not built</title>\n");
run(join(cpanel, "node_modules/.bin/vite"), ["build", "--config", join(browser, "measured/console.vite.config.mjs")], {
  cwd: cpanel,
  env: { ...process.env, COVERAGE_CONSOLE_OUT: join(core, "cpanel/dist") },
});

// `explore <journey>` is one exploration with an AI model (explore/run.ts).
const [mode, ...explored] = process.argv.slice(2);
if (mode !== undefined && mode !== "explore") throw new Error(`unknown argument ${mode}`);

// The journeys are the files of the console, and each one has its tests.
const tests = readdirSync(join(cpanel, "e2e/flows"))
  .filter((name) => name.endsWith(".md"))
  .map((name) => `tests/${name.replace(/\.md$/, ".e2e.ts")}`);
for (const test of tests) if (!existsSync(join(browser, test))) throw new Error(`there is no ${test}`);
const [program, args] = mode === "explore" ? ["node", ["explore/run.ts", ...explored]] : ["bun", ["run", "test", ...tests]];
run(program, args, {
  cwd: browser,
  env: {
    ...process.env,
    EDGER_BIN: join(repo, "target/debug/edger"),
    EDGER_CORE_DIR: core,
    NODE_OPTIONS: ["browser-hook.mjs", "reload-hook.mjs"].map((hook) => `"--import=${join(browser, "measured", hook)}"`).join(" "),
  },
});
