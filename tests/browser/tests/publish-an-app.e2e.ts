import { expect } from "e2e";

import { appPackage } from "../lib/apps.ts";
import { appHeader, openApp, section, signIn, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { zip } from "../lib/zip.ts";

const test = journey("publish-an-app");

test("publish-an-app: a valid package answers at its address and a refused one creates nothing", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Deploy an app");
  const choose = dialog.getByRole("button", /Drop a zip package/);
  const deploy = dialog.getByRole("button", "Deploy");
  const names = async () => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return body.workers.map((worker: { name: string }) => worker.name).sort();
  };

  await test.step("1. Deploy app opens the dialog, with nothing to deploy yet", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await section(screen, "Workers").tap();
    await screen.getByRole("button", "Deploy app").tap();
    await expect(dialog).toBeVisible();
    await expect(deploy).toBeDisabled();
  });

  await test.step("2. A package without an entrypoint is refused before it is sent", async () => {
    await choose.setInputFiles({
      buffer: zip({ "notes.txt": "no app here" }),
      mimeType: "application/zip",
      name: "notes.zip",
    });
    await expect(dialog.getByText(/^No supported entrypoint found/)).toBeVisible();
    await expect(deploy).toBeDisabled();
  });

  await test.step("3. A package that EdgeR refuses shows the reason and creates no app", async () => {
    await choose.setInputFiles({
      buffer: zip({ "index.ts": "", "manifest.yaml": 'name: broken\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\nlogPath: sometimes\n' }),
      mimeType: "application/zip",
      name: "broken.zip",
    });
    await expect(dialog.getByText("broken@1.0.0")).toBeVisible();
    await deploy.tap();
    await expect(dialog.getByText(/unknown variant `sometimes`/)).toBeVisible();
    expect(await names()).toEqual(["cpanel", "webide"]);
    expect((await edger.call("/broken")).status).toBe(404);
  });

  await test.step("4. A valid package shows its name and version, and Deploy closes the dialog", async () => {
    await choose.setInputFiles({
      buffer: appPackage("hello", "1.0.0"),
      mimeType: "application/zip",
      name: "hello.zip",
    });
    await expect(dialog.getByText("hello@1.0.0")).toBeVisible();
    await deploy.tap();
    await expect(dialog).toHaveCount(0);
  });

  await test.step("5. The list shows the new app and not the refused one", async () => {
    await expect(appHeader(screen, "hello")).toContainText("1 version");
    await expect(appHeader(screen, "broken")).toHaveCount(0);
    await openApp(screen, "hello");
    await expect(versionRow(screen, "1.0.0")).toContainText("Default");
  });

  await test.step("6. Open URL shows the answer of the app in a new tab", async () => {
    await browser.waitForPopup(() => versionRow(screen, "1.0.0").getByRole("button", "Open URL").tap());
    await expect(browser).toHaveURL(`${edger.url}/hello`);
    await expect(screen.getByText('{"app":"hello","version":"1.0.0"}')).toBeVisible();
    expect(await edger.call("/hello")).toEqual({ body: { app: "hello", version: "1.0.0" }, status: 200 });
    expect(await names()).toEqual(["cpanel", "hello", "webide"]);
  });
});

test("publish-an-app: a package that declares a missing entrypoint file is refused", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Deploy an app");
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Workers").tap();
  await screen.getByRole("button", "Deploy app").tap();
  await dialog.getByRole("button", /Drop a zip package/).setInputFiles({
    buffer: zip({ "manifest.yaml": 'name: hollow\nversion: "1.0.0"\nentrypoint: missing.ts\nkind: fetch\n' }),
    mimeType: "application/zip",
    name: "hollow.zip",
  });
  await dialog.getByText("hollow@1.0.0").waitFor();
  const [{ status }] = await Promise.all([
    browser.waitForResponse("**/api/admin/workers/install"),
    dialog.getByRole("button", "Deploy").tap(),
  ]);

  await edger.stop();
  // Marked only here: a failure of any step above is still a failure.
  test.fail("EdgeR installs the package (201) and the app then answers 500 UDS_ENTRYPOINT_MISSING");
  expect(status).toBe(400);
});
