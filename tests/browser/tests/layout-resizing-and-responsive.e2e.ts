import type { Browser } from "@e2e-dev/web";
import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, editor, openWebIde } from "../lib/webide.ts";

const test = journey("layout-resizing-and-responsive");

/** What passes the right edge of the window, which is also where the page ends. */
const outside = (browser: Browser) =>
  browser.evaluate(() => {
    const page = document.scrollingElement!;
    const regions = Array.from(document.querySelectorAll("main, main > header, main > header button, main section"));
    return {
      page: page.scrollWidth > page.clientWidth,
      regions: regions.filter((region) => region.getBoundingClientRect().right > innerWidth).length,
    };
  });

test("layout-resizing-and-responsive: a narrow window says that the editor needs a wider one, and keeps the draft", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const notice = screen.getByText("The editor needs a wider window, of 640 px or more.");
  const text = editor(screen, "index.html");
  const preview = screen.getByText("Preview", { exact: true });
  const panel = screen.getByRole("button", /^logs/i);
  const explorer = screen.getByText("EXPLORER");
  const button = (name: string) => screen.getByRole("button", { exact: true, name });
  const editorWidth = () =>
    browser.evaluate(() => document.querySelector("textarea")!.getBoundingClientRect().width);
  /** What the Tab key reaches in the header, from its first button. */
  const tabStops = async () => {
    await button("Dashboard").focus();
    const names: string[] = [];
    for (;;) {
      const name = await browser.evaluate(() => {
        const active = document.activeElement;
        return active?.closest("main > header") ? (active.getAttribute("aria-label") ?? "") : null;
      });
      if (name === null) return names;
      names.push(name);
      await browser.keyboard.press("Tab");
    }
  };
  const resize = (width: number) => browser.setViewport({ height: 844, width });

  await test.step("1. A wide window shows every region", async () => {
    await resize(1280);
    await openWebIde(app, screen, edger);
    await createProject(screen);
    for (const region of [explorer, text, preview, panel]) await expect(region).toBeVisible();
    await expect(notice).toBeHidden();
    expect(await outside(browser)).toEqual({ page: false, regions: 0 });
  });

  await test.step("2. At 700 px the regions are the same", async () => {
    await text.fill("<p>draft</p>");
    await resize(700);
    for (const region of [explorer, text, preview, panel]) await expect(region).toBeVisible();
    await expect(notice).toBeHidden();
    expect(await outside(browser)).toEqual({ page: false, regions: 0 });
  });

  await test.step("3. Without the Preview and the panel, the editor takes their place", async () => {
    const before = await editorWidth();
    await button("Hide preview").tap();
    await button("Hide panel").tap();
    await expect(preview).toHaveCount(0);
    expect(await editorWidth()).toBeGreaterThan(before + 200);
    await button("Show preview").tap();
    await button("Show panel").tap();
    await expect(preview).toBeVisible();
  });

  await test.step("4. From 640 px down, the notice takes the place of the editor", async () => {
    await resize(640);
    await expect(text).toBeVisible();
    await expect(notice).toBeHidden();
    for (const width of [639, 390]) {
      await resize(width);
      await expect(notice).toBeVisible();
      for (const region of [text, preview, panel]) await expect(region).toBeHidden();
      await expect(explorer).toBeVisible();
      await expect(button("Deploy project")).toBeVisible();
      for (const name of ["Hide preview", "Hide panel"]) await expect(button(name)).toHaveCount(0);
      expect(await tabStops()).toEqual(["Dashboard", "Validate project", "Deploy project"]);
      expect(await outside(browser)).toEqual({ page: false, regions: 0 });
    }
  });

  await test.step("5. The search opens there too", async () => {
    await browser.keyboard.press("Control+Shift+F");
    await expect(screen.getByRole("textbox", "Search project files")).toBeVisible();
    await expect
      .poll(() => browser.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? ""))
      .toBe("Search project files");
    await expect(notice).toBeVisible();
  });

  await test.step("6. A wide window brings back the regions and the draft", async () => {
    await resize(1280);
    await expect(notice).toBeHidden();
    await expect(text).toHaveValue("<p>draft</p>");
    for (const region of [text, preview, panel]) await expect(region).toBeVisible();
    expect(await tabStops()).toEqual(["Dashboard", "Hide preview", "Hide panel", "Validate project", "Deploy project"]);
  });
});
