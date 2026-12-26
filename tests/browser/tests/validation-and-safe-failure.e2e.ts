import { expect } from "e2e";

import { signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import {
  createProject,
  deployButton,
  edit,
  installedVersions,
  manifest,
  openPanel,
  openWebIde,
  savedProject,
} from "../lib/webide.ts";

const test = journey("validation-and-safe-failure");

test("validation-and-safe-failure: a version that EdgeR does not accept is refused before the deploy", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const message = (version: string) =>
    `Manifest version "${version}" is not accepted. Use three numbers without leading zeros, such as 1.0.0 or 1.0.0-rc.1, or latest.`;
  const alert = screen.getByRole("alert");
  const focused = () => browser.evaluate(() => document.activeElement?.textContent ?? "");
  let sent = 0;
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await browser.route("**/api/admin/workers/install", async (route) => {
    sent += 1;
    await route.continue();
  });

  await test.step("11. Validate project says what is wrong, with examples", async () => {
    await edit(browser, screen, "manifest.yaml", manifest("1.0"));
    await screen.getByRole("button", "Validate project").tap();
    await expect(alert).toHaveText(message("1.0"));
    await expect.poll(focused).toBe(message("1.0"));
    await expect(screen.getByText(message("1.0"))).toHaveCount(2);
    expect((await savedProject(browser)).deployments).toEqual([]);
  });

  await test.step("11. On a phone the whole message is inside the screen", async () => {
    await browser.setViewport({ height: 844, width: 390 });
    await screen.getByRole("button", "Validate project").tap();
    await expect.poll(focused).toBe(message("1.0"));
    const box = await browser.evaluate(() => {
      const said = document.querySelector('[role="alert"]')!;
      const { left, right } = said.getBoundingClientRect();
      return { cut: said.scrollWidth > said.clientWidth, inside: left >= 0 && right <= innerWidth };
    });
    expect(box).toEqual({ cut: false, inside: true });
    await browser.setViewport({ height: 900, width: 1440 });
  });

  await test.step("11. Deploy project says the same and sends nothing", async () => {
    await edit(browser, screen, "manifest.yaml", manifest("01.0.0"));
    await deployButton(screen).tap();
    await expect(alert).toHaveText(message("01.0.0"));
    await expect.poll(focused).toBe(message("01.0.0"));
    await openPanel(screen, "deployments");
    await expect(screen.getByText("Validation: failed")).toBeVisible();
    expect(sent).toBe(0);
    expect(await installedVersions(edger)).toEqual([]);
  });

  await test.step("11. The examples of the message are deployed", async () => {
    for (const version of ["1.0.0-rc.1", "1.0.0", "latest"]) {
      await edit(browser, screen, "manifest.yaml", manifest(version));
      await deployButton(screen).tap();
      await expect.poll(() => installedVersions(edger)).toContain(version);
      await expect(alert).toHaveCount(0);
      await expect(deployButton(screen)).toBeEnabled();
    }
    expect(sent).toBe(3);
  });
});
