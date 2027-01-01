import { expect } from "e2e";

import { appPackage, install } from "../lib/apps.ts";
import { appLink, chooseAction, openActions, openApp, section, signIn, submitToken, versionRow } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";
import { zip } from "../lib/zip.ts";

const test = journey("permissions-by-profile");

// (EDG-221) The console names each permission with its text and the code
// after it; the refusal message carries the same words the screen shows.
const NAMES: Record<string, string> = {
  "observability:read": "View metrics and logs",
  "files:read": "View application files",
  "keys:manage": "Manage API keys",
};

test("permissions-by-profile: root, an operator and a key for one app see and do only what they may", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "shop", "1.1.0");
  await install(edger, "blog", "1.0.0");
  const password = newSecret();
  // EDG-221: EdgeR generates the temporary password; the test reads it from
  // the one-time reveal dialog in step 2.
  let temporary = "";
  const account = screen.getByRole("button", "Account");
  const publishButton = screen.getByRole("button", "Publish app");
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
    for (const name of ["Overview", "Applications", "API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toBeVisible();
    }
    await section(screen, "Applications").tap();
    await expect(publishButton).toBeVisible();
    // EDG-221: the page of the app carries Open and Publish in its header.
    await openApp(screen, "shop");
    await expect(screen.getByRole("button", "Publish")).toBeVisible();
    await expect(screen.getByRole("button", "Open")).toBeVisible();
    await actions("1.0.0").tap();
    for (const name of ["Open this version", "Observability", "View logs", "Disable version", "Delete version"]) {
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
    await expect(dialog.getByRole("checkbox", "View")).toBeChecked();
    await dialog.getByRole("checkbox", "Enable and disable").check();
    // EDG-221: the form has no password field.
    await expect(dialog.getByLabel("Password")).toHaveCount(0);
    await dialog.getByRole("button", "New user").tap();
    await expect(dialog).toHaveCount(0);
    // EdgeR shows the generated password once, in a dialog of its own: read
    // it here and close it, for nothing will show it again.
    const revealed = screen.getByRole("dialog", "Temporary password of operator-01");
    await expect(revealed).toBeVisible();
    temporary =
      (await revealed
        .getByText(/^[A-Za-z0-9]{5}-[A-Za-z0-9]{5}-[A-Za-z0-9]{5}$/)
        .textContent()) ?? "";
    expect(temporary).not.toBe("");
    await revealed.getByRole("button", "Done").tap();
    await expect(revealed).toHaveCount(0);
    await expect(screen.getByRole("row").filter({ hasText: "operator-01" })).toContainText("Active");
    // EDG-227: the root row keeps its four actions, disabled, each saying
    // the true reason — never an empty cell.
    const rootRow = screen.getByRole("row").filter({ hasText: "root" });
    for (const name of ["Edit", "Disable", "Reset password", "Delete"]) {
      await expect(rootRow.getByRole("button", name)).toBeDisabled();
    }
    await expect(rootRow).toContainText(
      "The root account cannot be changed here.",
    );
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

  await test.step("4. The Overview of the operator has what it may read, and no error", async () => {
    await section(screen, "Overview").tap();
    await expect(screen.getByRole("group", "Apps")).toBeVisible();
    await expect(screen.getByRole("group", "Worker versions")).toBeVisible();
    await expect(screen.getByText("Access context")).toBeVisible();
    // Two more reads of the list are two rounds of the interval: nothing refused appears later.
    const reads = await browser.evaluate(async () => {
      performance.clearResourceTimings();
      const paths = () => performance.getEntriesByType("resource").map((entry) => new URL(entry.name).pathname);
      const deadline = Date.now() + 14_000;
      while (paths().filter((path) => path === "/api/admin/workers").length < 2 && Date.now() < deadline)
        await new Promise((done) => setTimeout(done, 200));
      return {
        list: paths().filter((path) => path === "/api/admin/workers").length,
        refused: paths().filter((path) => /^\/api\/admin\/observability\/|^\/metrics/.test(path)),
      };
    });
    expect(reads).toEqual({ list: 2, refused: [] });
    await expect(screen.getByRole("alert")).toHaveCount(0);
    for (const label of ["Requests · 5 min", "Processes"]) {
      await expect(screen.getByRole("group", label)).toHaveCount(0);
    }
    for (const title of ["Runtime capacity", "Health distribution", "Recent activity", "No data"]) {
      await expect(screen.getByText(title)).toHaveCount(0);
    }
    await expect(screen.getByRole("table").getByRole("columnheader")).toHaveText(["Worker"]);

    // Needs attention: only when there is something, and only what workers:read gives.
    const disabled = screen.getByRole("button", /^blog@1\.0\.0/);
    const failed = screen.getByRole("button", /^broken\b/);
    await expect(screen.getByText("Needs attention")).toHaveCount(0);
    const root = async (method: string, path: string, body?: Buffer) =>
      (await edger.call(`/api/admin/workers/${path}`, { key: edger.rootKey, method, zip: body })).status;
    // An app that does not start: EdgeR records the error. A 500 of the app itself is not one.
    const broken = zip({
      "index.ts": 'throw new Error("planned failure");',
      "manifest.yaml": 'name: broken\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\n',
    });
    expect(await root("POST", "install", broken)).toBe(201);
    expect((await edger.call("/broken")).status).toBeGreaterThanOrEqual(500);
    expect(await root("POST", "blog/disable?version=1.0.0")).toBe(200);
    const { body } = await edger.call("/api/admin/workers/error-summary", { key: edger.rootKey });
    await expect(disabled).toContainText("Version is not routable");
    await expect(failed).toContainText(`1 recent error · ${body.summary.broken.latest.code}`);
    await expect(screen.getByText("Routing and recent errors.")).toBeVisible();
    await failed.tap();
    await expect(screen.getByLabel("Search applications")).toBeVisible();
    await section(screen, "Overview").tap();
    expect(await root("POST", "blog/enable?version=1.0.0")).toBe(200);
    await expect(disabled).toHaveCount(0);
    await expect(failed).toBeVisible();
    await expect(screen.getByRole("alert")).toHaveCount(0);
    expect(await root("DELETE", "broken?version=1.0.0")).toBe(200);
  });

  await test.step("5. The operator sees only the sections and actions it was given", async () => {
    await expect(section(screen, "Overview")).toBeVisible();
    for (const name of ["API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toHaveCount(0);
    }
    await section(screen, "Applications").tap();
    await expect(publishButton).toHaveCount(0);
    await openApp(screen, "shop");
    await expect(screen.getByText("Live now")).toBeVisible();
    await actions("1.0.0").tap();
    await expect(menu.getByRole("menuitem")).toHaveText(["Open this version", "Disable version"]);
    await menu.press("Escape");
    await expect(menu).toHaveCount(0);
  });

  await test.step("6. The operator disables a version", async () => {
    await chooseAction(screen, "1.0.0", "Disable version");
    await openActions(screen, "1.0.0");
    await expect(menu.getByRole("menuitem", "Enable version")).toBeVisible();
    await menu.press("Escape");
    expect((await edger.call("/shop@1.0.0")).status).toBe(404);
  });

  await test.step("7. The API refuses to the operator what the console hides", async () => {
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

  await test.step("8. A key for one app sees that app and no other", async () => {
    await submitToken(screen, key);
    await expect(account).toBeVisible();
    await section(screen, "Applications").tap();
    await expect(appLink(screen, "shop")).toBeVisible();
    for (const name of ["blog", "cpanel", "webide"]) await expect(appLink(screen, name)).toHaveCount(0);
    for (const name of ["API Keys", "Users", "Observability", "Active sessions", "Settings"]) {
      await expect(section(screen, name)).toHaveCount(0);
    }
  });

  await test.step("9. The key enables the version of its app", async () => {
    await openApp(screen, "shop");
    await chooseAction(screen, "1.0.0", "Enable version");
    await openActions(screen, "1.0.0");
    await expect(menu.getByRole("menuitem", "Disable version")).toBeVisible();
    await menu.press("Escape");
    expect((await edger.call("/shop@1.0.0")).body).toEqual({ app: "shop", version: "1.0.0" });
  });

  await test.step("10. The API refuses to the key the other apps and the other actions", async () => {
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

  await test.step("11. A screen opened by its address says which permission is missing, and asks for nothing", async () => {
    const DATA = /^\/api\/admin\/(observability|keys|workers\/shop\/files)/;
    let asked: string[] = [];
    await browser.route(/\/api\/admin\//, async (route) => {
      asked.push(new URL(route.request.url).pathname);
      await route.continue();
    });
    await browser.clock.install();
    for (const [path, permission] of [
      ["observability", "observability:read"],
      ["observability/logs", "observability:read"],
      ["keys", "keys:manage"],
      ["workers/shop/1.0.0/observability", "observability:read"],
      ["workers/shop/1.0.0/logs", "observability:read"],
      ["workers/shop/1.0.0/files", "files:read"],
    ]) {
      asked = [];
      await app.open(`${edger.url}/cpanel/${path}`);
      await expect(
        screen.getByText(
          `This account does not have the "${NAMES[permission as string]}" (${permission}) permission. An administrator can grant it.`,
        ),
      ).toBeVisible();
      await expect(screen.getByRole("tab")).toHaveCount(0);
      await expect(screen.getByRole("alert")).toHaveCount(0);
      await expect(screen.getByText("No data")).toHaveCount(0);
      // Another round of the interval: a screen that asks for its data would do it again.
      await browser.clock.runFor(6_000);
      await expect.poll(() => asked.filter((path) => path === "/api/admin/workers").length).toBeGreaterThanOrEqual(2);
      expect(asked.filter((path) => DATA.test(path))).toEqual([]);
    }
  });
});

test("permissions-by-profile: without workers:read the console opens, and says what is missing", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const { body, status } = await edger.call("/api/admin/keys", {
    body: { name: "reader", namespaces: ["*"], permissions: ["observability:read"], workers: ["*"] },
    key: edger.rootKey,
    method: "POST",
  });
  expect(status).toBe(201);
  const asked: string[] = [];
  await browser.route(/\/api\/admin\//, async (route) => {
    asked.push(new URL(route.request.url).pathname);
    await route.continue();
  });

  await test.step("15. The console opens, and only Overview says that workers:read is missing", async () => {
    await signIn(app, screen, edger, body.rawKey);
    const missing = screen.getByText(
      'This account does not have the "View applications" (workers:read) permission. An administrator can grant it.',
    );
    await expect(missing).toBeVisible();
    await expect(section(screen, "Applications")).toHaveCount(0);
    await section(screen, "Observability").tap();
    await expect(screen.getByRole("group", "P95 latency")).toBeVisible();
    await expect(missing).toHaveCount(0);
    await expect(screen.getByRole("alert")).toHaveCount(0);
    expect(asked.filter((path) => path.startsWith("/api/admin/workers"))).toEqual([]);
  });
});

test("permissions-by-profile: an empty or wrong scope is refused, and is never access to everything", async ({
  app,
  edger,
  screen,
}) => {
  const list = async (what: "keys" | "users") =>
    (await edger.call(`/api/admin/${what}`, { key: edger.rootKey })).body[what] as Array<Record<string, unknown>>;
  await signIn(app, screen, edger, edger.rootKey);

  await test.step("16. A new key needs its namespaces and workers", async () => {
    await section(screen, "API Keys").tap();
    await screen.getByRole("button", "New key").tap();
    const dialog = screen.getByRole("dialog");
    const create = dialog.getByRole("button", "Create");
    await dialog.getByLabel("Name").fill("deployer");
    await expect(create).toBeEnabled();
    await dialog.getByLabel("Workers (CSV, suffix glob)").fill("");
    await expect(dialog.getByRole("alert")).toHaveText(
      "Enter at least one worker. To give access to all of them, write *.",
    );
    await expect(create).toBeDisabled();
    await dialog.getByLabel("Workers (CSV, suffix glob)").fill("shop@1.0.0");
    await expect(dialog.getByRole("alert")).toHaveText(
      "shop@1.0.0 matches no app name. Use the name, its start followed by *, or only * for all.",
    );
    await expect(create).toBeDisabled();
    await dialog.getByRole("button", "Cancel").tap();
    expect(await list("keys")).toEqual([]);
  });

  await test.step("16. A user keeps the scope that it had when the field is cleared", async () => {
    const { status } = await edger.call("/api/admin/users", {
      body: {
        namespaces: ["*"],
        password: newSecret(),
        permissions: ["workers:read"],
        username: "operator-01",
        workers: ["shop"],
      },
      key: edger.rootKey,
      method: "POST",
    });
    expect(status).toBe(201);
    await section(screen, "Users").tap();
    await screen.getByRole("row").filter({ hasText: "operator-01" }).getByRole("button", "Edit").tap();
    const dialog = screen.getByRole("dialog");
    await dialog.getByLabel("Workers (CSV, suffix glob)").fill("");
    await expect(dialog.getByRole("alert")).toHaveText(
      "Enter at least one worker. To give access to all of them, write *.",
    );
    await expect(dialog.getByRole("button", "Save")).toBeDisabled();
    await dialog.getByRole("button", "Cancel").tap();
    expect((await list("users")).find((user) => user.username === "operator-01")?.workers).toEqual(["shop"]);
  });
});

test("permissions-by-profile: an account that sees no app is told so, and not to look at the filters", async ({
  app,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  const { body, status } = await edger.call("/api/admin/keys", {
    body: { name: "acme", namespaces: ["@acme"], permissions: ["workers:read"], workers: ["*"] },
    key: edger.rootKey,
    method: "POST",
  });
  expect(status).toBe(201);

  await test.step("17. Applications says that the account sees no app", async () => {
    await signIn(app, screen, edger, body.rawKey);
    await section(screen, "Applications").tap();
    await expect(
      screen.getByText("This account sees no app: there is none in its namespaces and workers."),
    ).toBeVisible();
    await expect(screen.getByText("No application matches the search.")).toHaveCount(0);
  });
});

test("permissions-by-profile: API Keys, Users and Settings keep their data when a new read fails", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const alert = screen.getByRole("alert");
  const outdated = alert.filter({ hasText: /^Outdated data\. Last update: / });
  const tryAgain = screen.getByRole("button", "Try again");
  const key = { name: "deployer", namespaces: ["*"], permissions: ["workers:read"], workers: ["*"] };
  const user = {
    namespaces: ["*"],
    password: newSecret(),
    permissions: ["workers:read"],
    username: "operator-01",
    workers: ["*"],
  };
  for (const [path, body] of [["keys", key], ["users", user]] as const) {
    const { status } = await edger.call(`/api/admin/${path}`, { body, key: edger.rootKey, method: "POST" });
    expect(status).toBe(201);
  }
  await signIn(app, screen, edger, edger.rootKey);

  for (const [name, path, data, error] of [
    ["API Keys", "keys", "deployer", "Could not load API keys."],
    ["Users", "users", "operator-01", "store unavailable"],
    ["Settings", "settings", "Runtime version", "The settings could not be read."],
  ] as const) {
    await test.step(`12. ${name} says why it is empty, and later keeps what it has`, async () => {
      const route = `**/api/admin/${path}`;
      const shown = screen.getByText(data, { exact: true });
      const failing = () =>
        browser.route(route, (call) => call.fulfill({ json: { message: "store unavailable" }, status: 500 }));
      await failing();
      await section(screen, name).tap();
      await expect(alert).toHaveText(error);
      await expect(shown).toHaveCount(0);
      await browser.unroute(route);
      await tryAgain.tap();
      await expect(shown).toBeVisible();
      await expect(alert).toHaveCount(0);

      await failing();
      await screen.getByRole("button", "Refresh").first().tap();
      await expect(outdated).toHaveCount(1);
      await expect(alert).toHaveCount(1);
      await expect(shown).toBeVisible();
      await browser.unroute(route);
      await tryAgain.tap();
      await expect(alert).toHaveCount(0);
      await expect(tryAgain).toHaveCount(0);
      await expect(shown).toBeVisible();
      await expect(screen.getByRole("button", "Account")).toBeVisible();
    });
  }
});

test("permissions-by-profile: a key that was not deleted says whether it still works", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const created = await edger.call("/api/admin/keys", {
    body: { name: "deployer", namespaces: ["*"], permissions: ["workers:read"], workers: ["*"] },
    key: edger.rootKey,
    method: "POST",
  });
  const { id } = created.body.key;
  const works = async () => (await edger.call("/api/admin/workers", { key: created.body.rawKey })).status === 200;
  const dialog = screen.getByRole("dialog", "Delete key");
  const confirm = dialog.getByRole("button", "Delete");
  const alert = dialog.getByRole("alert");
  const focused = () => browser.evaluate(() => document.activeElement?.getAttribute("role") ?? "");
  const REVOKE = `**/api/admin/keys/${id}/revoke`;
  const DELETE = `**/api/admin/keys/${id}`;
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  const failure = { json: { message: "store unavailable" }, status: 500 };
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "API Keys").tap();

  await test.step("13. The confirmation waits for the answer, and says that the key still works", async () => {
    await browser.route(REVOKE, async (route) => {
      await released;
      await route.fulfill(failure);
    });
    await screen.getByRole("button", "Delete deployer").tap();
    await confirm.tap();
    await expect(dialog.getByRole("button", "Deleting…")).toBeDisabled();
    await browser.keyboard.press("Escape");
    await dialog.getByRole("button", "Close").tap();
    await expect(dialog).toBeVisible();
    release();
    await expect(alert).toHaveText("The key “deployer” still works: it was not deleted. Reason: store unavailable");
    await expect.poll(focused).toBe("alert");
    expect(await works()).toBe(true);
    await browser.unroute(REVOKE);
  });

  await test.step("13. A key that was only revoked no longer works", async () => {
    await browser.route(DELETE, (route) => route.fulfill(failure));
    await confirm.tap();
    await expect(alert).toHaveText(
      "The key “deployer” no longer works, but it is still in the list. Reason: store unavailable",
    );
    expect(await works()).toBe(false);
    await browser.unroute(DELETE);
  });

  await test.step("13. The next try deletes it", async () => {
    await confirm.tap();
    await expect(dialog).toHaveCount(0);
    await expect(screen.getByText("deployer")).toHaveCount(0);
  });
});

