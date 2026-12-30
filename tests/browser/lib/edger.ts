import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { mkdir, open, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

import { descendantsOf, end, identify, isAlive, type ProcessId, startedWith } from "./processes.ts";

const REPO = resolve(import.meta.dirname, "../../..");
const CORE_APPS = ["cpanel", "webide"];
/** What a measured EdgeR needs (tools/coverage). It never gives them to an app. */
const MEASUREMENT = ["LLVM_PROFILE_FILE", "COVERAGE_DIR"];
const READY_LIMIT_MS = 60_000;
// Above the 36 s that EdgeR itself takes at most to stop.
const STOP_LIMIT_MS = 40_000;

export type EdgerOptions = {
  /**
   * Host of its own for the apps, on the same port (`EDGER_APPS_URL`). The
   * browser takes every name below `localhost` to this machine.
   */
  appsHost?: string;
  /** Path of the `edger` binary. Default: `EDGER_BIN`, then `target/debug/edger`. */
  binary?: string;
  /** Directory of the core apps, each one with its `dist`. Default: `EDGER_CORE_DIR`, then `workers/core`. */
  coreDir?: string;
  /** Port of an EdgeR that stopped, to start another one at its address. Default: a free one. */
  port?: number;
  /** File that receives the output of the process. */
  logFile: string;
  rootKey: string;
  /** Password of the console user `root`; without it only the token form is on. */
  rootPassword?: string;
};

export type Edger = {
  /** Origin where the apps answer: `url`, or the one of `appsHost`. */
  readonly appsUrl: string;
  /** Directory that holds apps, overlays and state. `stop` removes it. */
  readonly dir: string;
  readonly pid: number;
  readonly url: string;
  /**
   * SIGTERM, wait for the exit, remove the directory. A process left behind is
   * ended and is an error; so is an EdgeR that ended before this call.
   */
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

/**
 * EdgeR and what it started: each of them gets the directory of the run as
 * TMPDIR, and that name is never used again.
 */
function processesOf(dir: string): ProcessId[] {
  return startedWith("TMPDIR", dir);
}

/** What is left to do when the runner ends without `stop`, for example on Ctrl-C: nothing here can wait for a promise. */
function discard(dir: string): void {
  const clock = new Int32Array(new SharedArrayBuffer(4));
  const deadline = Date.now() + 5_000;
  // Again until none is left: one of them can start another before it ends.
  for (let left = processesOf(dir); left.length > 0 && Date.now() < deadline; left = processesOf(dir)) {
    left.forEach(end);
    Atomics.wait(clock, 0, 0, 10);
  }
  rmSync(dir, { force: true, maxRetries: 3, recursive: true });
}

/** Starts the real binary on a free port of 127.0.0.1, with everything it writes in one temporary directory. */
export async function startEdger(options: EdgerOptions): Promise<Edger> {
  const binary = resolve(REPO, options.binary ?? process.env.EDGER_BIN ?? "target/debug/edger");
  const coreDir = resolve(REPO, options.coreDir ?? process.env.EDGER_CORE_DIR ?? "workers/core");
  requireBuild(binary, coreDir);

  // No `await` until the exit handler is on: an interruption finds the directory or finds nothing.
  const dir = mkdtempSync(join(tmpdir(), "edger-browser-"));
  const onRunnerExit = () => discard(dir);
  process.once("exit", onRunnerExit);

  let child: ChildProcess | undefined;
  let self: ProcessId | undefined;
  let ready = false;
  const shutDown = async (edger: ChildProcess): Promise<string[]> => {
    const problems: string[] = [];
    const running = self !== undefined && isAlive(self);
    const children = self === undefined ? [] : descendantsOf(self);
    if (running) edger.kill("SIGTERM");
    if (!(await waitUntil(() => hasExited(edger), STOP_LIMIT_MS))) {
      problems.push(`it was still running ${STOP_LIMIT_MS} ms after SIGTERM`);
      edger.kill("SIGKILL");
      await waitUntil(() => hasExited(edger), 5_000);
    }
    const how = edger.exitCode ?? edger.signalCode;
    if (ready && !running) problems.push(`it had ended by itself before, with ${how}`);
    // It can also end by itself right when SIGTERM is sent.
    else if (ready && problems.length === 0 && how !== 0 && how !== "SIGTERM") problems.push(`it ended with ${how}`);
    const left = () => {
      const found = [...children.filter(isAlive), ...processesOf(dir)];
      return [...new Map(found.map((process) => [process.pid, process])).values()];
    };
    if (!(await waitUntil(() => left().length === 0, 2_000))) {
      const ended = left();
      ended.forEach(end);
      await waitUntil(() => left().length === 0, 5_000);
      problems.push(`it left ${ended.length} child process(es) running`);
    }
    return problems;
  };
  let stopping: Promise<void> | undefined;
  const stop = () => {
    stopping ??= (async () => {
      const problems = child?.pid === undefined ? [] : await shutDown(child);
      await rm(dir, { force: true, recursive: true });
      process.off("exit", onRunnerExit);
      if (problems.length > 0) throw new Error(`EdgeR did not stop cleanly: ${problems.join("; ")}`);
    })();
    return stopping;
  };

  try {
    const paths = {
      apps: join(dir, "apps"),
      deno: join(dir, "deno"),
      overlays: join(dir, "overlays"),
      state: join(dir, "state"),
    };
    for (const path of Object.values(paths)) await mkdir(path);

    const port = options.port ?? (await freePort());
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
    const url = `http://127.0.0.1:${port}`;
    const appsUrl = options.appsHost === undefined ? url : `http://${options.appsHost}:${port}`;
    if (options.appsHost !== undefined) {
      env.EDGER_APPS_URL = appsUrl;
      env.EDGER_RESERVED_HOSTS = "127.0.0.1";
    }
    for (const name of MEASUREMENT) if (process.env[name]) env[name] = process.env[name];
    if (process.env.EDGER_DENO_BIN) env.EDGER_DENO_BIN = process.env.EDGER_DENO_BIN;
    // The vault of the app secrets, with a key of its own.
    env.EDGER_SECRETS_KEY_FILE = join(paths.state, "secrets-key");
    await writeFile(env.EDGER_SECRETS_KEY_FILE, randomBytes(32), { mode: 0o600 });
    if (options.rootPassword !== undefined) {
      const file = join(paths.state, "root-password");
      await writeFile(file, options.rootPassword, { mode: 0o600 });
      env.EDGER_ROOT_PASSWORD_FILE = file;
    }

    const log = await open(options.logFile, "w");
    let spawnError: Error | undefined;
    try {
      child = spawn(binary, [], { cwd: paths.state, env, stdio: ["ignore", log.fd, log.fd] });
      child.once("error", (error) => {
        spawnError = error;
      });
      if (child.pid !== undefined) self = identify(child.pid);
    } finally {
      await log.close();
    }

    const deadline = Date.now() + READY_LIMIT_MS;
    while (true) {
      const answered = await fetch(`${url}/ready`).then(
        (response) => response.ok,
        () => false,
      );
      if (answered && !hasExited(child)) break;
      if (spawnError || hasExited(child) || Date.now() > deadline) {
        const reason = spawnError
          ? spawnError.message
          : hasExited(child)
            ? `it exited with ${child.exitCode ?? child.signalCode}`
            : `/ready did not answer in ${READY_LIMIT_MS} ms`;
        throw new Error(`EdgeR did not start: ${reason}. Log: ${options.logFile}`);
      }
      await delay(50);
    }
    ready = true;
    return { appsUrl, dir, pid: child.pid!, stop, url };
  } catch (error) {
    // The first error is the one to read; what the stop found goes with it.
    await stop().catch((problem: Error) => {
      if (error instanceof Error) error.message += ` ${problem.message}`;
    });
    throw error;
  }
}
