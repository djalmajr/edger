import { parseManifest, versionProblem } from "./lib/projects";

const LANGUAGE_BY_EXTENSION = {
  css: "CSS",
  html: "HTML",
  htm: "HTML",
  js: "JavaScript",
  json: "JSON",
  jsx: "JavaScript React",
  md: "Markdown",
  mjs: "JavaScript",
  ts: "TypeScript",
  tsx: "TypeScript React",
  yaml: "YAML",
  yml: "YAML",
};

export function languageFor(path) {
  return LANGUAGE_BY_EXTENSION[path.split(".").pop()?.toLowerCase()] || "Plain text";
}

/** Where the search and Problems stop. A count at its limit can miss others. */
const MAX_FILE_MATCHES = 200;
const MAX_MATCHES = 2000;
export const MAX_PROBLEMS = 100;
// A regular expression can match nothing at each position of a line, and each
// try can read the rest of it: a long line would take the square of its size.
const MAX_EMPTY_MATCHES = 2000;

export function searchProjectFiles(files, query, { caseSensitive = false, regex = false } = {}) {
  if (!query) return { error: null, matchCount: 0, moreFiles: false, results: [], truncated: false };
  let pattern;
  try {
    const source = regex ? query : query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    pattern = new RegExp(source, caseSensitive ? "g" : "gi");
  } catch {
    return { error: "Invalid regular expression", matchCount: 0, moreFiles: false, results: [], truncated: false };
  }

  const results = [];
  let matchCount = 0;
  let moreFiles = false;
  let truncated = false;
  for (const [path, content] of Object.entries(files).sort(([a], [b]) => a.localeCompare(b))) {
    const matches = [];
    let skipped = false;
    // As the editor breaks them, so a line and a column are the same there.
    const lines = content.split(/\r\n?|\n/);
    for (let index = 0; index < lines.length && matches.length < MAX_FILE_MATCHES && matchCount < MAX_MATCHES; index += 1) {
      pattern.lastIndex = 0;
      let empty = 0;
      for (const match of lines[index].matchAll(pattern)) {
        if (!match[0]) {
          empty += 1;
          if (empty < MAX_EMPTY_MATCHES) continue;
          skipped = true;
          break;
        }
        matches.push({ line: index + 1, start: match.index || 0, end: (match.index || 0) + match[0].length, text: lines[index] });
        matchCount += 1;
        if (matches.length >= MAX_FILE_MATCHES || matchCount >= MAX_MATCHES) break;
      }
    }
    const stopped = matchCount >= MAX_MATCHES;
    const more = skipped || stopped || matches.length >= MAX_FILE_MATCHES;
    if (matches.length) results.push({ path, matches, truncated: more });
    if (more) truncated = true;
    if (stopped || (skipped && !matches.length)) moreFiles = true;
    if (stopped) break;
  }
  return { error: null, matchCount, moreFiles, results, truncated };
}

export function reorderItems(items, from, target, side = "after") {
  if (from === target || !items.includes(from) || !items.includes(target)) return items;
  const next = items.filter((item) => item !== from);
  const targetIndex = next.indexOf(target) + (side === "after" ? 1 : 0);
  next.splice(targetIndex, 0, from);
  return next.every((item, index) => item === items[index]) ? items : next;
}

