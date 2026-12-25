import type { Browser } from "@e2e-dev/web";
import { expect } from "e2e";

import { CONSOLE_PATH } from "../lib/console.ts";
import { journey, type Runtime } from "../lib/journey.ts";
import { zip } from "../lib/zip.ts";

const test = journey("service-worker-scope");
const APP = "worker-app";

// The app answers its script at every path to a browser that asks for one, and
// the script asks for the widest scope. The worker answers `<app>/probe`.
const SCRIPT = `addEventListener("fetch", (event) => {
  const { pathname } = new URL(event.request.url);
  if (pathname.endsWith("/probe") || pathname === "${CONSOLE_PATH}") event.respondWith(new Response("from the worker"));
});`;
const SERVER = `export default (request) =>
  request.headers.has("service-worker")
    ? new Response(${JSON.stringify(SCRIPT)}, {
        headers: { "content-type": "text/javascript", "service-worker-allowed": "/" },
      })
    : new Response("<!doctype html><h1>App page</h1>", { headers: { "content-type": "text/html" } });`;

async function install(edger: Runtime): Promise<void> {
  const { body, status } = await edger.call("/api/admin/workers/install", {
    key: edger.rootKey,
    method: "POST",
    zip: zip({
      "index.ts": SERVER,
      "manifest.yaml": `name: ${APP}\nversion: "1.0.0"\nkind: fetch\nentrypoint: index.ts\n`,
    }),
  });
  expect(status, JSON.stringify(body)).toBe(201);
}

/** Registers a service worker from the open page: its scope once it is active, or the name of the error. */
function register(browser: Browser, script: string, scope: string): Promise<string> {
  return browser.evaluate(
    async ([script, scope]) => {
      try {
        const registration = await navigator.serviceWorker.register(script, { scope });
        const worker = registration.active ?? registration.waiting ?? registration.installing;
        while (worker !== null && worker.state !== "activated") {
          await new Promise((done) => worker.addEventListener("statechange", done, { once: true }));
        }
        return new URL(registration.scope).pathname;
      } catch (error) {
        return (error as Error).name;
      }
    },
    [script, scope] as const,
  );
}

test("service-worker-scope: an app registers a service worker only for its own path", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger);
  await app.open(`${edger.url}/${APP}/`);
  await expect(screen.getByRole("heading", "App page")).toBeVisible();

  await test.step("The header of the script does not widen the scope", async () => {
    expect(await register(browser, `/${APP}/sw.js`, "/")).toBe("SecurityError");
  });

  await test.step("A script beside the path of the app is not a service worker", async () => {
    for (const script of [`/${APP}`, `/${APP}@1.0.0`]) {
      expect.soft(await register(browser, script, "/"), script).toBe("TypeError");
    }
  });

  await test.step("The console is still the console", async () => {
    await app.open(edger.url + CONSOLE_PATH);
    await expect(screen.getByRole("button", "Sign in").first()).toBeVisible();
  });

  await test.step("In its own path the service worker works", async () => {
    await app.open(`${edger.url}/${APP}/`);
    expect(await register(browser, `/${APP}/sw.js`, `/${APP}/`)).toBe(`/${APP}/`);
    await browser.reload();
    const answer = await browser.evaluate(async (url) => (await fetch(url)).text(), `/${APP}/probe`);
    expect(answer).toBe("from the worker");
  });
});
