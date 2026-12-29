// Keeps the counters of a page that a test reloads, or sends to another address:
// browser-hook.mjs reads a page only when it closes, and what the document before
// counted would be lost. They are read right before the page leaves, and the next
// document starts from zero, so nothing counts twice. Load it after
// browser-hook.mjs, from the folder that has playwright-core.
import { renameSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";

/** Adds the counters of `more` to `all`; both have Istanbul's shape. */
export function addCounters(all, more) {
  const sum = (a, b) => (Array.isArray(a) ? a.map((count, i) => count + b[i]) : a + b);
  for (const [path, file] of Object.entries(more)) {
    const old = all[path];
    if (old === undefined) all[path] = file;
    else if (old.hash !== file.hash) throw new Error(`${path} has two builds in one process`);
    else for (const kind of ["s", "f", "b"]) for (const id of Object.keys(old[kind])) old[kind][id] = sum(old[kind][id], file[kind][id]);
  }
  return all;
}

const dir = process.env.COVERAGE_DIR;
const kept = {};

function keep(counters) {
  addCounters(kept, counters);
  const out = join(dir, `browser-reload-${process.pid}.json`);
  writeFileSync(`${out}.tmp`, JSON.stringify(kept));
  renameSync(`${out}.tmp`, out);
}

/** An app that a journey opens has no counters, and that is no loss: only the console is measured. */
function onlyTheConsole(page) {
  const collect = page.collectCoverage;
  page.collectCoverage = async () => (new URL(page.url()).pathname.startsWith("/cpanel") ? collect?.() : undefined);
}

function watch(page) {
  onlyTheConsole(page);
  for (const name of ["goto", "reload", "goBack", "goForward"]) {
    const leave = page[name].bind(page);
    page[name] = async (...args) => {
      const counters = await page.evaluate(() => globalThis.__coverage__ ?? null);
      if (counters !== null) keep(counters);
      return leave(...args);
    };
  }
}

if (dir) {
  const { chromium } = createRequire(resolve("package.json"))("playwright-core");
  const launch = chromium.launch.bind(chromium);
  chromium.launch = async (...args) => {
    const browser = await launch(...args);
    const newContext = browser.newContext.bind(browser);
    browser.newContext = async (...options) => {
      const context = await newContext(...options);
      context.on("page", watch);
      return context;
    };
    return browser;
  };
}
