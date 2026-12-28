import { expect } from "e2e";

import { install } from "../lib/apps.ts";
import { chooseAction, openApp, signIn, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";

const test = journey("disable-and-enable-a-version");

test("disable-and-enable-a-version: a disabled version stops answering and an enabled one returns", async ({
  app,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
  const older = versionRow(screen, "1.0.0");
  const newer = versionRow(screen, "1.1.0");
  const served = async (path: string) => (await edger.call(path)).body.version;
  const status = async (version: string) => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return body.workers.find(
      (worker: { name: string; version: string }) => worker.name === "shop" && worker.version === version,
    ).status;
  };

  await test.step("1. Both versions answer, and the newer one is the default", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await expect(newer).toContainText("Default");
    await expect(older).toContainText("Enabled");
    expect(await served("/shop")).toBe("1.1.0");
    expect(await served("/shop@1.1.0")).toBe("1.1.0");
  });

  await test.step("2. Disable version stops it, and the other version takes the address", async () => {
    await chooseAction(screen, "1.1.0", "Disable version");
    await expect(newer).toContainText("Disabled");
    await expect(newer.getByRole("button", "Open URL")).toBeDisabled();
    await expect(older).toContainText("Default");
    expect(await status("1.1.0")).toBe("disabled");
    expect((await edger.call("/shop@1.1.0")).status).toBe(404);
    expect(await served("/shop")).toBe("1.0.0");
  });

  await test.step("3. Enable version brings it back as the default", async () => {
    await chooseAction(screen, "1.1.0", "Enable version");
    await expect(newer).toContainText("Default");
    await expect(older).toContainText("Enabled");
    expect(await status("1.1.0")).toBe("loaded");
    expect(await served("/shop@1.1.0")).toBe("1.1.0");
    expect(await served("/shop")).toBe("1.1.0");
  });
});

test("disable-and-enable-a-version: disabling the only enabled version asks first, and a disabled row shows no health", async ({
  app,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
  const older = versionRow(screen, "1.0.0");
  const newer = versionRow(screen, "1.1.0");

  await test.step("6. Disable the newer version: its Health shows a dash", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await chooseAction(screen, "1.1.0", "Disable version");
    await expect(newer).toContainText("Disabled");
    await expect(newer).toContainText("—");
  });

  await test.step("7. Disable the only enabled version: confirm, then it stops answering", async () => {
    await chooseAction(screen, "1.0.0", "Disable version");
    const dialog = screen.getByRole("dialog", "Disable version");
    await expect(dialog).toContainText("app URL stops responding");
    await dialog.getByRole("button", "Cancel").tap();
    await expect(dialog).toHaveCount(0);
    await expect(older).toContainText("Default");
    await chooseAction(screen, "1.0.0", "Disable version");
    await dialog.getByRole("button", "Disable").tap();
    await expect(older).toContainText("Disabled");
    expect((await edger.call("/shop")).status).toBe(404);
  });
});

test("disable-and-enable-a-version: a change that EdgeR did not make is said, with the focus on the reason", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
  const alert = screen.getByRole("alert");
  const dialog = screen.getByRole("dialog", "Delete version");
  const focused = () => browser.evaluate(() => document.activeElement?.getAttribute("role") ?? "");
  const failing = (path: string) =>
    browser.route(path, (route) => route.fulfill({ json: { message: "store unavailable" }, status: 500 }));
  await signIn(app, screen, edger, edger.rootKey);
  await openApp(screen, "shop");

  await test.step("4. Disable version", async () => {
    const DISABLE = "**/api/admin/workers/shop/disable?*";
    await failing(DISABLE);
    await chooseAction(screen, "1.1.0", "Disable version");
    await expect(alert).toHaveText("store unavailable");
    await expect.poll(focused).toBe("alert");
    // The menu gives the focus back when its animation ends: the message keeps it.
    await browser.evaluate(() => new Promise<boolean>((done) => setTimeout(() => done(true), 500)));
    expect(await focused()).toBe("alert");
    await expect(versionRow(screen, "1.1.0")).toContainText("Default");
    await browser.unroute(DISABLE);
    await chooseAction(screen, "1.1.0", "Disable version");
    await expect(versionRow(screen, "1.1.0")).toContainText("Disabled");
    await expect(alert).toHaveCount(0);
  });

  await test.step("5. Delete version", async () => {
    const DELETE = "**/api/admin/workers/shop?*";
    await failing(DELETE);
    await chooseAction(screen, "1.0.0", "Delete version");
    await dialog.getByRole("button", "Delete").tap();
    await expect(dialog.getByRole("alert")).toHaveText("store unavailable");
    await expect.poll(focused).toBe("alert");
    expect((await edger.call("/shop@1.0.0")).status).toBe(200);
    await browser.unroute(DELETE);
    await dialog.getByRole("button", "Delete").tap();
    await expect(dialog).toHaveCount(0);
    await expect(versionRow(screen, "1.0.0")).toHaveCount(0);
  });
});
