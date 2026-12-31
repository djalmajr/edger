import { expect } from "e2e";

import { chooseAction, openApp, signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import { newSecret } from "../lib/secrets.ts";
import { zip } from "../lib/zip.ts";

const test = journey("variables-and-secrets");

test("variables-and-secrets: the app gets each change, and no secret is on the screen", async ({
  app,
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
  const save = async (value: string) => {
    await dialog.getByLabel("Value").fill(value);
    await dialog.getByLabel(/^Apply now/).check();
    await dialog.getByRole("button", "Save").tap();
    await expect(dialog).toHaveCount(0);
  };

  await test.step("1. The actions of a version open its secrets", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await chooseAction(screen, "1.0.0", "Secrets");
    await expect(screen.getByText("This app has no secrets.")).toBeVisible();
  });

  await test.step("2. Environment says where each value comes from", async () => {
    await screen.getByRole("tab", "Environment").tap();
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
    expect(await served()).toEqual({ greeting: "hello", key: null, region: "south" });
  });

  await test.step("3. A changed variable reaches the app at once", async () => {
    await screen.getByRole("button", "Change GREETING").tap();
    await save("good morning");
    await expect(screen.getByText(/takes effect from the next visits/)).toBeVisible();
    await expect(row("GREETING")).toContainText("Set here");
    expect((await served()).greeting).toBe("good morning");
  });

  await test.step("4. The value of the package comes back", async () => {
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

  await test.step("5. A secret reaches the app and not the screen", async () => {
    await screen.getByRole("tab", "Secrets").tap();
    await screen.getByRole("button", "New secret").tap();
    await dialog.getByLabel("Name").fill("API_KEY");
    await save(first);
    await expect(screen.getByText("API_KEY is at version 1. Versions of the app started again: 1.0.0.")).toBeVisible();
    expect(await served()).toEqual({ greeting: "hello", key: first, region: "south" });
    await expect(screen.getByText(first)).toHaveCount(0);
  });

  await test.step("6. An earlier version comes back as a new one", async () => {
    await screen.getByRole("button", "Change API_KEY").tap();
    await save(second);
    await expect(screen.getByText(/API_KEY is at version 2\./)).toBeVisible();
    expect((await served()).key).toBe(second);
    await screen.getByRole("button", "Go back to an earlier version of API_KEY").tap();
    await dialog.getByLabel(/^Apply now/).check();
    await dialog.getByRole("button", "Use this version").tap();
    await expect(screen.getByText(/API_KEY is at version 3\./)).toBeVisible();
    expect((await served()).key).toBe(first);
  });

  await test.step("7. A removed secret leaves the list", async () => {
    await screen.getByRole("button", "Remove API_KEY").tap();
    await dialog.getByRole("button", "Remove").tap();
    await expect(screen.getByText("This app has no secrets.")).toBeVisible();
  });
});
