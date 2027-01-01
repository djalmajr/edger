import type { Browser } from "@e2e-dev/web";
import { expect, type TestFixtures } from "e2e";

import { signIn } from "../lib/console.ts";
import { journey, type Runtime } from "../lib/journey.ts";
import {
  createProject,
  deployButton,
  edit,
  expectAnswer,
  expectPreview,
  installedVersions,
  manifest,
  openPanel,
  openWebIde,
  page,
  PROJECT,
  savedProject,
  tapInPreview,
  validate,
} from "../lib/webide.ts";

const test = journey("failed-deploy-preserves-preview");
const MISSING = "Manifest entrypoint must exist in the project";
const broken = manifest("1.0.1", { entrypoint: "missing.js" });

type Fixtures = Pick<TestFixtures, "app" | "screen"> & { browser: Browser; edger: Runtime };

/** A project with version 1.0.0 deployed and shown in the Preview. */
async function deployHealthyVersion({ app, browser, edger, screen }: Fixtures): Promise<void> {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0");
}

/** The healthy project, after a deploy that fails in the validation. */
async function failValidation(fixtures: Fixtures): Promise<void> {
  const { browser, screen } = fixtures;
  await deployHealthyVersion(fixtures);
  await edit(browser, screen, "manifest.yaml", broken);
  await deployButton(screen).tap();
  await expect(screen.getByText(MISSING).first()).toBeVisible();
}

async function expectOnlyHealthyVersion(edger: Runtime): Promise<void> {
  expect(await installedVersions(edger)).toEqual(["1.0.0"]);
  await expectAnswer(edger, "1.0.0");
  expect((await edger.call(`/${PROJECT}@1.0.1/`)).status).toBe(404);
}

test("failed-deploy-preserves-preview: an invalid draft never replaces the healthy version", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const succeeded = screen.getByText("Succeeded", { exact: true });

  await test.step("1. The Preview of the deployed project works", async () => {
    await deployHealthyVersion({ app, browser, edger, screen });
    await tapInPreview(browser);
  });

  await test.step("2. Deployments has one success", async () => {
    await openPanel(screen, "deployments");
    await expect(succeeded).toHaveCount(1);
  });

  await test.step("3. A manifest with a missing entrypoint is saved and the Preview stays", async () => {
    await edit(browser, screen, "manifest.yaml", broken);
    await browser.keyboard.press("Control+s");
    await expectPreview(browser, "1.0.0");
  });

  await test.step("4. The deploy fails in the validation", async () => {
    await openPanel(screen, "deployments");
    await deployButton(screen).tap();
    await expect(screen.getByText(MISSING).first()).toBeVisible();
    await expect(deployButton(screen)).toBeEnabled();
    await expectOnlyHealthyVersion(edger);
  });

  await test.step("5. The failed attempt is not a success in the history", async () => {
    await openPanel(screen, "deployments");
    await expect(succeeded).toHaveCount(1);
    await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
  });

  await test.step("6. Logs has no activation of the failed version", async () => {
    await openPanel(screen, "logs");
    await expect(screen.getByText(`Deployment completed. Preview now targets /${PROJECT}@1.0.0.`)).toBeVisible();
    await expect(screen.getByText(/Preview now targets .*@1\.0\.1/)).toHaveCount(0);
  });

  await test.step("7. The Preview and the new tab still show the healthy version", async () => {
    await expectPreview(browser, "1.0.0");
    await screen.getByRole("button", "Refresh preview").tap();
    await tapInPreview(browser);
    const tab = await browser.waitForPopup(() => screen.getByRole("button", "Open preview").tap());
    await expect(screen.getByRole("heading", "Page 1.0.0")).toBeVisible();
    await tab.close();
  });

  await test.step("8. The fixed manifest is saved without a deploy", async () => {
    await edit(browser, screen, "manifest.yaml", manifest("1.0.1"));
    await browser.keyboard.press("Control+s");
    await expectOnlyHealthyVersion(edger);
  });

  await test.step("9. Validate project passes and the Preview is still the healthy version", async () => {
    await validate(screen);
    await expectPreview(browser, "1.0.0");
    await expectOnlyHealthyVersion(edger);
  });

  await test.step("10. The history keeps the success, also after a reload", async () => {
    await browser.reload();
    await expectPreview(browser, "1.0.0");
    await openPanel(screen, "deployments");
    await expect(succeeded).toHaveCount(1);
    await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
  });
});

