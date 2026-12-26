import type { Browser } from "@e2e-dev/web";
import { expect } from "e2e";

import { signIn } from "../lib/console.ts";
import { journey, replaceEdger, type Runtime } from "../lib/journey.ts";
import {
  createProject,
  deployButton,
  edit,
  expectPreview,
  openWebIde,
  page,
  PREVIEW,
  PROJECT,
} from "../lib/webide.ts";
import { zip } from "../lib/zip.ts";

// EdgeR starts again at the same address, now with one apart for the apps
// (EDGER_APPS_URL). The browser still has what it kept from before.
const ID = "apps-address-switch";
const test = journey(ID);
const APPS_HOST = "apps.localhost";
const GONE = /worker not found: pwa/;

/** Answers for the pages of the app, as an app that works offline does. */
const OFFLINE = `
addEventListener("install", () => skipWaiting());
addEventListener("activate", (event) => event.waitUntil(clients.claim()));
addEventListener("fetch", (event) => {
  if (event.request.mode === "navigate")
    event.respondWith(new Response("<!doctype html><h1>Kept page</h1>", { headers: { "content-type": "text/html" } }));
});`;

async function installPwa(edger: Runtime): Promise<void> {
  const { body, status } = await edger.call("/api/admin/workers/install", {
    key: edger.rootKey,
    method: "POST",
    zip: zip({
      "index.html": "<!doctype html><h1>App page</h1>",
      "manifest.yaml": 'name: pwa\nversion: "1.0.0"\nkind: static-spa\nentrypoint: index.html\n',
      "sw.js": OFFLINE,
    }),
  });
  expect(status, JSON.stringify(body)).toBe(201);
}

/** Registers the service worker of the app from the open page, which it then controls. */
async function register(browser: Browser): Promise<void> {
  await browser.evaluate(async () => {
    const controlled = new Promise((done) =>
      navigator.serviceWorker.addEventListener("controllerchange", done, { once: true }),
    );
    await navigator.serviceWorker.register("/pwa/sw.js", { scope: "/pwa/" });
    await controlled;
    return true;
  });
}

const registrations = (browser: Browser) =>
  browser.evaluate(async () => (await navigator.serviceWorker.getRegistrations()).length);

/** Text of the page, or empty while it is changing. */
const text = (browser: Browser) => browser.evaluate(() => document.body?.innerText ?? "").catch(() => "");

for (const visited of ["the console", "the WebIDE"] as const) {
  test(`apps-address-switch: a visit to ${visited} ends the service worker of an app and keeps the projects`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    await installPwa(edger);
    await signIn(app, screen, edger, edger.rootKey);
    await openWebIde(app, screen, edger);
    await createProject(screen);
    await edit(browser, screen, "index.html", page("1.0.0"));
    await app.open(`${edger.url}/pwa/`);
    // Not opened again: that would plan an update of the script, which could then
    // remove it before the visit does.
    await register(browser);

    const next = await replaceEdger(edger, ID, { appsHost: APPS_HOST });
    try {
      // The tab still has the key of the console.
      if (visited === "the console") await app.open(`${next.url}/cpanel/`);
      else await openWebIde(app, screen, next);
      await expect.poll(() => registrations(browser)).toBe(0);
      await app.open(`${next.url}/pwa/`);
      await expect(screen.getByText(GONE)).toBeVisible();

      await openWebIde(app, screen, next);
      await expect(screen.getByText(PROJECT, { exact: true })).toBeVisible();
    } finally {
      await next.stop();
    }
  });
}

test("apps-address-switch: without a visit to the console, the first one to the app ends its service worker", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await installPwa(edger);
  await app.open(`${edger.url}/pwa/`);
  await register(browser);
  await app.open(`${edger.url}/pwa/`);
  await expect(screen.getByRole("heading", "Kept page")).toBeVisible();

  const next = await replaceEdger(edger, ID, { appsHost: APPS_HOST });
  try {
    // One navigation: the browser shows the kept page, looks for a new script,
    // and the script loads the page again.
    await app.open(`${next.url}/pwa/`);
    await expect.poll(() => text(browser), { timeout: 30_000 }).toMatch(GONE);
    expect(await registrations(browser)).toBe(0);
  } finally {
    await next.stop();
  }
});