test("permissions-by-profile: the secret of a key is rotated without a stop", async ({ app, edger, screen }) => {
  const created = await edger.call("/api/admin/keys", {
    body: { name: "deployer", namespaces: ["*"], permissions: ["workers:read"], workers: ["*"] },
    key: edger.rootKey,
    method: "POST",
  });
  const works = async (key: string) => (await edger.call("/api/admin/workers", { key })).status === 200;
  const dialog = screen.getByRole("dialog", "Rotate the secret of the key");
  const revealed = screen.getByRole("dialog", "Secret of the key");
  const previous = screen.getByText(/^Previous secret until /);
  const rotate = async (time: string) => {
    await screen.getByRole("button", "Rotate the secret of deployer").tap();
    await dialog.getByRole("button", time).tap();
    await dialog.getByRole("button", "Rotate secret").tap();
    await expect(dialog).toHaveCount(0);
    const secret = (await revealed.getByText(/^egk_/).textContent()) ?? "";
    await revealed.getByRole("button", "Done").tap();
    await expect(screen.getByText(secret)).toHaveCount(0);
    return secret;
  };
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "API Keys").tap();

  await test.step("18. Both secrets work during the time chosen", async () => {
    const second = await rotate("7 days");
    await expect(previous).toBeVisible();
    expect([await works(created.body.rawKey), await works(second)]).toEqual([true, true]);

    const third = await rotate("No time: it ends now");
    await expect(previous).toHaveCount(0);
    expect([await works(created.body.rawKey), await works(second), await works(third)]).toEqual([false, false, true]);
  });
});

