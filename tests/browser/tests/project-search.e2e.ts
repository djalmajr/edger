import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, editor, openWebIde } from "../lib/webide.ts";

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