export function highlightCode(path, source) {
  const language = languageFor(path);
  if (language === "HTML") return highlightByPattern(source, /<!--[\s\S]*?-->|<\/?[A-Za-z][^>]*>|&(?:[A-Za-z]+|#\d+);/g, htmlToken);
  if (language === "YAML") return highlightByPattern(source, /#[^\n]*|^[ \t-]*[A-Za-z_][\w.-]*(?=\s*:)|"(?:\\.|[^"\\])*"|'[^']*'|\b(?:true|false|null|\d+(?:\.\d+)?)\b/gm, yamlToken);
  if (language === "JSON") return highlightByPattern(source, /"(?:\\.|[^"\\])*"(?=\s*:)|"(?:\\.|[^"\\])*"|\b(?:true|false|null)\b|-?\b\d+(?:\.\d+)?\b/g, jsonToken);
  if (["JavaScript", "TypeScript", "JavaScript React", "TypeScript React", "CSS"].includes(language)) {
    return highlightByPattern(source, /\/\*[\s\S]*?\*\/|\/\/[^\n]*|`(?:\\.|[^`\\])*`|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\b(?:async|await|break|case|catch|class|const|continue|default|delete|do|else|export|extends|false|finally|for|from|function|if|import|in|instanceof|interface|let|new|null|of|return|static|super|switch|this|throw|true|try|type|typeof|undefined|var|void|while|yield)\b|\b\d+(?:\.\d+)?\b/g, scriptToken);
  }
  return escapeHtml(source);
}

/** Gives the line and the column of an offset, in the time of one reading of the text. */
function placeFinder(source) {
  let starts;
  return (offset) => {
    if (!starts) {
      starts = [0];
      for (let at = source.indexOf("\n"); at >= 0; at = source.indexOf("\n", at + 1)) starts.push(at + 1);
    }
    let low = 0;
    let high = starts.length;
    while (high - low > 1) {
      const middle = (low + high) >> 1;
      if (starts[middle] <= offset) low = middle;
      else high = middle;
    }
    return { line: low + 1, column: offset - starts[low] };
  };
}

export function lintDocument(path, source, files) {
  const diagnostics = [];
  const placeOf = placeFinder(source);
  const report = (offset, message) => {
    if (diagnostics.length < MAX_PROBLEMS) diagnostics.push({ ...placeOf(offset), message, severity: "error" });
  };
  if (/\.json$/i.test(path)) {
    try { JSON.parse(source); } catch (error) { report(jsonErrorOffset(source, error.message), error.message.replace(/^JSON\.parse: /, "")); }
  }
  if (/\.ya?ml$/i.test(path)) {
    for (const { index } of source.matchAll(/\t.*/g)) report(index, "YAML indentation must use spaces, not tabs.");
  }
  if (path === "manifest.yaml") {
    const fields = parseManifest(source);
    /** Where the value of a field starts, or its line ends. */
    const valueOf = (field) => {
      const found = source.match(new RegExp(`^${field}:[ \\t]*`, "m"));
      return found ? found.index + found[0].length : 0;
    };
    for (const field of ["name", "version", "entrypoint"]) {
      if (!fields[field]) report(valueOf(field), `Manifest ${field} is required.`);
    }
    const refused = fields.version && versionProblem(fields.version);
    if (refused) report(valueOf("version"), refused);
    if (fields.entrypoint && files[fields.entrypoint] === undefined) report(valueOf("entrypoint"), `Entrypoint not found: ${fields.entrypoint}`);
    if (fields.name && !/^[a-z0-9][a-z0-9._-]*$/.test(fields.name)) report(valueOf("name"), "Worker name must be URL-safe.");
  }
  if (/\.(?:js|jsx|mjs|ts|tsx|css)$/i.test(path)) lintDelimiters(source, report);
  if (/\.html?$/i.test(path)) lintHtml(source, report);
  return diagnostics;
}

function escapeHtml(value) {
  return String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;").replaceAll("'", "&#039;");
}

function highlightByPattern(source, pattern, classifier) {
  let output = "";
  let cursor = 0;
  for (const match of source.matchAll(pattern)) {
    output += escapeHtml(source.slice(cursor, match.index));
    output += `<span class="token ${classifier(match[0])}">${escapeHtml(match[0])}</span>`;
    cursor = (match.index || 0) + match[0].length;
  }
  return output + escapeHtml(source.slice(cursor)) + (source.endsWith("\n") ? " " : "");
}

function htmlToken(value) { return value.startsWith("<!--") ? "comment" : value.startsWith("&") ? "entity" : "tag"; }
function yamlToken(value) { return value.startsWith("#") ? "comment" : /:$/.test(value) || /^[ \t-]*[A-Za-z_]/.test(value) && !/["']/.test(value) ? "property" : /^["']/.test(value) ? "string" : "literal"; }
function jsonToken(value) { return /^"/.test(value) ? (/"(?=\s*:)/.test(value) ? "property" : "string") : "literal"; }
function scriptToken(value) { return /^\/\//.test(value) || /^\/\*/.test(value) ? "comment" : /^[`"']/.test(value) ? "string" : /^\d/.test(value) ? "number" : "keyword"; }

// The words of Chrome, Firefox and Safari. Only at the start: Chrome also
// repeats a piece of the text in the message.
const TEXT_ENDED = /^(?:JSON\.parse: |JSON Parse error: )?(?:unexpected end|unexpected EOF|unterminated|end of data)/i;

/** Where the text stops being JSON. */
function jsonErrorOffset(source, message) {
  const position = message.match(/position (\d+)/)?.[1];
  if (position) return Number(position);
  // Not every browser and not every message says it. A start of the text that
  // only fails because it ends is still good, so the first bad one is searched.
  const isBad = (length) => {
    try { JSON.parse(source.slice(0, length)); return false; } catch (error) {
      const at = error.message.match(/position (\d+)/)?.[1];
      return at ? Number(at) < length : !TEXT_ENDED.test(error.message);
    }
  };
  let good = 0;
  let bad = source.length + 1;
  while (bad - good > 1) {
    const middle = (good + bad) >> 1;
    if (isBad(middle)) bad = middle;
    else good = middle;
  }
  return good;
}

function lintDelimiters(source, report) {
  const stack = [];
  const pairs = { ")": "(", "]": "[", "}": "{" };
  let quote = "";
  let quoteStart = 0;
  let escaped = false;
  for (let index = 0; index < source.length; index += 1) {
    const char = source[index];
    const next = source[index + 1];
    if (quote) {
      if (escaped) escaped = false;
      else if (char === "\\") escaped = true;
      else if (char === quote) quote = "";
      continue;
    }
    if (char === "/" && next === "/") { index = source.indexOf("\n", index); if (index < 0) break; continue; }
    if (char === "/" && next === "*") { const end = source.indexOf("*/", index + 2); if (end < 0) { report(index, "Unclosed block comment."); break; } index = end + 1; continue; }
    if ('"\'`'.includes(char)) { quote = char; quoteStart = index; continue; }
    if ("([{".includes(char)) stack.push({ char, index });
    else if (pairs[char]) {
      const open = stack.pop();
      if (!open || open.char !== pairs[char]) report(index, `Unexpected ${char}.`);
    }
  }
  if (quote) report(quoteStart, "Unclosed string literal.");
  for (const open of stack.reverse()) report(open.index, `Unclosed ${open.char}.`);
}

function lintHtml(source, report) {
  const stack = [];
  const voidTags = new Set(["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"]);
  for (const match of source.matchAll(/<\/?([A-Za-z][\w:-]*)\b[^>]*>/g)) {
    const tag = match[1].toLowerCase();
    if (voidTags.has(tag) || /\/>$/.test(match[0])) continue;
    if (match[0].startsWith("</")) {
      const open = stack.pop();
      if (!open || open.tag !== tag) report(match.index, `Unexpected closing tag </${tag}>.`);
    } else stack.push({ tag, index: match.index });
  }
  for (const open of stack.reverse()) report(open.index, `Unclosed <${open.tag}> tag.`);
}
