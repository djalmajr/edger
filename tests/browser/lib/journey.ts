import { mkdir } from "node:fs/promises";
import { join, resolve } from "node:path";

import { test as base } from "@e2e-dev/web";

import { type Edger, startEdger } from "./edger.ts";
import { newSecret } from "./secrets.ts";

export type Answer = { body: any; status: number };

type Call = { body?: unknown; key?: string; method?: string; zip?: Buffer };

/** The EdgeR of one test, with calls that do not go through the browser. */
export type Runtime = Edger & {
  readonly rootKey: string;
  /** Password of the console user `root`. */
  readonly rootPassword: string;
  /** Calls an app or the Admin API. `body` is the parsed JSON, or the text. */
  call(path: string, options?: Call): Promise<Answer>;
};

function withCalls(edger: Edger, rootKey: string, rootPassword: string): Runtime {
  return {
    ...edger,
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
 * The `test` of one journey. Each test that names `edger` gets its own EdgeR
 * with empty state, so the tests run in any order. The log goes to
 * `.logs/<journey>.log`.
 */
export function journey(id: string) {
  return base.extend<{ edger: Runtime }>({
    edger: async ({}, use) => {
      await mkdir(LOGS, { recursive: true });
      const rootKey = newSecret();
      const rootPassword = newSecret();
      const edger = await startEdger({ logFile: join(LOGS, `${id}.log`), rootKey, rootPassword });
      try {
        await use(withCalls(edger, rootKey, rootPassword));
      } finally {
        await edger.stop();
      }
    },
  });
}
