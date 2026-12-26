import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, edit, editor, openFile, openWebIde } from "../lib/webide.ts";

const test = journey("project-search");

test("project-search: the shortcut opens the search from the editor, and not over a dialog", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const search = screen.getByRole("textbox", "Search project files");
  const searchButton = screen.getByRole("button", { name: "Search", exact: true });
  const explorer = screen.getByText("EXPLORER");
  /** The accessible name of what has the focus. */
  const focused = () => browser.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? "");
  await openWebIde(app, screen, edger);
  await createProject(screen);
  const text = await editor(screen, "index.html").inputValue();

  for (const keys of ["Control+Shift+F", "Meta+Shift+F"]) {
    await test.step(`11. ${keys} from the editor opens the search with the focus in its field`, async () => {
      await editor(screen, "index.html").tap();
      await browser.keyboard.press(keys);
      await expect(search).toBeVisible();
      await expect.poll(focused).toBe("Search project files");
      await browser.keyboard.type("Hello");
      await expect(search).toHaveValue("Hello");
      await expect(screen.getByRole("button", "index.html").first()).toBeVisible();
      expect(await editor(screen, "index.html").inputValue()).toBe(text);
    });

    await test.step(`11. ${keys} with the search open selects what it has`, async () => {
      await editor(screen, "index.html").tap();
      await browser.keyboard.press(keys);
      await expect.poll(focused).toBe("Search project files");
      await browser.keyboard.type("title");
      await expect(search).toHaveValue("title");
      await screen.getByRole("button", { name: "Explorer", exact: true }).tap();
      await expect(explorer).toBeVisible();
    });
  }

  await test.step("11. The other shortcuts of the editor stay as they were", async () => {
    await editor(screen, "index.html").tap();
    for (const keys of ["Control+f", "Control+Alt+Shift+F", "Shift+F"]) await browser.keyboard.press(keys);
    await expect(explorer).toBeVisible();
    await expect.poll(focused).toBe("index.html editor");
    await browser.keyboard.press("Control+s");
    await expect(screen.getByText("Draft saved locally")).toBeVisible();
  });

  await test.step("11. With a dialog open the shortcut does nothing", async () => {
    await screen.getByRole("button", "New file").tap();
    const dialog = screen.getByRole("dialog", "New file");
    await dialog.getByLabel("Name or path").fill("notes.md");
    await browser.keyboard.press("Control+Shift+F");
    await expect(dialog).toBeVisible();
    await expect(search).toHaveCount(0);
    expect(await browser.evaluate(() => document.activeElement?.id ?? "")).toBe("file-path");
    await dialog.getByRole("button", "Cancel").tap();
    await expect(dialog).toHaveCount(0);

    await screen.getByRole("button", { name: "Settings", exact: true }).tap();
    await screen.getByRole("dialog").waitFor();
    await browser.keyboard.press("Control+Shift+F");
    await expect(screen.getByRole("dialog")).toBeVisible();
    await expect(search).toHaveCount(0);
    await browser.keyboard.press("Escape");
    await expect(screen.getByRole("dialog")).toHaveCount(0);
    await browser.keyboard.press("Control+Shift+F");
    await expect(search).toBeVisible();
    await expect(searchButton).toHaveAttribute("aria-pressed", "true");
  });
});

test("project-search: the icon gives the focus, nothing found is said, and a result opens at its line", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const search = screen.getByRole("textbox", "Search project files");
  const focused = () => browser.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? "");
  const nothing = screen.getByText("No results.", { exact: true });
  const lines = Array.from({ length: 400 }, (_, index) => `<p>Line ${index + 1}</p>`);
  lines[299] = `${"<b></b>".repeat(60)}needle`;
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", lines.join("\n"));
  await openFile(screen, "manifest.yaml");

  await test.step("2. The icon opens the search with the focus in its field", async () => {
    await screen.getByRole("button", { name: "Search", exact: true }).tap();
    await expect.poll(focused).toBe("Search project files");
    await browser.keyboard.type("definitely-not-present");
    await expect(search).toHaveValue("definitely-not-present");
  });

  await test.step("8. A search that finds nothing says so", async () => {
    await expect(nothing).toBeVisible();
  });

  await test.step("10. A result opens its file with the cursor at the line, on the screen", async () => {
    await screen.getByRole("button", { name: "Search", exact: true }).tap();
    await browser.keyboard.type("needle");
    await expect(search).toHaveValue("needle");
    await expect(nothing).toHaveCount(0);
    await screen.getByRole("button", /^300/).tap();
    await expect.poll(focused).toBe("index.html editor");
    const cursor = await browser.evaluate(() => {
      const field = document.activeElement as HTMLTextAreaElement;
      const before = field.value.slice(0, field.selectionStart);
      const top = (before.split("\n").length - 1) * Number.parseFloat(getComputedStyle(field).lineHeight);
      return {
        after: field.value.slice(field.selectionStart, field.selectionStart + 6),
        line: before.split("\n").length,
        seen: top >= field.scrollTop && top < field.scrollTop + field.clientHeight,
        selected: field.selectionEnd - field.selectionStart,
        sideways: field.scrollLeft > 0,
      };
    });
    expect(cursor).toEqual({ after: "needle", line: 300, seen: true, selected: 0, sideways: true });
    await browser.keyboard.type("found ");
    await expect(editor(screen, "index.html")).toHaveValue(lines.join("\n").replace("needle", "found needle"));
  });
});

test("project-search: the total, the marks and the two buttons follow what is searched", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const search = screen.getByRole("textbox", "Search project files");
  const matchCase = screen.getByRole("button", "Match case");
  const regex = screen.getByRole("button", "Use regular expression");
  const total = (text: string) => screen.getByText(text, { exact: true });
  const marks = browser.locator("mark");
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", "<h1>Hello</h1>\nsay hello, Hello");
  await screen.getByRole("button", { name: "Search", exact: true }).tap();

  await test.step("3. The total and the marks", async () => {
    await search.fill("hello");
    await expect(total("3 results in 1 file.")).toBeVisible();
    await expect(marks).toHaveText(["Hello", "hello", "Hello"]);
  });
  await test.step("4. Match case, lower case", async () => {
    await expect(matchCase).toHaveAttribute("aria-pressed", "false");
    await matchCase.tap();
    await expect(matchCase).toHaveAttribute("aria-pressed", "true");
    await expect(marks).toHaveText(["hello"]);
  });
  await test.step("5. Match case, with a capital", async () => {
    await search.fill("Hello");
    await expect(total("2 results in 1 file.")).toBeVisible();
    await expect(marks).toHaveText(["Hello", "Hello"]);
  });
  await test.step("6. A regular expression", async () => {
    await expect(regex).toHaveAttribute("aria-pressed", "false");
    await regex.tap();
    await expect(regex).toHaveAttribute("aria-pressed", "true");
    await search.fill("H[a-z]+o$");
    await expect(marks).toHaveText(["Hello"]);
  });
  await test.step("7. A regular expression that is not valid", async () => {
    await search.fill("[");
    await expect(screen.getByRole("alert")).toHaveText("Invalid regular expression");
    await expect(marks).toHaveCount(0);
  });
});
