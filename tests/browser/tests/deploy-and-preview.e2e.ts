import type { Browser } from "@e2e-dev/web";
import { expect } from "e2e";

import { signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import {
  createProject,
  deployButton,
  edit,
  editor,
  expectAnswer,
  expectPreview,
  installedVersions,
  manifest,
  openPanel,
  openWebIde,
  page,
  preview,
  PREVIEW,
  PROJECT,
  savedProject,
  tapInPreview,
} from "../lib/webide.ts";

const test = journey("deploy-and-preview");
const INSTALL = "**/api/admin/workers/install";
const STEPS = ["Validation", "Packaging", "Upload", "Release / migrations", "Health check", "Activation", "Complete"];

/** Starts a deploy, holds its package before EdgeR gets it, and runs `check` in the middle of the deploy. */
async function duringDeploy(browser: Browser, start: () => Promise<void>, check: () => Promise<void>): Promise<void> {
  let arrived = false;
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  await browser.route(INSTALL, async (route) => {
    arrived = true;
    await released;
    await route.continue();
  });
  try {
    await start();
    await expect.poll(() => arrived, { message: "the package was never sent" }).toBe(true);
    await check();
  } finally {
    release();
    await browser.unroute(INSTALL);
  }
}

test("deploy-and-preview: each deploy is explicit and the preview follows only a version that succeeded", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const badges = screen.getByText(/^(Validation|Packaging|Upload|Release \/ migrations|Health check|Activation|Complete): /);
  const succeeded = screen.getByText("Succeeded", { exact: true });

  await test.step("1. A project that was never deployed has an empty Preview", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openWebIde(app, screen, edger);
    await createProject(screen);
    await edit(browser, screen, "index.html", page("1.0.0"));
    await expect(screen.getByRole("heading", "No deployment to preview")).toBeVisible();
    await expect(screen.getByRole("button", "Deploy project")).toHaveCount(2);
  });

  await test.step("2. Deployments has no deployment yet", async () => {
    await openPanel(screen, "deployments");
    await expect(screen.getByText("No deployments yet.")).toBeVisible();
    expect(await installedVersions(edger)).toEqual([]);
  });

  const start = () => screen.getByRole("button", "Deploy project").nth(1).tap();
  await duringDeploy(browser, start, async () => {
    await test.step("3. Deploy project of the empty Preview starts a deploy, and the header button waits", async () => {
      await expect(deployButton(screen)).toBeDisabled();
    });

    await test.step("4. The steps go in order, and nothing is a success before EdgeR answers", async () => {
      await expect(badges).toHaveText([
        "Validation: done",
        "Packaging: done",
        "Upload: active",
        "Release / migrations: pending",
        "Health check: pending",
        "Activation: pending",
        "Complete: pending",
      ]);
      await expect(succeeded).toHaveCount(0);
      await expect(screen.getByRole("heading", "No deployment to preview")).toBeVisible();
    });
  });

  await test.step("5. The history gets a success and the Preview shows version 1.0.0", async () => {
    await expect(badges).toHaveText(STEPS.map((step) => `${step}: done`));
    await expect(succeeded).toHaveCount(1);
    await expectPreview(browser, "1.0.0");
    expect(await installedVersions(edger)).toEqual(["1.0.0"]);
    await expectAnswer(edger, "1.0.0");
  });

  await test.step("6. Refresh preview loads the page again without a deploy", async () => {
    await tapInPreview(browser);
    await screen.getByRole("button", "Refresh preview").tap();
    await expect(preview(browser).getByRole("button", "Tap me")).toBeVisible();
    await expect(succeeded).toHaveCount(1);
  });

  await test.step("7. Open preview shows the same version in a new tab, without the key", async () => {
    const tab = await browser.waitForPopup(() => screen.getByRole("button", "Open preview").tap());
    await expect(browser).toHaveURL(new RegExp(`^${edger.url}/${PROJECT}@1\\.0\\.0/?$`));
    await expect(screen.getByRole("heading", "Page 1.0.0")).toBeVisible();
    await expect(screen.getByText(/^Key: /)).toHaveText("Key: out of reach");
    await tab.close();
  });

  await test.step("8. A draft of version 1.0.1 leaves the Preview at 1.0.0", async () => {
    await edit(browser, screen, "index.html", page("1.0.1"));
    await edit(browser, screen, "manifest.yaml", manifest("1.0.1"));
    await expectPreview(browser, "1.0.0");
    expect(await installedVersions(edger)).toEqual(["1.0.0"]);
  });

  await test.step("9. Deploy project of the header starts the second deploy, and the Preview waits for it", async () => {
    await browser.keyboard.press("Control+s");
    await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
      await expect(deployButton(screen)).toBeDisabled();
      await expectPreview(browser, "1.0.0");
      await expect(succeeded).toHaveCount(1);
    });
  });

  await test.step("10. The new success comes before the old one", async () => {
    await openPanel(screen, "deployments");
    await expect(succeeded).toHaveCount(2);
    const { deployments } = await savedProject(browser);
    expect(deployments.map(({ previewUrl, status }) => [previewUrl, status])).toEqual([
      [`/${PROJECT}@1.0.1`, "Succeeded"],
      [`/${PROJECT}@1.0.0`, "Succeeded"],
    ]);
    // The lines show only a result and a time, so the times tell their order.
    const times = await browser.evaluate(
      (dates) => dates.map((date) => new Date(date).toLocaleString()),
      deployments.map(({ at }) => at),
    );
    await expect(browser.locator("strong:text-is('Succeeded') + span")).toHaveText(times);
  });

  await test.step("11. The Preview shows version 1.0.1 and works", async () => {
    await expectPreview(browser, "1.0.1");
    await tapInPreview(browser);
    expect(await installedVersions(edger)).toEqual(["1.0.0", "1.0.1"]);
    await expectAnswer(edger, "1.0.1");
    await expectAnswer(edger, "1.0.0");
  });

  await test.step("12. A reload brings back the project, the history and the Preview", async () => {
    await browser.reload();
    await expectPreview(browser, "1.0.1");
    await openPanel(screen, "deployments");
    await expect(succeeded).toHaveCount(2);
    await expect(screen.getByText(PROJECT, { exact: true })).toBeVisible();
  });
});

