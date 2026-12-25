import { expect } from "e2e";

import { appPackage, install } from "../lib/apps.ts";
import { appHeader, chooseAction, openApp, section, signIn, submitToken, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";

const test = journey("permissions-by-profile");

test("permissions-by-profile: root, an operator and a key for one app see and do only what they may", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
  await install(edger, "blog", "1.0.0");
  const temporary = newSecret();
  const password = newSecret();
  const account = screen.getByRole("button", "Account");
  const deployButton = screen.getByRole("button", "Deploy app");
  const menu = screen.getByRole("menu");
  const actions = (version: string) => versionRow(screen, version).getByRole("button", "Worker actions");
  const signOut = async () => {
    await account.tap();
    await menu.getByRole("menuitem", "Log out").tap();
    await screen.getByLabel("Username").waitFor();
  };
  /** Status and code of the refusal of one call. */
  const refusal = async (key: string, method: string, path: string, extra: { body?: unknown; zip?: Buffer } = {}) => {
    const { body, status } = await edger.call(path, { ...extra, key, method });
    return { code: body.code, status };
  };
  const forbidden = { code: "FORBIDDEN", status: 403 };
  const versions = async () => {
    const { body } = await edger.call("/api/admin/workers", { key: edger.rootKey });
    return body.workers
      .filter((worker: { origin: string }) => worker.origin === "user")
      .map((worker: { name: string; status: string; version: string }) => `${worker.name}@${worker.version} ${worker.status}`)
      .sort();
  };

  await test.step("1. Root sees every section and every action", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    for (const name of ["Overview", "Workers", "API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toBeVisible();
    }
    await openApp(screen, "shop");
    await expect(deployButton).toBeVisible();
    await actions("1.0.0").tap();
    for (const name of ["Observability", "View logs", "Set as default", "Disable version", "Delete version"]) {
      await expect(menu.getByRole("menuitem", name)).toBeVisible();
    }
    await menu.press("Escape");
    await expect(menu).toHaveCount(0);
  });

  await test.step("2. Root creates an operator that reads apps and turns versions on and off", async () => {
    await section(screen, "Users").tap();
    await screen.getByRole("button", "New user").tap();
    const dialog = screen.getByRole("dialog", "New user");
    await dialog.getByLabel("Username").fill("operator-01");
    await dialog.getByLabel("Password").fill(temporary);
    await expect(dialog.getByRole("checkbox", "workers:read")).toBeChecked();
    await dialog.getByRole("checkbox", "workers:toggle").check();
    await dialog.getByRole("button", "New user").tap();
    await expect(dialog).toHaveCount(0);
    await expect(screen.getByRole("row").filter({ hasText: "operator-01" })).toContainText("Active");
    await signOut();
  });

  await test.step("3. The operator must replace the temporary password before anything else", async () => {
    await screen.getByLabel("Username").fill("operator-01");
    await screen.getByLabel("Password").fill(temporary);
    await screen.getByRole("button", "Sign in").first().tap();
    await expect(screen.getByText("Set a new password")).toBeVisible();
    await expect(account).toHaveCount(0);
    await screen.getByLabel("Current password").fill(temporary);
    await screen.getByLabel("New password").fill(password);
    await screen.getByLabel("Confirm new password").fill(password);
    await screen.getByRole("button", "Change password").tap();
    await expect(account).toBeVisible();
  });

  await test.step("4. The operator sees only the sections and actions it was given", async () => {
    await expect(section(screen, "Overview")).toBeVisible();
    for (const name of ["API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toHaveCount(0);
    }
    await openApp(screen, "shop");
    await expect(deployButton).toHaveCount(0);
    await actions("1.0.0").tap();
    await expect(menu.getByRole("menuitem")).toHaveText(["Disable version"]);
    await menu.press("Escape");
    await expect(menu).toHaveCount(0);
  });

  await test.step("5. The operator disables a version", async () => {
    await chooseAction(screen, "1.0.0", "Disable version");
    await expect(versionRow(screen, "1.0.0")).toContainText("Disabled");
    expect((await edger.call("/shop@1.0.0")).status).toBe(404);
  });

  await test.step("6. The API refuses to the operator what the console hides", async () => {
    const session = (await browser.evaluate(() => sessionStorage.getItem("edger.cpanel.apiKey")))!;
    const before = await versions();
    expect((await edger.call("/api/admin/workers", { key: session })).status).toBe(200);
    expect(
      await refusal(session, "POST", "/api/admin/workers/install", { zip: appPackage("intruder", "1.0.0") }),
    ).toEqual(forbidden);
    expect(await refusal(session, "POST", "/api/admin/workers/shop/promote?version=1.1.0")).toEqual(forbidden);
    expect(await refusal(session, "DELETE", "/api/admin/workers/shop?version=1.0.0")).toEqual(forbidden);
    expect(await refusal(session, "GET", "/api/admin/observability/events?limit=1")).toEqual(forbidden);
    expect(await refusal(session, "GET", "/api/admin/keys")).toEqual(forbidden);
    expect(await refusal(session, "GET", "/api/admin/users")).toEqual(forbidden);
    expect(await versions()).toEqual(before);
    expect(before).toEqual(["blog@1.0.0 loaded", "shop@1.0.0 disabled", "shop@1.1.0 loaded"]);
    await signOut();
  });

  const created = await edger.call("/api/admin/keys", {
    body: {
      name: "shop only",
      namespaces: ["*"],
      permissions: ["workers:read", "workers:toggle", "workers:install"],
      workers: ["shop"],
    },
    key: edger.rootKey,
    method: "POST",
  });
  const key: string = created.body.rawKey;

  await test.step("7. A key for one app sees that app and no other", async () => {
    await submitToken(screen, key);
    await expect(account).toBeVisible();
    await section(screen, "Workers").tap();
    await expect(appHeader(screen, "shop")).toBeVisible();
    for (const name of ["blog", "cpanel", "webide"]) await expect(appHeader(screen, name)).toHaveCount(0);
    for (const name of ["API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toHaveCount(0);
    }
  });

  await test.step("8. The key enables the version of its app", async () => {
    await openApp(screen, "shop");
    await chooseAction(screen, "1.0.0", "Enable version");
    await expect(versionRow(screen, "1.0.0")).toContainText("Enabled");
    expect((await edger.call("/shop@1.0.0")).body).toEqual({ app: "shop", version: "1.0.0" });
  });

  await test.step("9. The API refuses to the key the other apps and the other actions", async () => {
    const listed = await edger.call("/api/admin/workers", { key });
    expect([...new Set(listed.body.workers.map((worker: { name: string }) => worker.name))]).toEqual(["shop"]);
    const before = await versions();
    // Another app gets the answer of an app that does not exist, so the key does not learn about it.
    for (const name of ["blog", "no-such-app"]) {
      expect(await refusal(key, "POST", `/api/admin/workers/${name}/disable?version=1.0.0`)).toEqual({
        code: "NOT_FOUND",
        status: 404,
      });
    }
    expect(
      await refusal(key, "POST", "/api/admin/workers/install", { zip: appPackage("intruder", "1.0.0") }),
    ).toEqual(forbidden);
    expect(await refusal(key, "POST", "/api/admin/workers/shop/promote?version=1.0.0")).toEqual(forbidden);
    expect(await refusal(key, "GET", "/api/admin/keys")).toEqual(forbidden);
    expect(await versions()).toEqual(before);
    expect(before).toEqual(["blog@1.0.0 loaded", "shop@1.0.0 loaded", "shop@1.1.0 loaded"]);
    expect((await edger.call("/blog")).body).toEqual({ app: "blog", version: "1.0.0" });
  });
});
