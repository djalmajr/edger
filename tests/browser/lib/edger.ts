import { type ChildProcess, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, open, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

import { descendants, isAlive } from "./processes.ts";

const REPO = resolve(import.meta.dirname, "../../..");
const CORE_APPS = ["cpanel", "webide"];
const READY_LIMIT_MS = 60_000;
// Above the 36 s that EdgeR itself takes at most to stop.
const STOP_LIMIT_MS = 40_000;

export type EdgerOptions = {
  /** Path of the `edger` binary. Default: `EDGER_BIN`, then `target/debug/edger`. */
  binary?: string;
  /** Directory of the core apps, each one with its `dist`. Default: `workers/core`. */
  coreDir?: string;
  /** File that receives the output of the process. */
  logFile: string;
  rootKey: string;
  /** Password of the console user `root`; without it only the token form is on. */
  rootPassword?: string;
};

export type Edger = {
  /** Directory that holds apps, overlays and state. `stop` removes it. */
  readonly dir: string;
  readonly pid: number;
  readonly url: string;
  /** SIGTERM, wait for the exit, remove the directory, refuse a process left behind. */
  stop(): Promise<void>;
};

function requireBuild(binary: string, coreDir: string): void {
  if (!existsSync(binary)) {
    throw new Error(
      `EdgeR binary not found at ${binary}. Build it with: cargo build -p edger-orchestrator --bin edger`,
    );
  }
  for (const app of CORE_APPS) {
    const page = join(coreDir, app, "dist/index.html");
    if (!existsSync(page)) {
      throw new Error(
        `Console build not found at ${page}. Build it with: cd workers && bun install --frozen-lockfile && bun run build`,
      );
    }
  }
}

async function freePort(): Promise<number> {
  const server = createServer();
  await new Promise<void>((done, fail) => {
    server.once("error", fail);
    server.listen(0, "127.0.0.1", done);
  });
  const address = server.address();
  await new Promise((done) => server.close(done));
  if (address === null || typeof address === "string") throw new Error("no TCP port");
  return address.port;
}

function hasExited(child: ChildProcess): boolean {
  return child.exitCode !== null || child.signalCode !== null;
}

async function waitUntil(condition: () => boolean, limitMs: number): Promise<boolean> {
  const deadline = Date.now() + limitMs;
  while (!condition()) {
    if (Date.now() > deadline) return false;
    await delay(25);
  }
  return true;
}

/** Starts the real binary on a free port of 127.0.0.1, with everything it writes in one temporary directory. */
export async function startEdger(options: EdgerOptions): Promise<Edger> {
  const binary = resolve(REPO, options.binary ?? process.env.EDGER_BIN ?? "target/debug/edger");
  const coreDir = resolve(REPO, options.coreDir ?? "workers/core");
  requireBuild(binary, coreDir);

  const dir = await mkdtemp(join(tmpdir(), "edger-browser-"));
  const paths = {
    apps: join(dir, "apps"),
    deno: join(dir, "deno"),
    overlays: join(dir, "overlays"),
    state: join(dir, "state"),
  };
  for (const path of Object.values(paths)) await mkdir(path);

  const port = await freePort();
  // Built from nothing: a variable of the developer's shell never changes a test.
  const env: NodeJS.ProcessEnv = {
    DENO_DIR: paths.deno,
    EDGER_API_KEYS_DB: join(paths.state, "api-keys.db"),
    EDGER_BIND: "127.0.0.1",
    EDGER_CORE_WORKER_DIR: coreDir,
    EDGER_CORE_WORKER_OVERLAY_DIR: paths.overlays,
    HOME: paths.state,
    PATH: process.env.PATH,
    PORT: String(port),
    ROOT_API_KEY: options.rootKey,
    RUNTIME_WORKER_DIRS: paths.apps,
    TMPDIR: dir,
  };
  if (process.env.EDGER_DENO_BIN) env.EDGER_DENO_BIN = process.env.EDGER_DENO_BIN;
  if (options.rootPassword !== undefined) {
    const file = join(paths.state, "root-password");
    await writeFile(file, options.rootPassword, { mode: 0o600 });
    env.EDGER_ROOT_PASSWORD_FILE = file;
  }

  const log = await open(options.logFile, "w");
  const child = spawn(binary, [], { cwd: paths.state, env, stdio: ["ignore", log.fd, log.fd] });
  let spawnError: Error | undefined;
  child.once("error", (error) => {
    spawnError = error;
  });
  await log.close();
  // The runner can end before `stop`, for example on Ctrl-C.
  const onRunnerExit = () => child.kill("SIGTERM");
  process.once("exit", onRunnerExit);

  let stopping: Promise<void> | undefined;
  const stop = () => {
    stopping ??= (async () => {
      const problems: string[] = [];
      if (child.pid !== undefined) {
        const children = descendants(child.pid);
        if (!hasExited(child)) child.kill("SIGTERM");
        if (!(await waitUntil(() => hasExited(child), STOP_LIMIT_MS))) {
          problems.push(`it was still running ${STOP_LIMIT_MS} ms after SIGTERM`);
          child.kill("SIGKILL");
          await waitUntil(() => hasExited(child), 5_000);
        }
        if (!(await waitUntil(() => !children.some(isAlive), 2_000))) {
          const left = children.filter(isAlive);
          for (const { pid } of left) process.kill(pid, "SIGKILL");
          problems.push(`it left ${left.length} child process(es) running`);
        }
      }
      process.off("exit", onRunnerExit);
      await rm(dir, { force: true, recursive: true });
      if (problems.length > 0) throw new Error(`EdgeR did not stop cleanly: ${problems.join("; ")}`);
    })();
    return stopping;
  };

  const url = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + READY_LIMIT_MS;
  while (true) {
    const ready = await fetch(`${url}/ready`).then(
      (response) => response.ok,
      () => false,
    );
    if (ready && !hasExited(child)) break;
    if (spawnError || hasExited(child) || Date.now() > deadline) {
      const reason = spawnError
        ? spawnError.message
        : hasExited(child)
          ? `it exited with ${child.exitCode ?? child.signalCode}`
          : `/ready did not answer in ${READY_LIMIT_MS} ms`;
      await stop().catch(() => undefined);
      throw new Error(`EdgeR did not start: ${reason}. Log: ${options.logFile}`);
    }
    await delay(50);
  }
  return { dir, pid: child.pid!, stop, url };
}
