import { expect } from "e2e";

import { openApp, signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";
import { zip } from "../lib/zip.ts";

const test = journey("variables-and-secrets");

test("variables-and-secrets: the app gets each change, and no secret is on the screen", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const [first, second] = [newSecret(), newSecret()];
  const { body, status } = await edger.call("/api/admin/workers/install", {
    key: edger.rootKey,
    method: "POST",
    zip: zip({
      ".env": "REGION=south # where it runs\n",
      "index.ts":
        'const get = (name) => Deno.env.get(name) ?? null;\nexport default () => Response.json({ greeting: get("GREETING"), key: get("API_KEY"), region: get("REGION") });\n',
      "manifest.yaml":
        'name: shop\nversion: "1.0.0"\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nenv:\n  GREETING: hello\nsecrets: [API_KEY]\n',
    }),
  });
  expect([status, body.env.imported]).toEqual([201, ["REGION"]]);
  const served = async () => (await edger.call("/shop")).body;
  const dialog = screen.getByRole("dialog");
  const row = (name: string) => screen.getByRole("row").filter({ hasText: name });
  const value = () => dialog.getByLabel("Value");
  // (EDG-221) Apply now starts off: every journey that wants the value now
  // checks it, so the off state is proven once and never by accident.
  const save = async (label: string) => {
    await expect(dialog.getByLabel(/^Apply now/)).not.toBeChecked();
    await expect(dialog.getByText(/restart after they finish/)).toBeVisible();
    await dialog.getByLabel(/^Apply now/).check();
    await dialog.getByRole("button", label).tap();
    await expect(dialog).toHaveCount(0);
  };

  await test.step("1. The app's Data tab opens with the Variables card", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    // (EDG-221) The Data card itself needs workerd; on Deno the answer is
    // 503 and the whole card is absent. The two readable cards are there.
    await screen.getByRole("tab", "Data and secrets").tap();
    await expect(
      screen.getByText("What this app keeps on this installation."),
    ).toHaveCount(0);
    await expect(
      screen.getByText("Of 1.0.0, the one that answers the visits."),
    ).toBeVisible();
    await expect(row("GREETING")).toContainText("Manifest");
    await expect(row("GREETING")).toContainText("hello");
    await expect(row("REGION")).toContainText("File .env");
    // EDG-227: the undo icon stays on the rows that came from the package,
    // disabled, with the reason in the row.
    for (const name of ["GREETING", "REGION"]) {
      await expect(
        row(name).getByRole("button", `Go back to the value of the package for ${name}`),
      ).toBeDisabled();
      await expect(row(name)).toContainText(
        "The value in use is already the package's: there is nothing to undo.",
      );
    }
    await expect(screen.getByText("This app has no secrets.")).toBeVisible();
    expect(await served()).toEqual({ greeting: "hello", key: null, region: "south" });
  });

  await test.step("2. A changed variable reaches the app at once", async () => {
    await screen.getByRole("button", "Change GREETING").tap();
    await value().fill("good morning");
    await save("Save");
    await expect(screen.getByText(/takes effect from the next visits/)).toBeVisible();
    await expect(row("GREETING")).toContainText("Set here");
    expect((await served()).greeting).toBe("good morning");
  });

  await test.step("3. The value of the package comes back", async () => {
    await screen.getByRole("button", "Go back to the value of the package for GREETING").tap();
    await dialog.getByRole("button", "Use the value of the package").tap();
    await expect(row("GREETING")).toContainText("Manifest");
    // The undo of the row follows the row: back on the package's value, it
    // is disabled again with the same reason (EDG-227).
    await expect(
      row("GREETING").getByRole("button", "Go back to the value of the package for GREETING"),
    ).toBeDisabled();
    await expect(row("GREETING")).toContainText(
      "The value in use is already the package's: there is nothing to undo.",
    );
  });

  await test.step("4. A secret reaches the app and not the screen", async () => {
    await screen.getByRole("button", "New secret").tap();
    await dialog.getByLabel("Name").fill("API_KEY");
    await value().fill(first);
    // (EDG-221) The eye shows what was typed and hides it again; a secret
    // only ever opened hidden cannot be read from the screen afterwards.
    const masked = () =>
      browser.evaluate(
        () =>
          getComputedStyle(
            document.querySelector<HTMLTextAreaElement>(
              '[role="dialog"] textarea',
            )!,
          ).getPropertyValue("-webkit-text-security"),
      );
    await expect.poll(masked).toBe("disc");
    await dialog.getByRole("button", "Show the value").tap();
    await expect.poll(masked).toBe("none");
    await dialog.getByRole("button", "Hide the value").tap();
    await expect.poll(masked).toBe("disc");
    await save("Add");
    await expect(screen.getByText("API_KEY is at version 1. Versions of the app started again: 1.0.0.")).toBeVisible();
    expect(await served()).toEqual({ greeting: "hello", key: first, region: "south" });
    await expect(screen.getByText(first)).toHaveCount(0);
  });

  await test.step("5. The versions open newest first, and one comes back as a new one", async () => {
    await screen.getByRole("button", "Change API_KEY").tap();
    await value().fill(second);
    await save("Change");
    await expect(screen.getByText(/API_KEY is at version 2\./)).toBeVisible();
    expect((await served()).key).toBe(second);
    // (EDG-221) The clock: the versions of the secret, newest first, the one
    // in use marked; going back writes a new version, it does not move.
    await screen.getByRole("button", "Versions of API_KEY").tap();
    // Newest first, the one in use marked, no value on the screen: the
    // order itself is proven in the unit tests, here the dialog's content.
    await expect(dialog.getByText("Version 2")).toBeVisible();
    await expect(dialog.getByText("Version 1")).toBeVisible();
    await expect(dialog.getByText("In use")).toBeVisible();
    await expect(dialog.getByText(first)).toHaveCount(0);
    await expect(dialog.getByText(second)).toHaveCount(0);
    await dialog.getByLabel(/^Apply now/).check();
    await dialog.getByRole("button", "Use this one").tap();
    await expect(screen.getByText(/API_KEY is at version 3\./)).toBeVisible();
    expect((await served()).key).toBe(first);
  });

  await test.step("6. A removed secret leaves the list", async () => {
    await screen.getByRole("button", "Remove API_KEY").tap();
    // (EDG-221) The confirmation says what deleting does to every version.
    await expect(
      dialog.getByText(
        "Every version of the value is deleted. The app is without it when its processes restart. This cannot be undone.",
      ),
    ).toBeVisible();
    await dialog.getByRole("button", "Delete secret").tap();
    await expect(screen.getByText("This app has no secrets.")).toBeVisible();
  });
});