test("failed-deploy-preserves-preview: a draft that EdgeR refuses never replaces the healthy version", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await deployHealthyVersion({ app, browser, edger, screen });
  await edit(browser, screen, "manifest.yaml", manifest("1.0.1", { extra: "logPath: sometimes\n" }));
  await deployButton(screen).tap();
  await expect(screen.getByText(/unknown variant `sometimes`/).first()).toBeVisible();
  await openPanel(screen, "deployments");
  await expect(screen.getByText("Upload: failed")).toBeVisible();
  await expect(screen.getByText("Complete: pending")).toBeVisible();
  await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);
  await expectPreview(browser, "1.0.0");
  await expectOnlyHealthyVersion(edger);
});

test("failed-deploy-preserves-preview: the failed attempt stays in the history", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await failValidation({ app, browser, edger, screen });
  await openPanel(screen, "deployments");
  await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);

  await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
  await expect
    .poll(async () => (await savedProject(browser)).deployments.map(({ status }) => status))
    .toEqual(["Failed", "Succeeded"]);
});

test("failed-deploy-preserves-preview: Logs has the error of the failed attempt", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await failValidation({ app, browser, edger, screen });
  // The header is now about the draft, so the message can only be in Logs.
  await screen.getByRole("button", "Dismiss message").tap();
  await expect(screen.getByRole("alert")).toHaveCount(0);
  await edit(browser, screen, "manifest.yaml", manifest("1.0.1"));
  await openPanel(screen, "logs");
  await expect(screen.getByText("DEPLOY", { exact: true }).first()).toBeVisible();

  await expect(screen.getByText(MISSING).first()).toBeVisible();
});

test("failed-deploy-preserves-preview: the steps show a failure in Validation", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await failValidation({ app, browser, edger, screen });
  await openPanel(screen, "deployments");
  await expect(screen.getByText(/^Validation: /)).toBeVisible();

  await expect(screen.getByText("Validation: failed")).toBeVisible();
  await expect(screen.getByText(/^[A-Z].*: done$/)).toHaveCount(0);
  await expect(screen.getByText(/^[A-Z].*: pending$/)).toHaveCount(6);
});

test("failed-deploy-preserves-preview: Logs has the success of Validate project", async ({
  app,
  edger,
  screen,
}) => {
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await openPanel(screen, "logs");
  await expect(screen.getByText(`Created ${PROJECT} from StaticSpa.`)).toBeVisible();
  await validate(screen);

  await expect(screen.getByText("VALIDATE", { exact: true })).toBeVisible();
  await expect(screen.getByText("Project validation passed.")).toBeVisible();
});

test("failed-deploy-preserves-preview: Logs has the failure of Validate project, also after a reload", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "manifest.yaml", broken);
  await screen.getByRole("button", "Validate project").tap();
  await expect(screen.getByText("VALIDATE", { exact: true })).toBeVisible();
  await browser.reload();
  await openPanel(screen, "logs");
  await expect(screen.getByText(MISSING)).toBeVisible();
  expect((await savedProject(browser)).deployments).toEqual([]);
  expect(await installedVersions(edger)).toEqual([]);
});

