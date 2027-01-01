import { expect } from "e2e";

import { appPackage } from "../lib/apps.ts";
import { appRow, chooseAction, openApp, section, signIn } from "../lib/console.ts";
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
  const result = screen.getByRole("dialog", "App deployed");
  const choose = dialog.getByRole("button", /Drop a zip package/);
  const deploy = dialog.getByRole("button", "Deploy");
  const names = async () => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return body.workers.map((worker: { name: string }) => worker.name).sort();
  };

  await test.step("1. Deploy app opens the dialog, with nothing to deploy yet", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await section(screen, "Applications").tap();
    await screen.getByRole("button", "Deploy app").tap();
    await expect(dialog).toBeVisible();
    await expect(deploy).toBeDisabled();
  });

  await test.step("2. A package without an entrypoint is refused by the check, with Deploy disabled", async () => {
    await choose.setInputFiles({
      buffer: zip({ "notes.txt": "no app here" }),
      mimeType: "application/zip",
      name: "notes.zip",
    });
    await expect(dialog.getByText(/package has no entrypoint/)).toBeVisible();
    await expect(dialog.getByText("notes.zip")).toBeVisible();
    await expect(deploy).toBeDisabled();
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
    await expect(deploy).toBeDisabled();
    expect(await names()).toEqual(["cpanel", "webide"]);
    expect((await edger.call("/broken")).status).toBe(404);
  });

  await test.step("4. A valid package shows its name and version, and Deploy shows what the server did", async () => {
    await choose.setInputFiles({
      buffer: appPackage("hello", "1.0.0"),
      mimeType: "application/zip",
      name: "hello.zip",
    });
    await expect(dialog.getByText("hello@1.0.0")).toBeVisible();
    await deploy.tap();
    await expect(result).toContainText("hello@1.0.0");
    await expect(result).toContainText(/Release command\s*Not configured/);
    await expect(result).toContainText(/Health check\s*Not configured/);
    await expect(result).toContainText(/Activation\s*Active/);
    await expect(result).toContainText(/Default version\s*1\.0\.0/);
    await expect(result).toContainText(`${edger.url}/hello`);
  });

  await test.step("5. See deployments opens the page of the new app, and not of the refused one", async () => {
    await result.getByRole("button", "See deployments").tap();
    await expect(result).toHaveCount(0);
    await expect(screen.getByText("Live now")).toBeVisible();
    await expect(screen.getByText("1.0.0")).toBeVisible();
    // The refused package left no app in the list.
    await section(screen, "Applications").tap();
    await expect(appRow(screen, "broken")).toHaveCount(0);
    await openApp(screen, "hello");
  });

  await test.step("6. Open this version shows the answer of the app in a new tab", async () => {
    await browser.waitForPopup(() => chooseAction(screen, "1.0.0", "Open this version"));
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
  await section(screen, "Applications").tap();
  await screen.getByRole("button", "Deploy app").tap();
  await dialog.getByRole("button", /Drop a zip package/).setInputFiles({
    buffer: zip({ "manifest.yaml": 'name: hollow\nversion: "1.0.0"\nentrypoint: missing.ts\nkind: fetch\n' }),
    mimeType: "application/zip",
    name: "hollow.zip",
  });
  await expect(dialog.getByText(/package is missing the file declared in entrypoint: "missing\.ts"/)).toBeVisible();
  await expect(dialog.getByRole("button", "Deploy")).toBeDisabled();
  expect((await edger.call("/hollow")).status).toBe(404);
});
