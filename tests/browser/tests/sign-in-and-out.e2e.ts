import { expect } from "e2e";

import { CONSOLE_PATH, section, submitToken } from "../lib/console.ts";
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
    await expect(section(screen, "Workers")).toBeVisible();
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
