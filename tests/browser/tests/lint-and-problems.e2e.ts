import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, editor, openFile, openWebIde } from "../lib/webide.ts";

const test = journey("lint-and-problems");

test("lint-and-problems: a click on a problem takes the cursor to its line and column", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const problem = (text: RegExp) => screen.getByRole("button", text);
  /** The editor with the focus, and what comes right after its cursor. */
  const cursor = () =>
    browser.evaluate(() => {
      const field = document.activeElement;
      if (!(field instanceof HTMLTextAreaElement)) return null;
      const { selectionEnd, selectionStart: at, value } = field;
      return {
        after: value.slice(at).split("\n")[0]!,
        file: field.getAttribute("aria-label"),
        line: value.slice(0, at).split("\n").length,
        selected: selectionEnd - at,
      };
    });
  const write = async (path: string, text: string) => {
    await screen.getByRole("button", "New file").tap();
    const dialog = screen.getByRole("dialog", "New file");
    await dialog.getByRole("textbox", "Name or path").fill(path);
    await dialog.getByRole("button", "Apply").tap();
    await editor(screen, path).fill(text);
  };
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await screen.getByRole("button", /^problems/i).tap();

  for (const [step, path, text, said, after, line] of [
    ["2 and 3", "broken.json", '{\n  "one": 1,\n  "value": }\n', /^Ln 3: Unexpected token/, "}", 3],
    ["4 and 5", "broken.ts", "const one = 1;\nexport function flow( {\n", /^Ln 2: Unclosed \(/, "( {", 2],
    ["6", "broken.html", "<html>\n  <h1>Flow", /^Ln 2: Unclosed <h1>/, "<h1>Flow", 2],
    ["7", "broken.yaml", "a: 1\n  \tb: 2", /^Ln 2: YAML indentation/, "\tb: 2", 2],
  ] as const) {
    await test.step(`${step}. ${path}`, async () => {
      await write(path, text);
      await problem(said).tap();
      expect(await cursor()).toEqual({ after, file: `${path} editor`, line, selected: 0 });
    });
  }

  await test.step("8. A version that EdgeR refuses, and then no version", async () => {
    await openFile(screen, "manifest.yaml");
    const text = await editor(screen, "manifest.yaml").inputValue();
    await editor(screen, "manifest.yaml").fill(text.replace("1.0.0", "1.0"));
    await problem(/^Ln 2: Manifest version "1\.0" is not accepted/).tap();
    expect(await cursor()).toEqual({ after: '"1.0"', file: "manifest.yaml editor", line: 2, selected: 0 });
    await editor(screen, "manifest.yaml").fill(text.replace(/^version.*\n/m, ""));
    await expect(problem(/Manifest version is required/)).toBeVisible();
  });
});
