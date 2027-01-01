import { expect } from "e2e";

import { appPackage } from "../lib/apps.ts";
import { appRow, openApp, section, signIn, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { zip } from "../lib/zip.ts";

const test = journey("publish-an-app");

test("publish-an-app: a valid package answers at its address and a refused one creates nothing", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Publish a version");
  const choose = dialog.getByRole("button", "Choose file");
  const note = dialog.getByLabel("What changed (optional)");
  const publish = dialog.getByRole("button", "Publish");
  const names = async () => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return [...new Set(body.workers.map((worker: { name: string }) => worker.name))].sort();
  };

  await test.step("1. Publish app opens the dialog, with nothing to publish yet", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await section(screen, "Applications").tap();
    await screen.getByRole("button", "Publish app").tap();
    await expect(dialog).toBeVisible();
    await expect(publish).toBeDisabled();
    await expect(note).toBeVisible();
  });

  await test.step("2. A package without an entrypoint is refused by the check, with Publish disabled", async () => {
    await choose.setInputFiles({
      buffer: zip({ "notes.txt": "no app here" }),
      mimeType: "application/zip",
      name: "notes.zip",
    });
    await expect(dialog.getByText(/package has no entrypoint/)).toBeVisible();
    await expect(dialog.getByText("notes.zip")).toBeVisible();
    await expect(publish).toBeDisabled();
    // A browser says nothing about the choice of the file that the field already has.
    const field = await browser.evaluate(
      () => (document.querySelector('[role="dialog"] input[type="file"]') as HTMLInputElement).value,
    );
    expect(field).toBe("");
  });

  await test.step("3. A package that EdgeR refuses shows the reason and creates no app", async () => {
    await choose.setInputFiles({
      buffer: zip({ "index.ts": "", "manifest.yaml": 'name: broken\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\nlogPath: sometimes\n' }),
      mimeType: "application/zip",
      name: "broken.zip",
    });
    await expect(dialog.getByText(/unknown variant `sometimes`/)).toBeVisible();
    await expect(publish).toBeDisabled();
    expect(await names()).toEqual(["cpanel", "webide"]);
    expect((await edger.call("/broken")).status).toBe(404);
  });

  await test.step("4. A valid package with a note shows its name and size, and goes live with the note in the history", async () => {
    await choose.setInputFiles({
      buffer: appPackage("hello", "1.0.0"),
      mimeType: "application/zip",
      name: "hello.zip",
    });
    await expect(dialog.getByText("hello.zip")).toBeVisible();
    await expect(dialog.getByText(/2 files/)).toBeVisible();
    await expect(dialog.getByText("1.0.0")).toBeVisible();
    await note.fill("the first publish");
    await publish.tap();
    const live = screen.getByRole("dialog", "1.0.0 is live");
    await expect(live).toContainText("Package installed");
    await expect(live).toContainText("Traffic changed");
    await expect(live.getByText(/Release command\s*Not configured/)).toHaveCount(0);
    await expect(live.getByRole("button", `Open ${new URL(edger.url).host}/hello`)).toBeVisible();
    await live.getByRole("button", "Close").first().tap();
    await expect(dialog).toHaveCount(0);
    // Closing from the list opens the page of the new app, note and all.
    await expect(screen.getByText("Live now")).toBeVisible();
    await expect(screen.getByText("the first publish")).toBeVisible();
    await expect(appRow(screen, "broken")).toHaveCount(0);
  });

  await test.step("5. A second version published from the page of the app says what stays to go back to", async () => {
    await screen.getByRole("button", "Publish").tap();
    await choose.setInputFiles({
      buffer: appPackage("hello", "1.1.0"),
      mimeType: "application/zip",
      name: "hello.zip",
    });
    await expect(dialog.getByText(/1\.1\.0, in place of 1\.0\.0/)).toBeVisible();
    await note.fill("raised the version");
    await publish.tap();
    const live = screen.getByRole("dialog", "1.1.0 is live");
    await expect(live.getByText("1.0.0 stays, to go back to")).toBeVisible();
    await live.getByRole("button", "Close").first().tap();
    await expect(dialog).toHaveCount(0);
    // The page of the app stays where it is, with the new version answering.
    expect(await browser.evaluate(() => location.pathname)).toBe("/cpanel/workers/hello/deployments");
    await expect(screen.getByText("Live now")).toBeVisible();
    expect((await edger.call("/hello")).body.version).toBe("1.1.0");
  });

  await test.step("6. On the page of the app a package of another app is refused, and Open shows the answer", async () => {
    await screen.getByRole("button", "Publish").tap();
    await choose.setInputFiles({
      buffer: appPackage("shop", "2.0.0"),
      mimeType: "application/zip",
      name: "shop.zip",
    });
    await expect(dialog.getByText("This package is of shop, not of hello.")).toBeVisible();
    await expect(publish).toBeDisabled();
    await dialog.getByRole("button", "Close").first().tap();
    // The card of the version answering opens the app in a new tab.
    await openApp(screen, "hello");
    await expect(versionRow(screen, "1.1.0")).toBeVisible();
    await browser.waitForPopup(() => screen.getByRole("button", "Open").tap());
    await expect(screen.getByText('{"app":"hello","version":"1.1.0"}')).toBeVisible();
    expect(await edger.call("/hello")).toEqual({ body: { app: "hello", version: "1.1.0" }, status: 200 });
    expect(await names()).toEqual(["cpanel", "hello", "webide"]);
  });
});

test("publish-an-app: a package that declares a missing entrypoint file is refused", async ({
  app,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Publish a version");
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Applications").tap();
  await screen.getByRole("button", "Publish app").tap();
  await dialog.getByRole("button", "Choose file").setInputFiles({
    buffer: zip({ "manifest.yaml": 'name: hollow\nversion: "1.0.0"\nentrypoint: missing.ts\nkind: fetch\n' }),
    mimeType: "application/zip",
    name: "hollow.zip",
  });
  await expect(dialog.getByText(/package is missing the file declared in entrypoint: "missing\.ts"/)).toBeVisible();
  await expect(dialog.getByRole("button", "Publish")).toBeDisabled();
  expect((await edger.call("/hollow")).status).toBe(404);
});