/** A page for the HTTP cache that registers its service worker and counts itself at each load. */
const CACHED = `<!doctype html><h1>Cached page</h1><script>
  localStorage.setItem("loads", Number(localStorage.getItem("loads")) + 1);
  navigator.serviceWorker.register("/pwa/sw.js");
</script>`;
const CACHED_APP = `export default (request) => new URL(request.url).pathname.endsWith("/sw.js")
  ? new Response("addEventListener('install', () => skipWaiting()); addEventListener('activate', (event) => event.waitUntil(clients.claim()));", { headers: { "content-type": "text/javascript" } })
  : new Response(${JSON.stringify(CACHED)}, { headers: { "cache-control": "max-age=31536000", "content-type": "text/html" } });`;

for (const visited of [true, false]) {
  const when = visited ? "opened after a visit to the console" : "still with its service worker";
  test(`apps-address-switch: a page in the HTTP cache ${when} does not load for ever`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    const { status } = await edger.call("/api/admin/workers/install", {
      key: edger.rootKey,
      method: "POST",
      zip: zip({
        "index.ts": CACHED_APP,
        "manifest.yaml": 'name: pwa\nversion: "1.0.0"\nkind: fetch\nentrypoint: index.ts\n',
      }),
    });
    expect(status).toBe(201);
    await signIn(app, screen, edger, edger.rootKey);
    await app.open(`${edger.url}/pwa/`);
    await expect.poll(() => browser.evaluate(() => navigator.serviceWorker.controller !== null)).toBe(true);

    const next = await replaceEdger(edger, ID, { appsHost: APPS_HOST });
    try {
      if (visited) {
        await app.open(`${next.url}/cpanel/`);
        await expect.poll(() => registrations(browser)).toBe(0);
      }
      await browser.evaluate(() => {
        localStorage.setItem("loads", "0");
        return true;
      });
      await app.open(`${next.url}/pwa/`);
      // The page registers the script again; time for that to end, and for a loop to show.
      await browser.evaluate(() => new Promise<boolean>((done) => setTimeout(() => done(true), 4_000))).catch(() => {});
      await expect.poll(() => registrations(browser)).toBe(0);
      expect(await browser.evaluate(() => Number(localStorage.getItem("loads")))).toBe(1);
      if (visited) {
        // The limit that is left: the browser does not ask the server for it.
        await expect(screen.getByRole("heading", "Cached page")).toBeVisible();
        await browser.reload();
      }
      await expect(screen.getByText(GONE)).toBeVisible();
    } finally {
      await next.stop();
    }
  });
}

for (const [how, act] of [
  ["Refresh preview", "refresh"],
  ["a deploy", "deploy"],
] as const) {
  test(`apps-address-switch: a WebIDE that was open finds the address with ${how}`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    await signIn(app, screen, edger, edger.rootKey);
    await openWebIde(app, screen, edger);
    await createProject(screen);
    await edit(browser, screen, "index.html", page("1.0.0"));
    await deployButton(screen).tap();
    await expectPreview(browser, "1.0.0");

    const next = await replaceEdger(edger, ID, { appsHost: APPS_HOST });
    try {
      await expect(browser.locator(PREVIEW)).toHaveAttribute("src", `/${PROJECT}@1.0.0`);
      if (act === "refresh") {
        await screen.getByRole("button", "Refresh preview").tap();
        await expect(browser.locator(PREVIEW)).toHaveAttribute("src", `${next.appsUrl}/${PROJECT}@1.0.0`);
      } else {
        await deployButton(screen).tap();
        await expectPreview(browser, "1.0.0", next.appsUrl);
      }
    } finally {
      await next.stop();
    }
  });
}
