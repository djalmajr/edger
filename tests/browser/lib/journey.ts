import { closeSync, mkdirSync, openSync } from "node:fs";
import { join, resolve } from "node:path";

import { test as base } from "@e2e-dev/web";

import { type Edger, type EdgerOptions, startEdger } from "./edger.ts";
import { newSecret } from "./secrets.ts";

export type Answer = { body: any; status: number };

type Call = { body?: unknown; key?: string; method?: string; zip?: Buffer };

/** The EdgeR of one test, with calls that do not go through the browser. */
export type Runtime = Edger & {
  /** File with the output of this EdgeR. */
  readonly logFile: string;
  readonly rootKey: string;
  /** Password of the console user `root`. */
  readonly rootPassword: string;
  /** Calls an app or the Admin API. `body` is the parsed JSON, or the text. */
  call(path: string, options?: Call): Promise<Answer>;
};

function withCalls(edger: Edger, logFile: string, rootKey: string, rootPassword: string): Runtime {
  return {
    ...edger,
    logFile,
    rootKey,
    rootPassword,
    async call(path, { body, key, method = "GET", zip } = {}) {
      // Node sends browser metadata headers, so a write needs the origin of the console.
      const headers = new Headers({ origin: edger.url });
      if (key !== undefined) headers.set("x-api-key", key);
      if (zip) headers.set("content-type", "application/zip");
      else if (body !== undefined) headers.set("content-type", "application/json");
      const response = await fetch(edger.url + path, {
        body: zip ? new Uint8Array(zip) : body === undefined ? undefined : JSON.stringify(body),
        headers,
        method,
      });
      const text = await response.text();
      try {
        return { body: JSON.parse(text), status: response.status };
      } catch {
        return { body: text, status: response.status };
      }
    },
  };
}

const LOGS = resolve(import.meta.dirname, "../.logs");

/**
 * Creates `.logs/<journey>-<n>.log`, with the first `n` that is free. The files
 * decide, not a counter: after a failed test the runner can go on in a new process.
 */
export function newLogFile(id: string): string {
  mkdirSync(LOGS, { recursive: true });
  for (let n = 1; ; n += 1) {
    const path = join(LOGS, `${id}-${n}.log`);
    try {
      closeSync(openSync(path, "wx"));
      return path;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
    }
  }
}

/**
 * Stops `edger` and starts another one at the same address, with empty state
 * and the same credentials. The caller stops it.
 */
export async function replaceEdger(
  edger: Runtime,
  id: string,
  options: Pick<EdgerOptions, "appsHost">,
): Promise<Runtime> {
  await edger.stop();
  const logFile = newLogFile(id);
  const { rootKey, rootPassword } = edger;
  const port = Number(new URL(edger.url).port);
  const next = await startEdger({ ...options, logFile, port, rootKey, rootPassword });
  return withCalls(next, logFile, rootKey, rootPassword);
}

/** Starts the EdgeR of one journey, with empty state and its own log file. The caller stops it. */
export async function startRuntime(id: string, options: Pick<EdgerOptions, "appsHost"> = {}): Promise<Runtime> {
  const logFile = newLogFile(id);
  const rootKey = newSecret();
  const rootPassword = newSecret();
  const edger = await startEdger({ ...options, logFile, rootKey, rootPassword });
  return withCalls(edger, logFile, rootKey, rootPassword);
}

/**
 * The `test` of one journey. Each test that names `edger` gets its own EdgeR
 * with empty state, so the tests run in any order, and its own log file.
 */
export function journey(id: string, options: Pick<EdgerOptions, "appsHost"> = {}) {
  return base.extend<{ edger: Runtime }>({
    edger: async ({}, use) => {
      const edger = await startRuntime(id, options);
      try {
        await use(edger);
      } finally {
        await edger.stop();
      }
    },
  });
}
