import type { Browser } from "@e2e-dev/web";
import { expect, type TestFixtures } from "e2e";

import type { Runtime } from "./journey.ts";

type App = TestFixtures["app"];
type Screen = TestFixtures["screen"];

const WEBIDE_PATH = "/webide/";

/** The project that the Static SPA template creates first. */
export const PROJECT = "static-spa-app";

/** What the tests read of a project saved in the browser. */
type SavedProject = {
  deployments: { at: string; previewUrl?: string; status: string }[];
  files: Record<string, string>;
};

export async function openWebIde(app: App, screen: Screen, edger: Runtime): Promise<void> {
  await app.open(edger.url + WEBIDE_PATH);
  await screen.getByRole("heading", "Build at the edge").waitFor();
}

/** Creates the first project from a template of the first tab. The dashboard must be open. */
export async function createProject(screen: Screen, template = "Static SPA"): Promise<void> {
  await screen.getByRole("button", /^New project/).tap();
  await screen.getByRole("dialog", "Create a new project").getByRole("button", new RegExp(`^${template}`)).tap();
  await editor(screen, "index.html").waitFor();
}

export function editor(screen: Screen, path: string) {
  return screen.getByRole("textbox", `${path} editor`);
}

/** Opens a file of the project. An open file also has a tab, which comes after the Explorer in the page. */
export async function openFile(screen: Screen, path: string): Promise<void> {
  await screen.getByRole("button", { name: path, exact: true }).first().tap();
  await editor(screen, path).waitFor();
}

/** The only project saved in the browser. The WebIDE must have opened its database before. */
export async function savedProject(browser: Browser): Promise<SavedProject> {
  const projects: SavedProject[] = JSON.parse(
    await browser.evaluate(
      () =>
        new Promise<string>((done, fail) => {
          const opening = indexedDB.open("edger-webide");
          opening.onerror = () => fail(opening.error);
          opening.onsuccess = () => {
            const reading = opening.result.transaction("projects").objectStore("projects").getAll();
            reading.onerror = () => fail(reading.error);
            reading.onsuccess = () => {
              opening.result.close();
              done(JSON.stringify(reading.result));
            };
          };
        }),
    ),
  );
  expect(projects).toHaveLength(1);
  return projects[0]!;
}

/** Replaces the text of a file and waits for the autosave: first the screen, then what the browser keeps. */
export async function edit(browser: Browser, screen: Screen, path: string, text: string): Promise<void> {
  await openFile(screen, path);
  await editor(screen, path).fill(text);
  await expect(screen.getByText("Draft saved locally")).toBeVisible();
  await expect.poll(async () => (await savedProject(browser)).files[path]).toBe(text);
}

export function manifest(version: string, { entrypoint = "index.html", extra = "" } = {}): string {
  return `name: ${PROJECT}\nversion: "${version}"\nentrypoint: ${entrypoint}\n${extra}`;
}

/**
 * A page that shows its version, answers to a tap, and says if it finds a key
 * of the tests in what it can read: its address, its storage, or the windows
 * around it. It can also open itself or the WebIDE in another window.
 */
export function page(version: string): string {
  return `<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>EdgeR app</title></head>
  <body>
    <h1>Page ${version}</h1>
    <button onclick="this.textContent = 'Tapped'">Tap me</button>
    <button onclick="window.open(location.href)">Open this page</button>
    <button onclick="openWebIde()">Open the WebIDE</button>
    <button onclick="leave()">Leave</button>
    <p id="reach">Key: unknown</p>
    <p id="storage">Storage: unknown</p>
    <p id="window">Window: unknown</p>
    <p id="top">Top: unknown</p>
    <script>
      const show = (id, text) => { document.getElementById(id).textContent = text; };
      const attempt = (read) => { try { return read(); } catch { return []; } };
      const hasKey = (reads) => reads.flatMap(attempt).some((text) => String(text).includes("e2eA1-"));
      const readsOf = (find) => [
        () => [find().location.href, find().name],
        () => [find().document.cookie],
        () => Object.values(find().localStorage),
        () => Object.values(find().sessionStorage),
      ];
      const around = [() => window, () => parent, () => top, () => opener].flatMap(readsOf);
      show("reach", hasKey([() => [document.referrer], ...around]) ? "Key: in reach" : "Key: out of reach");

      const stores = [() => localStorage, () => sessionStorage, () => { document.cookie = "a=1"; return document.cookie; }];
      const usable = stores.filter((use) => { try { use(); return true; } catch { return false; } });
      show("storage", "Storage: " + usable.length + " of " + stores.length);

      async function openWebIde() {
        const other = window.open("/webide/");
        if (!other) return show("window", "Window: not opened");
        let found = false;
        for (let turn = 0; turn < 20 && !found; turn += 1) {
          await new Promise((done) => setTimeout(done, 100));
          found = hasKey(readsOf(() => other));
        }
        other.close();
        show("window", found ? "Window: key in reach" : "Window: key out of reach");
      }

      function leave() {
        try { top.location.href = "/cpanel/"; show("top", "Top: moved"); } catch { show("top", "Top: stays"); }
      }
    </script>
  </body>
</html>
`;
}

export const PREVIEW = 'iframe[title="Deployed project preview"]';

export function preview(browser: Browser) {
  return browser.frameLocator(PREVIEW);
}

/** The iframe points at exactly this version, and what it shows is the answer of this version. */
export async function expectPreview(browser: Browser, version: string, origin = ""): Promise<void> {
  await expect(browser.locator(PREVIEW)).toHaveAttribute(
    "src",
    `${origin}/${PROJECT}@${version}`,
  );
  await expect(preview(browser).getByRole("heading", `Page ${version}`)).toBeVisible();
}

/** Taps the button of the page in the Preview, which then keeps its new text until the page loads again. */
export async function tapInPreview(browser: Browser): Promise<void> {
  await preview(browser).getByRole("button", "Tap me").tap();
  await expect(preview(browser).getByRole("button", "Tapped")).toBeVisible();
}

/** The deploy button of the header. The empty state of the Preview has another one, later in the page. */
export function deployButton(screen: Screen) {
  return screen.getByRole("button", "Deploy project").first();
}

/** Validates the project and waits for the success, in the header or in Logs. */
export async function validate(screen: Screen): Promise<void> {
  await screen.getByRole("button", "Validate project").tap();
  await expect(screen.getByText(/validation passed/i).first()).toBeVisible();
}

/** Opens one of the panels at the bottom. The button also shows a count. */
export async function openPanel(screen: Screen, name: "deployments" | "logs"): Promise<void> {
  await screen.getByRole("button", new RegExp(`^${name}`, "i")).tap();
}

/** The versions of the project that EdgeR has, from the Admin API. */
export async function installedVersions(edger: Runtime): Promise<string[]> {
  const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
  return body.workers
    .filter((worker: { name: string }) => worker.name === PROJECT)
    .map((worker: { version: string }) => worker.version)
    .sort();
}

/** The version answers over HTTP with its own page. */
export async function expectAnswer(edger: Runtime, version: string): Promise<void> {
  const { body, status } = await edger.call(`/${PROJECT}@${version}/`);
  expect(status).toBe(200);
  expect(body).toContain(`<h1>Page ${version}</h1>`);
}