for (const [name, answer, message] of [
  ["EdgeR answers 503 without JSON", { body: "down", status: 503 }, "Deploy failed (503)"],
  ["the network fails", null, "Failed to fetch"],
] as const) {
  test(`failed-deploy-preserves-preview: the attempt is recorded when ${name}`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    await deployHealthyVersion({ app, browser, edger, screen });
    await edit(browser, screen, "manifest.yaml", manifest("1.0.1"));
    await browser.route("**/api/admin/workers/install", (route) => (answer ? route.fulfill(answer) : route.abort()));
    await deployButton(screen).tap();
    await openPanel(screen, "deployments");
    await expect(screen.getByText("Upload: failed")).toBeVisible();
    await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
    await expect.poll(async () => (await savedProject(browser)).deployments[0]).toMatchObject({ message, status: "Failed" });
    await openPanel(screen, "logs");
    await expect(screen.getByText(message).last()).toBeVisible();
    await expect(deployButton(screen)).toBeEnabled();
    await expectPreview(browser, "1.0.0");
    await expectOnlyHealthyVersion(edger);
  });
}

for (const [name, answer] of [
  ["the page of a proxy", { body: "<h1>Sign in</h1>", contentType: "text/html", status: 200 }],
  ["the installation of another version", { json: { name: PROJECT, version: "1.0.0" }, status: 200 }],
] as const) {
  test(`failed-deploy-preserves-preview: a 200 with ${name} is not a deploy`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    const message =
      "The answer (200) is not the one of the installation of static-spa-app@1.0.1. The version may have been installed: check Applications in the console before deploying again.";
    const alert = screen.getByRole("alert");
    const focused = () =>
      browser.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? document.activeElement?.textContent ?? "");
    await deployHealthyVersion({ app, browser, edger, screen });
    await edit(browser, screen, "manifest.yaml", manifest("1.0.1"));
    let release!: () => void;
    let gate = Promise.resolve();
    await browser.route("**/api/admin/workers/install", async (route) => {
      await gate;
      await route.fulfill(answer);
    });

    await test.step("11. The message is on the screen, with the focus, and in Logs", async () => {
      await deployButton(screen).tap();
      await expect(alert).toHaveText(message);
      await expect.poll(focused).toBe(message);
      await expect(screen.getByText(message)).toHaveCount(2);
      await openPanel(screen, "deployments");
      await expect(screen.getByText("Upload: failed")).toBeVisible();
      await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);
      await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
      await expect(screen.getByText(message)).toHaveCount(2);
      await expectPreview(browser, "1.0.0");
      await expectOnlyHealthyVersion(edger);
    });

    await test.step("11. The focus stays with who is writing when the failure comes", async () => {
      gate = new Promise((done) => (release = done));
      try {
        await deployButton(screen).tap();
        await expect(alert).toHaveCount(0);
        await screen.getByRole("textbox", "manifest.yaml editor").tap();
      } finally {
        release();
      }
      await expect(alert).toHaveText(message);
      await browser.keyboard.type("#");
      expect(await focused()).toBe("manifest.yaml editor");
      await screen.getByRole("button", "Dismiss message").tap();
      await expect(alert).toHaveCount(0);
    });
  });
}

test("failed-deploy-preserves-preview: a deploy without an answer ends after 10 minutes", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const message = /^No answer from EdgeR after 10 minutes\. .*check Applications in the console before deploying again\.$/;
  await browser.clock.install();
  await deployHealthyVersion({ app, browser, edger, screen });
  let arrived = false;
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  await browser.route("**/api/admin/workers/install", async (route) => {
    arrived = true;
    await released;
    await route.abort();
  });
  try {
    await deployButton(screen).tap();
    await expect.poll(() => arrived).toBe(true);
    await browser.clock.fastForward("09:30");
    await expect(deployButton(screen)).toBeDisabled();
    await expect(screen.getByText(message)).toHaveCount(0);
    await browser.clock.fastForward("00:31");
    await expect(deployButton(screen)).toBeEnabled();
  } finally {
    release();
  }
  await expect(screen.getByText(message).last()).toBeVisible();
  await openPanel(screen, "deployments");
  await expect(screen.getByText("Upload: failed")).toBeVisible();
  await expect(screen.getByText("Failed", { exact: true })).toHaveCount(1);
  expect((await savedProject(browser)).deployments.map(({ status }) => status)).toEqual(["Failed", "Succeeded"]);
  await expectPreview(browser, "1.0.0");
});
