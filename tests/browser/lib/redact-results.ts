// Removes the generated keys, passwords and sessions from what a failed run
// leaves on disk, before CI uploads it. Any error ends with a non-zero exit,
// and then nothing is uploaded. Its arguments are the folders and files to look at.
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";

import { redact } from "./secrets.ts";

// Screenshots: the browser engine masks the password fields, and no test shows
// a key anywhere else.
const IMAGES = new Set([".jpeg", ".jpg", ".png", ".webp"]);
const root = resolve(import.meta.dirname, "..");
let changed = 0;

function filesOf(path: string): string[] {
  if (!statSync(path).isDirectory()) return [path];
  const entries = readdirSync(path, { recursive: true, withFileTypes: true });
  return entries.filter((entry) => entry.isFile()).map((entry) => join(entry.parentPath, entry.name));
}

const given = process.argv.slice(2);
for (const place of given.length > 0 ? given : [".e2e", ".logs"]) {
  for (const path of filesOf(resolve(root, place))) {
    if (IMAGES.has(extname(path))) continue;
    const before = readFileSync(path, "latin1");
    const after = redact(before);
    if (after === before) continue;
    writeFileSync(path, after, "latin1");
    changed += 1;
  }
}
console.log(`redacted ${changed} file(s)`);