test("deploy-and-preview: the app in the Preview has an isolated origin", async ({ app, browser, edger, screen }) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0");

  const frame = preview(browser);
  await expect(frame.getByText(/^Key: (in|out of) reach$/)).toHaveText("Key: out of reach");
  await expect(frame.getByText(/^Storage: \d/)).toHaveText("Storage: 0 of 3");
  await frame.getByRole("button", "Open the WebIDE").tap();
  await expect(frame.getByText(/^Window: (key|not)/)).toHaveText("Window: key out of reach");
  await frame.getByRole("button", "Leave").tap();
  await expect(frame.getByText(/^Top: (moved|stays)$/)).toHaveText("Top: stays");

  // A window that the page opens is isolated too.
  const opened = await browser.waitForPopup(() => frame.getByRole("button", "Open this page").tap());
  await expect(screen.getByText(/^Key: (in|out of) reach$/)).toHaveText("Key: out of reach");
  await expect(screen.getByText(/^Storage: \d/)).toHaveText("Storage: 0 of 3");
  await opened.close();
  await expect(browser.locator(PREVIEW)).toHaveAttribute(
    "sandbox",
    "allow-forms allow-modals allow-popups allow-scripts",
  );

  // Open preview is not: there the page has its storage.
  const tab = await browser.waitForPopup(() => screen.getByRole("button", "Open preview").tap());
  await expect(screen.getByText(/^Storage: \d/)).toHaveText("Storage: 3 of 3");
  await expect(screen.getByText(/^Key: (in|out of) reach$/)).toHaveText("Key: out of reach");
  await tab.close();
});

// The template as it is, with a local module: the one of the template imports from the internet.
for (const [template, root] of [["React", "root"], ["Vue", "app"]] as const) {
  test(`deploy-and-preview: the module of a ${template} project runs in the Preview`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    await signIn(app, screen, edger, edger.rootKey);
    await openWebIde(app, screen, edger);
    await createProject(screen, template);
    await edit(
      browser,
      screen,
      "app.js",
      `const title = document.createElement("h1");\ntitle.textContent = "Module ran";\ndocument.getElementById("${root}").append(title);\n`,
    );
    await deployButton(screen).tap();
    await expect(preview(browser).getByRole("heading", "Module ran")).toBeVisible();

    const tab = await browser.waitForPopup(() => screen.getByRole("button", "Open preview").tap());
    await expect(screen.getByRole("heading", "Module ran")).toBeVisible();
    await tab.close();

    await screen.getByRole("button", "Refresh preview").tap();
    await expect(preview(browser).getByRole("heading", "Module ran")).toBeVisible();
  });
}

test("deploy-and-preview: a deploy in progress also blocks the button of the empty Preview", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  const button = screen.getByRole("button", "Deploy project").nth(1);
  let enabled: boolean | undefined;
  await duringDeploy(browser, () => button.tap(), async () => {
    await expect(deployButton(screen)).toBeDisabled();
    enabled = await button.isEnabled();
  });
  await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);

  await edger.stop();
  test.fail("Only the button of the header is disabled: a second tap here starts a second deploy");
  expect(enabled).toBe(false);
});

test("deploy-and-preview: Ctrl+S saves the draft at once", async ({ app, browser, edger, screen }) => {
  await openWebIde(app, screen, edger);
  // The longest delay that the settings accept, so the autosave cannot answer for Ctrl+S.
  await browser.evaluate(() => {
    localStorage.setItem("edger.webide.userSettings", JSON.stringify({ files: { autoSaveDelay: 5000 } }));
    return true;
  });
  await createProject(screen);
  await editor(screen, "index.html").fill(page("1.0.1"));
  await expect(screen.getByText("Unsaved local changes")).toBeVisible();
  await browser.keyboard.press("Control+s");

  await edger.stop();
  test.fail("Nothing handles Ctrl+S: only the autosave stores the draft");
  await expect
    .poll(async () => (await savedProject(browser)).files["index.html"], { timeout: 2_000 })
    .toBe(page("1.0.1"));
});
