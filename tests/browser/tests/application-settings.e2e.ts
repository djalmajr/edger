import { expect } from "e2e";

import { openApp, signIn } from "../lib/console.ts";
import { type Runtime, journey } from "../lib/journey.ts";
import { zip } from "../lib/zip.ts";

const test = journey("application-settings");

// The app of the journey: two versions, the older one on the air, and one
// task in the manifest, so the three cards of the Settings screen all have something to
// say. Routing features stay off: the tab is open with the read alone.
async function installShop(edger: Runtime, version: string) {
  const { status } = await edger.call("/api/admin/workers/install", {
    key: edger.rootKey,
    method: "POST",
    zip: zip({
      "index.ts": `export default () => Response.json({ version: "${version}" });\n`,
      "manifest.yaml":
        `name: shop\nversion: "${version}"\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nsecrets: [API_KEY]\ncron:\n  - path: /tick\n    schedule: "@every 1m"\n`,
    }),
  });
  expect(status).toBe(201);
}

test("application-settings: the General card, the tasks of the manifest, and the two actions that end an app", async ({
  app,
  edger,
  screen,
}) => {
  await installShop(edger, "1.0.0");
  await installShop(edger, "1.1.0");
  const asRoot = { key: edger.rootKey, method: "POST" };
  await edger.call("/api/admin/workers/shop/promote?version=1.0.0", asRoot);
  const secrets = async () =>
    (await edger.call("/api/admin/workers/shop/secrets", { key: edger.rootKey })).body.length;
  await edger.call("/api/admin/workers/shop/secrets/API_KEY", {
    body: { value: "a-value-of-the-shop" },
    key: edger.rootKey,
    method: "PUT",
  });
  expect(await secrets()).toBe(1);
  const dialog = screen.getByRole("dialog");
  // The scheduler reconciles every 5 s; the card reads again on its own
  // every 10 s. The journey decides WHEN the screen reads again: it waits
  // for the scheduler to say what it must say, then presses Refresh.
  const schedulerHas = async (active: boolean) => {
    for (let left = 80; left > 0; left -= 1) {
      const { body } = await edger.call("/api/admin/cron/jobs", { key: edger.rootKey });
      const has = (body.jobs ?? []).some(
        (job: { state: string; worker: string }) => job.worker === "shop" && job.state === "active",
      );
      if (has === active) {
        await screen.getByRole("button", "Refresh").tap();
        return;
      }
      await new Promise((done) => setTimeout(done, 250));
    }
    throw new Error(`the scheduler never ${active ? "started" : "stopped"} the task`);
  };

  await test.step("1. The Settings tab is there with the routing features off", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await screen.getByRole("tab", "Settings").tap();
    await expect(screen.getByText("General")).toBeVisible();
    await expect(screen.getByText("Scheduled tasks")).toBeVisible();
    await expect(screen.getByText("Danger zone")).toBeVisible();
    // With both routing features off, the routing card is not drawn: the
    // tab itself never depended on them (EDG-221).
    await expect(screen.getByText("Routing policy")).toHaveCount(0);
  });

  await test.step("2. General shows the address and the limits the server sent", async () => {
    // The address is the one of the version answering the visits.
    await expect(screen.getByText(`${new URL(edger.url).host}/shop`)).toBeVisible();
    // What the installation gives the app, from the server: memory of the
    // process and the visit time, this one said in words.
    await expect(screen.getByText("Memory per process")).toBeVisible();
    // The default of the server, because neither the manifest nor the environment says.
    await expect(screen.getByText(/^Versions kept/)).toBeVisible();
    await expect(screen.getByText("5", { exact: true })).toBeVisible();
    await expect(screen.getByText(/MB/)).toBeVisible();
    await expect(screen.getByText("Max visit time")).toBeVisible();
    await expect(screen.getByText(/second/)).toBeVisible();
  });

  await test.step("3. Scheduled tasks says the manifest schedule in words", async () => {
    await schedulerHas(true);
    await expect(screen.getByText("Every 1 minute")).toBeVisible();
    await expect(screen.getByText("/tick")).toBeVisible();
    await expect(screen.getByText(/^Next:/)).toBeVisible();
  });

  await test.step("4. Take off the air stops the app and drains the task", async () => {
    await screen.getByRole("button", "Take off the air").tap();
    await expect(dialog).toHaveAccessibleName("Take shop off the air?");
    await dialog.getByRole("button", "Take off the air").tap();
    await expect(dialog).toHaveCount(0);
    expect((await edger.call("/shop")).status).toBe(404);
    await expect(screen.getByRole("button", "Put on the air")).toBeVisible();
    // The scheduled work follows the app off the air.
    await schedulerHas(false);
    await expect(screen.getByText("/tick")).toHaveCount(0);
  });

  await test.step("5. Put back on the air names the version the history points to", async () => {
    await screen.getByRole("button", "Put on the air").tap();
    await expect(dialog).toHaveAccessibleName("Put shop on the air?");
    await expect(dialog).toContainText("Version 1.0.0 answers the visits again.");
    await dialog.getByRole("button", "Put on the air").tap();
    await expect(dialog).toHaveCount(0);
    expect((await edger.call("/shop")).body).toEqual({ version: "1.0.0" });
    await schedulerHas(true);
    await expect(screen.getByText("Every 1 minute")).toBeVisible();
  });

  await test.step("6. Delete asks for the name and removes the app", async () => {
    await screen.getByRole("button", "Delete").tap();
    await expect(dialog).toHaveAccessibleName("Delete shop?");
    await expect(dialog).toContainText("The copies of the data stay on the server.");
    const confirm = dialog.getByRole("button", "Delete application");
    await expect(confirm).toBeDisabled();
    const name = dialog.getByLabel("Type shop to confirm");
    await name.fill("shops");
    await expect(confirm).toBeDisabled();
    await name.fill("shop");
    await confirm.tap();
    await expect(dialog).toHaveCount(0);
    await expect(screen.getByText("shop was deleted.")).toBeVisible();
    await expect(screen.getByRole("link", "Deployments for shop")).toHaveCount(0);
    expect((await edger.call("/shop")).status).toBe(404);
    // Whoever installs the same name later does not find the old secret.
    await installShop(edger, "1.0.0");
    expect(await secrets()).toBe(0);
  });
});
