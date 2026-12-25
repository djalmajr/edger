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
