// Removes the generated keys, passwords and sessions from what a failed run
// leaves on disk, before CI uploads it. Any error ends with a non-zero exit,
// and then nothing is uploaded.
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";

import { redact } from "./secrets.ts";

// Screenshots: the browser engine masks the password fields, and no test shows
// a key anywhere else.
const IMAGES = new Set([".jpeg", ".jpg", ".png", ".webp"]);
const root = resolve(import.meta.dirname, "..");
let changed = 0;

for (const directory of [".e2e", ".logs"]) {
  for (const entry of readdirSync(join(root, directory), { recursive: true, withFileTypes: true })) {
    if (!entry.isFile() || IMAGES.has(extname(entry.name))) continue;
    const path = join(entry.parentPath, entry.name);
    const before = readFileSync(path, "latin1");
    const after = redact(before);
    if (after === before) continue;
    writeFileSync(path, after, "latin1");
    changed += 1;
  }
}
console.log(`redacted ${changed} file(s)`);
