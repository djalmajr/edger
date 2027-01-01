import { expect } from "e2e";

import { CONSOLE_PATH, section, signIn, submitToken } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";

const test = journey("sign-in-and-out");

test("sign-in-and-out: a wrong credential is refused, the right one enters and signing out ends the session", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const account = screen.getByRole("button", "Account");
  const username = screen.getByLabel("Username");

  await test.step("1. The console asks for a credential", async () => {
    await app.open(edger.url + CONSOLE_PATH);
    await expect(screen.getByText("Admin access")).toBeVisible();
    await expect(username).toBeVisible();
    await expect(account).toHaveCount(0);
  });

  await test.step("2. A wrong token is refused", async () => {
    await submitToken(screen, newSecret());
    await expect(screen.getByText("Invalid token.")).toBeVisible();
    await expect(account).toHaveCount(0);
  });

  await test.step("3. A wrong password is refused", async () => {
    await username.fill("root");
    await screen.getByLabel("Password").fill(newSecret());
    await screen.getByRole("button", "Sign in").first().tap();
    await expect(screen.getByText("Invalid username or password.")).toBeVisible();
    await expect(account).toHaveCount(0);
  });

  await test.step("4. The right password opens the console", async () => {
    await screen.getByLabel("Password").fill(edger.rootPassword);
    await screen.getByRole("button", "Sign in").first().tap();
    await expect(account).toBeVisible();
    await expect(section(screen, "Applications")).toBeVisible();
  });

  const session = await browser.evaluate(() => sessionStorage.getItem("edger.cpanel.apiKey"));

  await test.step("5. A reload keeps the session", async () => {
    await browser.reload();
    await expect(account).toBeVisible();
    expect((await edger.call("/api/admin/workers", { key: session! })).status).toBe(200);
  });

  await test.step("6. Log out returns to the sign-in page", async () => {
    await account.tap();
    await screen.getByRole("menuitem", "Log out").tap();
    await expect(username).toBeVisible();
    await expect(account).toHaveCount(0);
  });

  await test.step("7. A reload does not sign in again, and the server refuses the old session", async () => {
    await browser.reload();
    await expect(username).toBeVisible();
    await expect(account).toHaveCount(0);
    await expect
      .poll(async () => (await edger.call("/api/admin/workers", { key: session! })).status)
      .toBe(401);
  });

  // No server call ends a token, so only the console can forget it.
  await test.step("8. After signing in with a token, Log out forgets it too", async () => {
    await submitToken(screen, edger.rootKey);
    await expect(account).toBeVisible();
    await account.tap();
    await screen.getByRole("menuitem", "Log out").tap();
    await expect(username).toBeVisible();
    await browser.reload();
    await expect(username).toBeVisible();
    await expect(account).toHaveCount(0);
  });
});

for (const [what, path] of [
  ["the session", "**/api/admin/session"],
  ["the list of apps", "**/api/admin/workers"],
] as const) {
  test(`sign-in-and-out: a reload while ${what} cannot be read keeps the session`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    const account = screen.getByRole("button", "Account");
    const alert = screen.getByRole("alert");
    const retry = screen.getByRole("button", "Try again");
    const stored = () => browser.evaluate(() => sessionStorage.getItem("edger.cpanel.apiKey"));
    const release: (() => void)[] = [];
    await browser.clock.install();
    await signIn(app, screen, edger, edger.rootKey);

    try {
      for (const [failure, message, wait] of [
        ["never answers", "No answer from EdgeR after 30 seconds.", 31_000],
        ["answers 500", "store unavailable", 2_000],
        ["is out of reach", "Failed to fetch", 2_000],
      ] as const) {
        await test.step(`9. EdgeR ${failure}: the error, and Try again opens the console`, async () => {
          let asked = 0;
          await browser.route(path, async (route) => {
            asked += 1;
            if (failure === "answers 500") return route.fulfill({ json: { message }, status: 500 });
            if (failure === "never answers") await new Promise<void>((done) => release.push(done));
            await route.abort().catch(() => undefined);
          });
          await browser.reload();
          await expect.poll(() => asked).toBeGreaterThan(0);
          await expect(alert).toHaveCount(0);
          await browser.clock.runFor(wait);
          await expect(alert).toHaveText(message);
          await expect(screen.getByText("The console did not open")).toBeVisible();
          await expect(screen.getByText("Admin access")).toHaveCount(0);
          expect(await stored()).toBe(edger.rootKey);

          await browser.unroute(path);
          await retry.focus();
          await browser.keyboard.press("Enter");
          await expect(account).toBeVisible();
          await expect(alert).toHaveCount(0);
        });
      }

      await test.step("9. The console also opens by itself when EdgeR answers again", async () => {
        await browser.route(path, (route) => route.fulfill({ json: { message: "store unavailable" }, status: 500 }));
        await browser.reload();
        await browser.clock.runFor(2_000);
        await expect(alert).toHaveText("store unavailable");
        await browser.unroute(path);
        await browser.clock.runFor(6_000);
        await expect(account).toBeVisible();
      });

      await test.step("10. A refused credential goes to the sign-in page, with the reason", async () => {
        await browser.route(path, (route) => route.fulfill({ json: { message: "unauthorized" }, status: 401 }));
        await browser.reload();
        await browser.clock.runFor(2_000);
        await expect(screen.getByText("Admin access")).toBeVisible();
        await expect(alert).toHaveText("Sign in again. EdgeR refused your credential.");
        expect(await stored()).toBeNull();
        await browser.unroute(path);
      });
    } finally {
      for (const done of release) done();
    }
  });
}
