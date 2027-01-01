import { expect } from "e2e";

import { appPackage, install } from "../lib/apps.ts";
import { openApp, section, signIn, versionRow } from "../lib/console.ts";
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
    await expect(screen.getByText("Live now")).toBeVisible();
    await expect(screen.getByText("1.0.0")).toBeVisible();
    expect(await served("/shop")).toBe("1.0.0");
  });

  await test.step("2. The second version becomes the default when it is published", async () => {
    await section(screen, "Applications").tap();
    await screen.getByRole("button", "Publish app").tap();
    const dialog = screen.getByRole("dialog", "Publish a version");
    await dialog.getByRole("button", "Choose file").setInputFiles({
      buffer: appPackage("shop", "1.1.0"),
      mimeType: "application/zip",
      name: "shop.zip",
    });
    await dialog.getByRole("button", "Publish").tap();
    const live = screen.getByRole("dialog", "1.1.0 is live");
    await expect(live.getByText("1.0.0 stays, to go back to")).toBeVisible();
    await live.getByRole("button", "Close").first().tap();
    await expect(live).toHaveCount(0);
    expect(await address()).toBe("/cpanel/workers/shop/deployments");
    await expect(screen.getByText("1.1.0")).toBeVisible();
    await expect(versionRow(screen, "1.0.0")).toContainText("Go back to this one");
    expect(await served("/shop")).toBe("1.1.0");
  });

  await test.step("3. The way back moves the address to the first version", async () => {
    await versionRow(screen, "1.0.0").getByRole("button", "Go back to this one").tap();
    const dialog = screen.getByRole("dialog");
    await expect(dialog).toContainText("Go back to 1.0.0?");
    await dialog.getByRole("button", "Go back").tap();
    await expect(screen.getByText("shop@1.0.0 is the default version now.")).toBeVisible();
    expect(await defaultInApi()).toBe("1.0.0");
    expect(await served("/shop")).toBe("1.0.0");
    expect(await served("/shop@1.1.0")).toBe("1.1.0");
  });

  await test.step("4. The deployments page goes the default back to the second version", async () => {
    // The card of the version answering offers the way back to the one it
    // replaced (EDG-221).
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
