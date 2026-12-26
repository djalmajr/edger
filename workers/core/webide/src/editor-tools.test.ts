import { describe, expect, it, vi } from "vitest";

import { lintDocument, MAX_PROBLEMS, searchProjectFiles } from "./editor-tools.js";

/** Each problem as the text that comes right after its place. */
const placesOf = (path: string, source: string) =>
  lintDocument(path, source, {}).map(({ column, line }) =>
    source.split("\n")[line - 1].slice(column).replace("\r", ""),
  );

describe("the place of a problem", () => {
  it.each([
    ["a.json", '{\n  "one": 1,\n  "two": }\n', ["}"]],
    ["a.json", '{\n  "the end": 1 x\n}', ["x"]],
    ["a.json", '{\n  "one": 1,\n}', ["}"]],
    ["a.json", '{\n  "one": tru }', [" }"]],
    ["a.json", '{\r\n  "one": 1,\r\n  "two": ?\r\n}', ["?"]],
    ["a.json", '[1,\n 2', [""]],
    ["a.json", "", [""]],
    ["a.yaml", "a: 1\n  \tb: 2\n\tc: 3", ["\tb: 2", "\tc: 3"]],
    ["a.ts", "// {\nconst a = 1;\nconst f = ({;\n", ["{;", "({;"]],
    ["a.ts", "/* (\n( */\n  ) + 1", [") + 1"]],
    ["a.ts", 'const a = 1;\nconst b = "x;\nconst c;', ['"x;']],
    ["a.ts", "let a;\n  /* never\nends", ["/* never"]],
    ["a.html", "<p>\n  <b>x</i>\n</p>", ["</i>"]],
    ["a.html", "<main>\n  <h1>Flow", ["<h1>Flow", "<main>"]],
  ])("in %s, %j", (path, source, places) => {
    expect(placesOf(path, source)).toEqual(places);
  });

  it("in a manifest is the value of the field", () => {
    expect(
      placesOf("manifest.yaml", '# note\nentrypoint: missing.js\nname:  Bad Name\nversion: "1.0"\n'),
    ).toEqual(['"1.0"', "missing.js", "Bad Name"]);
    expect(placesOf("manifest.yaml", "name: a\nversion:\nentrypoint: x")).toEqual(["", "x"]);
  });

  it.each([
    ["a.yaml", "\t\n"],
    ["a.ts", ")\n"],
    ["a.ts", "(\n"],
    ["a.html", "</p>\n"],
    ["a.html", "<p>\n"],
  ])("in %s stops at the limit, in the same order and in little time: %j", (path, line) => {
    const inOrder = (count: number) => lintDocument(path, line.repeat(count), {});
    const few = inOrder(MAX_PROBLEMS - 1);
    expect(few).toHaveLength(MAX_PROBLEMS - 1);
    const start = performance.now();
    const many = inOrder(30_000);
    // It took more than 10 s when each problem read the text again.
    expect(performance.now() - start).toBeLessThan(1500);
    expect(many).toHaveLength(MAX_PROBLEMS);
    const lines = many.map((problem) => problem.line);
    // What is not closed is told from the last one.
    const first = /^[(<]/.test(line) && !line.startsWith("</") ? 30_000 : 1;
    expect(lines).toEqual(Array.from({ length: MAX_PROBLEMS }, (_, at) => Math.abs(first - (first > 1 ? at : -at))));
  });

  // The messages of Firefox and Safari, which Node does not give.
  it.each([
    ["JSON.parse: unexpected character at line 3 column 9 of the JSON data", "JSON.parse: end of data when ',' or '}' was expected"],
    ["JSON Parse error: Unexpected token '}'", "JSON Parse error: Unexpected EOF"],
  ])("in a file of JSON does not need its position in %j", (refused, ended) => {
    const source = '{\n  "one": 1,\n  "two": }\n';
    const parse = vi.spyOn(JSON, "parse").mockImplementation((text: string) => {
      throw new SyntaxError(text.length > source.indexOf("}") ? refused : ended);
    });
    try {
      expect(lintDocument("a.json", source, {})).toMatchObject([{ column: 9, line: 3 }]);
    } finally {
      parse.mockRestore();
    }
  });
});

describe("the search", () => {
  const find = (text: string, query: string) =>
    searchProjectFiles({ a: text }, query, { regex: true }).results.flatMap(({ matches }) =>
      matches.map(({ end, line, start }) => [line, start, end]),
    );
  const text = "abc 123;\r\nno digit\r\n7 and 89;\r\n";

  it("goes on in the line after an empty match", () => {
    expect(find(text, "[0-9]*")).toEqual([[1, 4, 7], [3, 0, 1], [3, 6, 8]]);
    expect(find(text, "x*")).toEqual([]);
  });

  it("reads the end of a line without its CR", () => {
    expect(find(text, ";$")).toEqual([[1, 7, 8], [3, 8, 9]]);
    expect(find(text, "^no digit$")).toEqual([[2, 0, 8]]);
    expect(find(text, "\\r")).toEqual([]);
    expect(find(text.replaceAll("\r\n", "\n"), ";$")).toEqual([[1, 7, 8], [3, 8, 9]]);
  });

  it("says when it stopped before the end of a file", () => {
    const search = (count: number) => searchProjectFiles({ a: "x\n".repeat(count), b: "x" }, "x");
    expect(search(199)).toMatchObject({
      matchCount: 200, moreFiles: false, results: [{ truncated: false }, { truncated: false }], truncated: false,
    });
    expect(search(300)).toMatchObject({
      matchCount: 201, moreFiles: false, results: [{ truncated: true }, { truncated: false }], truncated: true,
    });
  });

  it("says when it stopped before the last files", () => {
    const search = (files: number) =>
      searchProjectFiles(Object.fromEntries(Array.from({ length: files }, (_, at) => [`${at}`, "x\n".repeat(150)])), "x");
    expect(search(13)).toMatchObject({ matchCount: 1950, moreFiles: false, truncated: false });
    expect(search(20)).toMatchObject({ matchCount: 2000, moreFiles: true, truncated: true });
    expect(search(20).results.at(-1)).toMatchObject({ truncated: true });
  });

  it("gives up on a long line that only has empty matches, and says so", () => {
    const start = performance.now();
    const found = searchProjectFiles({ a: `${"a".repeat(100_000)}\nzzz` }, ".*zzz|", { regex: true });
    // It took more than 5 s when each position was tried.
    expect(performance.now() - start).toBeLessThan(2500);
    expect(found.results).toMatchObject([{ matches: [{ end: 3, line: 2, start: 0 }], truncated: true }]);
    const none = searchProjectFiles({ a: `${"a".repeat(9000)}1` }, "[0-9]*", { regex: true });
    expect(none).toEqual({ error: null, matchCount: 0, moreFiles: true, results: [], truncated: true });
    // A line of the size that people write is read to its end.
    expect(find(`${"a".repeat(1500)}1`, "[0-9]*")).toEqual([[1, 1500, 1501]]);
  });
});
