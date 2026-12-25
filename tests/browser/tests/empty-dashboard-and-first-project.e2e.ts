import { expect } from "e2e";

import { journey } from "../lib/journey.ts";
import { createProject, edit, editor, installedVersions, openWebIde, PROJECT, savedProject, validate } from "../lib/webide.ts";

const test = journey("empty-dashboard-and-first-project");

test("empty-dashboard-and-first-project: the first project survives a reload with its edit", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const emptyState = screen.getByText(/^No projects yet\. Create or import one to get started\.$/);
  const row = screen.getByRole("table").getByRole("row").filter({ has: screen.getByText(PROJECT) });
  const text = "<!doctype html>\n<h1>My first edit</h1>\n";

  await test.step("1. Recent projects says that there is no project yet", async () => {
    await openWebIde(app, screen, edger);
    await expect(screen.getByRole("heading", "Recent projects")).toBeVisible();
    await expect(emptyState).toBeVisible();
  });

  await test.step("2. Projects has the same empty state and no counter", async () => {
    await screen.getByRole("button", { name: "Projects", exact: true }).tap();
    await expect(screen.getByRole("heading", "Projects")).toBeVisible();
    await expect(emptyState).toBeVisible();
  });

  await test.step("3. New project opens the templates at Frontend", async () => {
    await screen.getByRole("button", { name: "Dashboard", exact: true }).tap();
    await screen.getByRole("button", /^New project/).tap();
    const dialog = screen.getByRole("dialog", "Create a new project");
    await expect(dialog.getByRole("tab", "Frontend")).toBeSelected();
    await expect(dialog.getByRole("button", /^Static SPA/)).toBeEnabled();
    await browser.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
  });

  await test.step("4. Static SPA creates the project and opens it, valid", async () => {
    await createProject(screen);
    await expect(editor(screen, "index.html")).toHaveValue(/Hello from EdgeR/);
    await validate(screen);
    expect((await savedProject(browser)).files["manifest.yaml"]).toContain(`name: ${PROJECT}\n`);
  });

  await test.step("5. An edit is saved in the browser and deploys nothing", async () => {
    await edit(browser, screen, "index.html", text);
    await expect(screen.getByRole("heading", "No deployment to preview")).toBeVisible();
    expect(await installedVersions(edger)).toEqual([]);
  });

  await test.step("6. The dashboard shows the project as a local draft", async () => {
    await screen.getByRole("button", { name: "Dashboard", exact: true }).tap();
    await expect(row).toContainText("Local draft");
    await expect(emptyState).toHaveCount(0);
  });

  await test.step("7. The project is still there after a reload", async () => {
    await browser.reload();
    await expect(row).toContainText("Local draft");
    expect((await savedProject(browser)).files["index.html"]).toBe(text);
  });

  await test.step("8. A tap anywhere on its row opens it with the edit", async () => {
    await row.getByText("1.0.0").tap();
    await expect(editor(screen, "index.html")).toHaveValue(text);
  });
});
