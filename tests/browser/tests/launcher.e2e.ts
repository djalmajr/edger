import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { expect, test } from "e2e";

import { install } from "../lib/apps.ts";
import { type EdgerOptions, startEdger } from "../lib/edger.ts";
import { journey } from "../lib/journey.ts";
import { descendants, isAlive } from "../lib/processes.ts";
import { newSecret } from "../lib/secrets.ts";

const startError = (options: EdgerOptions) =>
  startEdger(options).then(
    () => "started",
    (error: Error) => error.message,
  );

const launched = journey("launcher");

test.describe("launcher", () => {
  launched("launcher: stopping EdgeR ends its app processes and removes its directory", async ({ edger }) => {
    await install(edger, "launched", "1.0.0");
    expect(await edger.call("/launched")).toEqual({ body: { app: "launched", version: "1.0.0" }, status: 200 });
    const children = descendants(edger.pid);
    expect(children.length).toBeGreaterThan(0);
    expect(children.every(isAlive)).toBe(true);
    expect(existsSync(edger.dir)).toBe(true);

    await edger.stop();

    expect(children.filter(isAlive)).toEqual([]);
    expect(existsSync(`/proc/${edger.pid}`)).toBe(false);
    expect(existsSync(edger.dir)).toBe(false);
    expect(await fetch(`${edger.url}/ready`).catch(() => "refused")).toBe("refused");
  });

  test("launcher: a process that EdgeR leaves behind is an error, and it is ended", async () => {
    const work = await mkdtemp(join(tmpdir(), "edger-browser-fake-"));
    try {
      // Answers /ready like EdgeR and, on SIGTERM, exits without ending its child.
      const binary = join(work, "edger");
      await writeFile(
        binary,
        [
          "#!/usr/bin/env node",
          'require("node:child_process").spawn("sleep", ["120"], { detached: true, stdio: "ignore" });',
          'require("node:http").createServer((_, response) => response.end()).listen(process.env.PORT, "127.0.0.1");',
          'process.on("SIGTERM", () => process.exit(0));',
        ].join("\n"),
        { mode: 0o755 },
      );
      const fake = await startEdger({ binary, logFile: join(work, "edger.log"), rootKey: newSecret() });
      const children = descendants(fake.pid);
      expect(children.filter(isAlive)).toHaveLength(1);

      const message = await fake.stop().then(
        () => "stopped",
        (error: Error) => error.message,
      );

      expect(message).toContain("it left 1 child process(es) running");
      await expect.poll(() => children.some(isAlive)).toBe(false);
      expect(existsSync(fake.dir)).toBe(false);
    } finally {
      await rm(work, { force: true, recursive: true });
    }
  });

  test("launcher: a missing binary or console build names the command that makes it", async () => {
    const empty = await mkdtemp(join(tmpdir(), "edger-browser-empty-"));
    try {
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
    } finally {
      await rm(empty, { force: true, recursive: true });
    }
  });
});
