import { expect } from "e2e";

import { install } from "../lib/apps.ts";
import { appRow, chooseAction, openActions, openApp, section, signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";
import {
  createProject,
  deployButton,
  edit,
  expectPreview,
  openWebIde,
  page,
  preview,
  PREVIEW,
  PROJECT,
  savedProject,
} from "../lib/webide.ts";

const separated = journey("apps-address", { appsHost: "apps.localhost" });
const shared = journey("apps-address");

separated("apps-address: Open this version opens an app at the address of the apps, and each side answers 404 for the other", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "hello", "1.0.0");
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Applications").tap();
  // The address line of the list is the same address, without the scheme.
  await expect(appRow(screen, "hello")).toContainText(`${new URL(edger.appsUrl).host}/hello`);
  await openApp(screen, "hello");
  const opened = await browser.waitForPopup(() =>
    chooseAction(screen, "1.0.0", "Open this version"),
  );
  await expect(browser).toHaveURL(`${edger.appsUrl}/hello`);
  await expect(screen.getByText('{"app":"hello","version":"1.0.0"}')).toBeVisible();
  await opened.close();

  // At the console the app does not exist, and the console does not at the apps.
  expect((await edger.call("/hello")).status).toBe(404);
  await app.open(`${edger.appsUrl}/cpanel/`);
  await expect(screen.getByText(/worker not found: cpanel/)).toBeVisible();
});

separated("apps-address: Open this version opens an app with a host of its own at that host", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  // The older version declares the host too, and only the default one is there.
  await install(edger, "shop", "1.0.0", ["shop.localhost"]);
  await install(edger, "shop", "1.1.0", ["shop.localhost"]);
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Applications").tap();
  const port = new URL(edger.url).port;
  await expect(appRow(screen, "shop")).toContainText(`shop.localhost:${port}/`);
  await openApp(screen, "shop");
  await openActions(screen, "1.0.0");
  // The refusal says why, in the item's own line.
  const off = screen.getByRole("menuitem", "Open this version");
  await expect(off).toHaveAttribute("aria-disabled", "true");
  await expect(off).toContainText("No public address leads to this version.");
  await browser.keyboard.press("Escape");
  const own = `http://shop.localhost:${port}/`;
  await browser.waitForPopup(() =>
    chooseAction(screen, "1.1.0", "Open this version"),
  );
  await expect(browser).toHaveURL(own);
  await expect(screen.getByText('{"app":"shop","version":"1.1.0"}')).toBeVisible();
});

separated("apps-address: the Preview and its tab work at the address of the apps", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0", edger.appsUrl);

  // The frame is as isolated as before.
  await expect(browser.locator(PREVIEW)).toHaveAttribute(
    "sandbox",
    "allow-forms allow-modals allow-popups allow-scripts",
  );
  const frame = preview(browser);
  await expect(frame.getByText(/^Key: (in|out of) reach$/)).toHaveText("Key: out of reach");
  await expect(frame.getByText(/^Storage: \d/)).toHaveText("Storage: 0 of 3");

  await screen.getByRole("button", /^terminal/i).tap();
  for (const command of ["preview", "status"]) {
    await screen.getByRole("textbox", "Terminal command").fill(command);
    await browser.keyboard.press("Enter");
  }
  await expect(screen.getByText(`${edger.appsUrl}/${PROJECT}@1.0.0`, { exact: true })).toBeVisible();
  await expect(screen.getByText(new RegExp(`preview=${edger.appsUrl}/${PROJECT}@1\\.0\\.0`))).toBeVisible();

  // The tab has the storage of its own origin, which is not the console.
  const tab = await browser.waitForPopup(() => screen.getByRole("button", "Open preview").tap());
  await expect(browser).toHaveURL(new RegExp(`^${edger.appsUrl}/${PROJECT}@1\\.0\\.0/?$`));
  await expect(screen.getByText(/^Storage: \d/)).toHaveText("Storage: 3 of 3");
  await expect(screen.getByText(/^Key: (in|out of) reach$/)).toHaveText("Key: out of reach");
  await tab.close();

  // The project keeps the path alone, as the ones from before the option do.
  const { deployments, ...project } = await savedProject(browser);
  expect((project as unknown as { previewUrl: string }).previewUrl).toBe(`/${PROJECT}@1.0.0`);
  expect(deployments.map(({ previewUrl }) => previewUrl)).toEqual([`/${PROJECT}@1.0.0`]);

  await browser.reload();
  await expectPreview(browser, "1.0.0", edger.appsUrl);
  await openWebIde(app, screen, edger);
  await expect(screen.getByText(`Deployed at ${edger.appsUrl}/${PROJECT}@1.0.0`)).toBeVisible();
});

separated("apps-address: the module of a project runs in the Preview at the address of the apps", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen, "React");
  await edit(
    browser,
    screen,
    "app.js",
    'const title = document.createElement("h1");\ntitle.textContent = "Module ran";\ndocument.getElementById("root").append(title);\n',
  );
  await deployButton(screen).tap();
  await expect(preview(browser).getByRole("heading", "Module ran")).toBeVisible();
  await screen.getByRole("button", "Refresh preview").tap();
  await expect(preview(browser).getByRole("heading", "Module ran")).toBeVisible();
});

separated("apps-address: the Preview waits for the address of the apps, and never opens the project at the console", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0", edger.appsUrl);

  const SESSION = "**/api/admin/session";
  let asked = false;
  let release!: () => void;
  const released = new Promise<void>((done) => (release = done));
  await browser.route(SESSION, async (route) => {
    asked = true;
    await released;
    await route.continue();
  });
  try {
    await browser.reload();
    await expect.poll(() => asked, { message: "the address was never asked" }).toBe(true);
    await expect(screen.getByRole("button", "Validate project")).toBeVisible();
    await expect(browser.locator(PREVIEW)).toHaveCount(0);
    await expect(screen.getByRole("button", "Open preview")).toBeDisabled();
    await expect(screen.getByRole("heading", "No deployment to preview")).toHaveCount(0);
  } finally {
    release();
    await browser.unroute(SESSION);
  }
  await expectPreview(browser, "1.0.0", edger.appsUrl);
});

shared("apps-address: without the option the apps open at the address of the console", async ({
  app,
  edger,
  screen,
}) => {
  await install(edger, "hello", "1.0.0");
  await signIn(app, screen, edger, edger.rootKey);
  await section(screen, "Applications").tap();
  await expect(appRow(screen, "hello")).toContainText(`${new URL(edger.url).host}/hello`);
  await openApp(screen, "hello");
  expect((await edger.call("/hello")).status).toBe(200);
  expect((await edger.call("/api/admin/session", { key: edger.rootKey })).body.appsUrl).toBeNull();
});