test("permissions-by-profile: the rows per page of a list are chosen with the keyboard", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  // The footer of a table only lives while the result is bigger than the
  // smallest size on offer (15): fill the list past that line through the
  // API, so the choice is chosen on a table that really paginates
  // (EDG-225, review F1).
  for (let index = 1; index <= 16; index += 1) {
    const { status } = await edger.call("/api/admin/users", {
      body: {
        namespaces: ["*"],
        password: newSecret(),
        permissions: ["workers:read"],
        username: `filler-${String(index).padStart(2, "0")}`,
        workers: ["*"],
      },
      key: edger.rootKey,
      method: "POST",
    });
    expect(status).toBe(201);
  }
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Users").tap();
  const size = screen.getByRole("combobox", "Rows per page");
  const options = screen.getByRole("listbox").getByRole("option");
  const chosen = () =>
    browser.evaluate(() => document.querySelector('[role="option"][aria-selected="true"]')?.textContent ?? "");
  await expect(size).toHaveText("15");

  await test.step("1. The arrows move from the chosen option and Enter takes another one", async () => {
    await size.press("Enter");
    await expect(options).toHaveCount(3);
    await expect.poll(chosen).toBe("15");
    await browser.keyboard.press("ArrowDown");
    await browser.keyboard.press("Enter");
    await expect(options).toHaveCount(0);
    await expect(size).toHaveText("30");
  });

  await test.step("2. The list opens again at the chosen option, and Escape changes nothing", async () => {
    await size.press("Enter");
    await expect(options).toHaveCount(3);
    await expect.poll(chosen).toBe("30");
    await browser.keyboard.press("ArrowDown");
    await browser.keyboard.press("Escape");
    await expect(options).toHaveCount(0);
    await expect(size).toHaveText("30");
  });
});
