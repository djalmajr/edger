import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { appendFile, mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { expect, test } from "e2e";

import { install } from "../lib/apps.ts";
import { type Edger, type EdgerOptions, startEdger } from "../lib/edger.ts";
import { journey, newLogFile } from "../lib/journey.ts";
import { descendants, descendantsOf, end, identify, isAlive, type ProcessId, startedWith } from "../lib/processes.ts";
import { newSecret } from "../lib/secrets.ts";

const startError = (options: EdgerOptions) =>
  startEdger(options).then(
    () => "started",
    (error: Error) => error.message,
  );

const stopError = (edger: Edger) =>
  edger.stop().then(
    () => "stopped",
    (error: Error) => error.message,
  );

const launched = journey("launcher");

/** A directory of the test. At the end it is removed, and every process in `started` is ended. */
async function withWork(body: (work: string, started: ProcessId[]) => Promise<void>): Promise<void> {
  const work = await mkdtemp(join(tmpdir(), "edger-launcher-"));
  const started: ProcessId[] = [];
  try {
    await body(work, started);
  } finally {
    started.forEach(end);
    await rm(work, { force: true, recursive: true });
  }
}

/**
 * A stand-in for the binary. It starts a child of its own, writes both PIDs to
 * `<work>/pids` and then runs `body`, where `server` is not listening yet.
 */
async function fakeEdger(work: string, body: string): Promise<string> {
  const binary = join(work, "edger");
  await writeFile(
    binary,
    [
      "#!/usr/bin/env node",
      'const child = require("node:child_process").spawn("sleep", ["120"], { detached: true, stdio: "ignore" });',
      `require("node:fs").writeFileSync(${JSON.stringify(join(work, "pids"))}, process.pid + " " + child.pid);`,
      'const server = require("node:http").createServer((request, response) => {',
      '  response.end(() => request.url === "/crash" && process.exit(9));',
      "});",
      body,
    ].join("\n"),
    { mode: 0o755 },
  );
  return binary;
}

const LISTEN = 'server.listen(process.env.PORT, "127.0.0.1");';

/** The stand-in and its child, once it wrote their PIDs. */
async function fakeProcesses(work: string): Promise<ProcessId[]> {
  const pids = async () => (await readFile(join(work, "pids"), "utf8").catch(() => "")).split(" ").filter(Boolean);
  await expect.poll(async () => (await pids()).length).toBe(2);
  return (await pids()).map((pid) => identify(Number(pid))!);
}

/**
 * Runs `startEdger` in another process, the way the test runner holds it:
 * SIGTERM ends that process at once, without `stop`. `after` runs right after
 * the call, before any wait. Its directory of EdgeR is made in `<work>/tmp`.
 */
async function otherRunner(work: string, binary: string, after = "") {
  const tmp = join(work, "tmp");
  await mkdir(tmp);
  const options = { binary, logFile: join(work, "edger.log"), rootKey: "k", rootPassword: "p" };
  const runner = spawn(
    process.execPath,
    [
      "--input-type=module",
      "-e",
      [
        'import { readdirSync } from "node:fs";',
        `import { startEdger } from ${JSON.stringify(resolve(import.meta.dirname, "../lib/edger.ts"))};`,
        'process.on("SIGTERM", () => process.exit(130));',
        `startEdger(${JSON.stringify(options)}).then(() => console.log("ready"));`,
        `console.log("directories: " + readdirSync(${JSON.stringify(tmp)}).length);`,
        after,
      ].join("\n"),
    ],
    { env: { ...process.env, TMPDIR: tmp }, stdio: ["ignore", "pipe", "inherit"] },
  );
  let output = "";
  runner.stdout.on("data", (chunk) => {
    output += String(chunk);
  });
  const ended = new Promise<number | null>((done) => runner.once("close", done));
  return { directories: () => readdir(tmp), ended, output: () => output, runner };
}

/**
 * Runs explore/run.ts with a model that never answers. `during` runs once the
 * model was asked, with the directory of its EdgeR, and ends the exploration, which exits with `code`.
 */
async function exploration(code: number, during: (explorer: ProcessId, dir: string) => void): Promise<void> {
  await withWork(async (work, started) => {
    const tmp = join(work, "tmp");
    await mkdir(tmp);
    // The runner writes a report only inside its project.
    const results = resolve(import.meta.dirname, "../.e2e");
    await mkdir(results, { recursive: true });
    const output = await mkdtemp(join(results, "launcher-"));
    let asked = 0;
    const model = createServer(() => (asked += 1));
    await new Promise<void>((done) => model.listen(0, "127.0.0.1", done));
    const logs = resolve(import.meta.dirname, "../.logs");
    const logsOf = async () => (await readdir(logs)).filter((name) => name.startsWith("sign-in-and-out-"));
    const before = await logsOf();
    const explorer = spawn(process.execPath, [resolve(import.meta.dirname, "../explore/run.ts"), "sign-in-and-out"], {
      env: {
        ...process.env,
        E2E_MODEL_API_KEY: "k",
        E2E_MODEL_BASE_URL: `http://127.0.0.1:${(model.address() as AddressInfo).port}/v1`,
        E2E_MODEL_ID: "silent",
        EXPLORE_OUTPUT: output,
        TMPDIR: tmp,
      },
      stdio: "ignore",
    });
    started.push(identify(explorer.pid!)!);
    const ended = new Promise<number | null>((done) => explorer.once("close", done));
    let log: string | undefined;
    try {
      await expect.poll(() => asked, { timeout: 60_000 }).toBeGreaterThan(0);
      const [name] = (await readdir(tmp)).filter((entry) => entry.startsWith("edger-browser-"));
      const dir = join(tmp, name!);
      started.push(...descendants(explorer.pid!));
      const [added] = (await logsOf()).filter((entry) => !before.includes(entry));
      log = join(logs, added!);
      // What a report and a log can have: they are read by people.
      const secret = newSecret();
      await writeFile(join(output, "page.txt"), secret);
      await appendFile(log, `${secret}\n`);

      during(started[0]!, dir);

      expect(await ended).toBe(code);
      expect(existsSync(dir)).toBe(false);
      expect(started.filter(isAlive)).toEqual([]);
      expect(await readFile(join(output, "page.txt"), "utf8")).toBe("[secret]");
      expect(await readFile(log, "utf8")).not.toContain(secret);
    } finally {
      model.closeAllConnections();
      model.close();
      if (log) await rm(log, { force: true });
      await rm(output, { force: true, recursive: true });
    }
  });
}

test.describe("launcher", () => {
  launched("launcher: stopping EdgeR ends its app processes and removes its directory", async ({ edger }) => {
    await install(edger, "launched", "1.0.0");
    expect(await edger.call("/launched")).toEqual({ body: { app: "launched", version: "1.0.0" }, status: 200 });
    const children = descendants(edger.pid);
    expect(children.length).toBeGreaterThan(0);
    expect(children.every(isAlive)).toBe(true);
    expect(existsSync(edger.dir)).toBe(true);
    // How a process is found after its parent ended.
    const marked = startedWith("TMPDIR", edger.dir).map(({ pid }) => pid);
    expect(marked.sort()).toEqual([edger.pid, ...children.map(({ pid }) => pid)].sort());

    await edger.stop();

    expect(children.filter(isAlive)).toEqual([]);
    expect(existsSync(`/proc/${edger.pid}`)).toBe(false);
    expect(existsSync(edger.dir)).toBe(false);
    expect(await fetch(`${edger.url}/ready`).catch(() => "refused")).toBe("refused");
  });

  launched("launcher: each test has its own log", async ({ edger }) => {
    const other = newLogFile("launcher");
    try {
      expect(edger.logFile).toMatch(/\/\.logs\/launcher-\d+\.log$/);
      expect(other).toMatch(/\/\.logs\/launcher-\d+\.log$/);
      expect(other).not.toBe(edger.logFile);
      expect(await readFile(edger.logFile, "utf8")).not.toBe("");
    } finally {
      await rm(other, { force: true });
    }
  });

  test("launcher: a process that EdgeR leaves behind is an error, and it is ended", async () => {
    await withWork(async (work, started) => {
      // On SIGTERM it exits without ending its child.
      const binary = await fakeEdger(work, `${LISTEN} process.on("SIGTERM", () => process.exit(0));`);
      const fake = await startEdger({ binary, logFile: join(work, "edger.log"), rootKey: newSecret() });
      const children = descendants(fake.pid);
      started.push(...children);
      expect(children.filter(isAlive)).toHaveLength(1);

      const message = await stopError(fake);

      expect(message).toBe("EdgeR did not stop cleanly: it left 1 child process(es) running");
      expect(children.some(isAlive)).toBe(false);
      expect(existsSync(fake.dir)).toBe(false);
    });
  });

  test("launcher: an EdgeR that ended by itself is an error, and what it left is ended", async () => {
    await withWork(async (work, started) => {
      const binary = await fakeEdger(work, LISTEN);
      const fake = await startEdger({ binary, logFile: join(work, "edger.log"), rootKey: newSecret() });
      started.push(...(await fakeProcesses(work)));
      const [self, child] = started;
      await fetch(`${fake.url}/crash`).catch(() => undefined);
      await expect.poll(() => existsSync(`/proc/${fake.pid}`)).toBe(false);
      expect(isAlive(self!)).toBe(false);
      expect(isAlive(child!)).toBe(true);

      const message = await stopError(fake);

      expect(message).toContain("it had ended by itself before, with 9");
      expect(message).toContain("it left 1 child process(es) running");
      expect(isAlive(child!)).toBe(false);
      expect(existsSync(fake.dir)).toBe(false);
    });
  });

  test("launcher: an EdgeR that fails while it stops is an error", async () => {
    await withWork(async (work) => {
      const binary = await fakeEdger(work, `${LISTEN} process.on("SIGTERM", () => (child.kill(), process.exit(7)));`);
      const fake = await startEdger({ binary, logFile: join(work, "edger.log"), rootKey: newSecret() });
      expect(await stopError(fake)).toBe("EdgeR did not stop cleanly: it ended with 7");
      expect(existsSync(fake.dir)).toBe(false);
    });
  });

  for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143]] as const) {
    test(`launcher: an exploration that ${signal} ends leaves no EdgeR and no key`, { timeout: 120_000 }, async () => {
      await exploration(code, (explorer) => process.kill(explorer.pid, signal));
    });
  }

  test("launcher: an exploration whose EdgeR died leaves no key", { timeout: 120_000 }, async () => {
    await exploration(1, (explorer, dir) => {
      startedWith("TMPDIR", dir).forEach(end);
      process.kill(explorer.pid, "SIGTERM");
    });
  });

  test("launcher: a process that ended is never taken for another one with its PID", async () => {
    const other = spawn("sh", ["-c", "sleep 120 & wait"], { stdio: "ignore" });
    const now = identify(other.pid!)!;
    let children: ProcessId[] = [];
    try {
      await expect.poll(() => (children = descendantsOf(now)).length).toBe(1);
      const before = { pid: now.pid, startTime: "0" };

      expect(descendantsOf(before)).toEqual([]);
      end(before);
      end({ pid: children[0]!.pid, startTime: "0" });
      // A signal is delivered before `kill` returns; the state changes right after.
      await new Promise((done) => setTimeout(done, 100));
      expect([now, ...children].every(isAlive)).toBe(true);

      end(children[0]!);
      await expect.poll(() => isAlive(children[0]!)).toBe(false);
    } finally {
      [now, ...children].forEach(end);
    }
  });

  test("launcher: an interrupted run leaves no process and no directory, at any point of the start", async () => {
    await withWork(async (work) => {
      // Before the first wait of the start: the directory exists and nothing else does.
      const { directories, ended, output } = await otherRunner(work, await fakeEdger(work, ""), "process.exit(130);");
      expect(await ended).toBe(130);
      expect(output()).toBe("directories: 1\n");
      expect(await directories()).toEqual([]);
    });
    for (const ready of [false, true]) {
      await withWork(async (work, started) => {
        // It ignores SIGTERM, so only SIGKILL ends it.
        const binary = await fakeEdger(work, `process.on("SIGTERM", () => {}); setInterval(() => {}, 1000); ${ready ? LISTEN : ""}`);
        const { directories, ended, output, runner } = await otherRunner(work, binary);
        try {
          started.push(...(await fakeProcesses(work)));
          if (ready) await expect.poll(output).toContain("ready");
          expect(started.every(isAlive)).toBe(true);
          expect(await directories()).toHaveLength(1);

          runner.kill("SIGTERM");

          expect(await ended).toBe(130);
          expect(output().includes("ready")).toBe(ready);
          expect(started.filter(isAlive)).toEqual([]);
          expect(await directories()).toEqual([]);
        } finally {
          runner.kill("SIGKILL");
        }
      });
    }
  });

  test("launcher: a start that fails leaves no process and no directory", async () => {
    await withWork(async (work, started) => {
      const binary = await fakeEdger(work, "setTimeout(() => process.exit(3), 1000);");
      const tmp = join(work, "tmp");
      await mkdir(tmp);
      const before = process.env.TMPDIR;
      process.env.TMPDIR = tmp;
      try {
        const rootKey = newSecret();
        const noLog = join(work, "missing", "edger.log");
        expect(await startError({ binary, logFile: noLog, rootKey })).toContain("ENOENT");
        expect(await readdir(tmp)).toEqual([]);
        expect(existsSync(join(work, "pids"))).toBe(false);

        const starting = startError({ binary, logFile: join(work, "edger.log"), rootKey });
        started.push(...(await fakeProcesses(work)));
        const message = await starting;
        expect(message).toContain("EdgeR did not start: it exited with 3");
        expect(message).toContain("it left 1 child process(es) running");
        expect(started.filter(isAlive)).toEqual([]);
        expect(await readdir(tmp)).toEqual([]);
      } finally {
        if (before === undefined) delete process.env.TMPDIR;
        else process.env.TMPDIR = before;
      }
    });
  });

  test("launcher: a missing binary or console build names the command that makes it", async () => {
    await withWork(async (empty) => {
      const options = { logFile: join(empty, "edger.log"), rootKey: newSecret() };
      expect(await startError({ ...options, binary: join(empty, "edger") })).toContain(
        "cargo build -p edger-orchestrator --bin edger",
      );

      const binary = join(empty, "edger");
      await writeFile(binary, "");
      await mkdir(join(empty, "core"));
      expect(await startError({ ...options, binary, coreDir: join(empty, "core") })).toContain(
        "cd workers && bun install --frozen-lockfile && bun run build",
      );
    });
  });
});
