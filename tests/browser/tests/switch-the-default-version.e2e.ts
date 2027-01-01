import { expect } from "e2e";

import { appPackage, install } from "../lib/apps.ts";
import { appRow, chooseAction, openApp, signIn, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";

const test = journey("switch-the-default-version");

test("switch-the-default-version: the address without a version follows each change of the default", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  const address = () => browser.evaluate(() => location.pathname + location.search);
  const served = async (path: string) => (await edger.call(path)).body.version;
  const defaultInApi = async () => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return body.workers.find((worker: { name: string }) => worker.name === "shop").defaultVersion;
  };

  await test.step("1. The first version is the default", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await expect(versionRow(screen, "1.0.0")).toContainText("Default");
    expect(await served("/shop")).toBe("1.0.0");
  });

  await test.step("2. The second version becomes the default when it is published", async () => {
    await screen.getByRole("button", "Deploy app").tap();
    const dialog = screen.getByRole("dialog", "Deploy an app");
    await dialog.getByRole("button", /Drop a zip package/).setInputFiles({
      buffer: appPackage("shop", "1.1.0"),
      mimeType: "application/zip",
      name: "shop.zip",
    });
    await dialog.getByRole("button", "Deploy").tap();
    const result = screen.getByRole("dialog", "App deployed");
    await result.getByRole("button", "Show in the list").tap();
    await expect(result).toHaveCount(0);
    await expect(appRow(screen, "shop")).toContainText("2 versions");
    await expect(versionRow(screen, "1.1.0")).toContainText("Default");
    await expect(versionRow(screen, "1.0.0")).toContainText("Enabled");
    expect(await served("/shop")).toBe("1.1.0");
  });

  await test.step("3. Set as default moves the address to the first version", async () => {
    await chooseAction(screen, "1.0.0", "Set as default");
    await expect(screen.getByText("shop@1.0.0 is the default version now.")).toBeVisible();
    await expect(versionRow(screen, "1.0.0")).toContainText("Default");
    await expect(versionRow(screen, "1.1.0")).toContainText("Enabled");
    expect(await defaultInApi()).toBe("1.0.0");
    expect(await served("/shop")).toBe("1.0.0");
    expect(await served("/shop@1.1.0")).toBe("1.1.0");
  });

  await test.step("4. The deployments page goes the default back to the second version", async () => {
    // The name of the app in Workers opens its deployments, and the card of
    // the version answering offers the way back to the one it replaced.
    await screen.getByRole("link", "Deployments for shop").tap();
    expect(await address()).toBe("/cpanel/workers/shop/deployments");
    await expect(screen.getByText("Live now")).toBeVisible();
    await screen.getByRole("button", "Go back to 1.1.0").tap();
    const dialog = screen.getByRole("dialog");
    await expect(dialog).toContainText("Go back to 1.1.0?");
    await dialog.getByRole("button", "Go back").tap();
    await expect(screen.getByText("shop@1.1.0 is the default version now.")).toBeVisible();
    expect(await defaultInApi()).toBe("1.1.0");
    expect(await served("/shop")).toBe("1.1.0");
    expect(await served("/shop@1.0.0")).toBe("1.0.0");
  });

  await test.step("5. Overview speaks of the same enabled versions in both places", async () => {
    await screen.getByRole("button", "Overview").tap();
    await expect(screen.getByText("Workers at a glance")).toBeVisible();
    await expect(screen.getByText("Health distribution")).toBeVisible();
    await expect(screen.getByText(/shop@1\.1\.0/).first()).toBeVisible();
    await expect(screen.getByText(/shop@1\.0\.0/).first()).toBeVisible();
  });
});
