import type { Browser } from "@e2e-dev/web";
import { expect, type TestFixtures } from "e2e";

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

type Screen = TestFixtures["screen"];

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
  await duringDeploy(browser, () => button.tap(), async () => {
    await expect(deployButton(screen)).toBeDisabled();
    await expect(button).toBeDisabled();
  });
  await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);
});

test("deploy-and-preview: two taps at once and the terminal start one deploy only", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  // Both buttons in one task: the screen has no time to disable the second one.
  const tapBoth = async () => {
    await browser.evaluate(() => {
      const buttons = Array.from(document.querySelectorAll("button")).filter(
        (button) => (button.getAttribute("aria-label") ?? button.textContent) === "Deploy project",
      );
      buttons.forEach((button) => button.click());
      return buttons.length;
    });
  };
  await duringDeploy(browser, tapBoth, async () => {
    await screen.getByRole("button", /^terminal/i).tap();
    await screen.getByRole("textbox", "Terminal command").fill("deploy");
    await browser.keyboard.press("Enter");
    await expect(screen.getByText("A deployment is already in progress.")).toBeVisible();
  });
  await expect(screen.getByText("Complete: done")).toBeVisible();
  await expect(screen.getByText("Succeeded", { exact: true })).toHaveCount(1);
  expect((await savedProject(browser)).deployments.map(({ status }) => status)).toEqual(["Succeeded"]);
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

  await expect
    .poll(async () => (await savedProject(browser)).files["index.html"], { timeout: 2_000 })
    .toBe(page("1.0.1"));
  await expect(screen.getByText("Draft saved locally")).toBeVisible();
});

test("deploy-and-preview: Ctrl+S and Cmd+S write once and never open the dialog of the browser", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const delay = 1000;
  await openWebIde(app, screen, edger);
  await browser.evaluate((autoSaveDelay) => {
    localStorage.setItem("edger.webide.userSettings", JSON.stringify({ files: { autoSaveDelay } }));
    return true;
  }, delay);
  await createProject(screen);
  await browser.evaluate(() => {
    const seen = { prevented: [] as boolean[], written: [] as string[] };
    Object.assign(window, { seen });
    const put = IDBObjectStore.prototype.put;
    IDBObjectStore.prototype.put = function (...args: Parameters<typeof put>) {
      seen.written.push(args[0].files["index.html"]);
      return put.apply(this, args);
    };
    // Added after the one of the WebIDE, so it runs after it.
    window.addEventListener("keydown", (event) => {
      if (event.key === "s") seen.prevented.push(event.defaultPrevented);
    });
    return true;
  });
  for (const [keys, text] of [["Control+s", "<p>first</p>"], ["Meta+s", "<p>second</p>"]] as const) {
    await editor(screen, "index.html").fill(text);
    await browser.keyboard.press(keys);
    await expect(screen.getByText("Draft saved locally")).toBeVisible();
    // Past the autosave that was waiting.
    await browser.evaluate((wait) => new Promise<boolean>((done) => setTimeout(() => done(true), wait)), delay + 500);
    expect((await savedProject(browser)).files["index.html"]).toBe(text);
  }
  const seen = await browser.evaluate(() => JSON.stringify((window as unknown as { seen: unknown }).seen));
  expect(JSON.parse(seen)).toEqual({ prevented: [true, true], written: ["<p>first</p>", "<p>second</p>"] });
});

type Draft = Awaited<ReturnType<typeof savedProject>> & {
  folders: string[];
  name: string;
  previewUrl: string;
  settings: { logs?: { preserveAcrossRestarts?: boolean } };
};

async function newEntry(screen: Screen, button: "New file" | "New folder", path: string): Promise<void> {
  await screen.getByRole("button", button).tap();
  const dialog = screen.getByRole("dialog", button);
  await dialog.getByRole("textbox", "Name or path").fill(path);
  await dialog.getByRole("button", "Apply").tap();
  await expect(dialog).toHaveCount(0);
}

async function fileAction(screen: Screen, path: string, action: RegExp): Promise<void> {
  await screen.getByRole("button", `Actions for ${path}`).tap();
  await screen.getByRole("menuitem", action).tap();
}

for (const [end, extra, status] of [
  ["succeeds", "", "Succeeded"],
  ["is refused", "logPath: sometimes\n", "Failed"],
] as const) {
  test(`deploy-and-preview: what is written during a deploy stays when it ${end}`, async ({
    app,
    browser,
    edger,
    screen,
  }) => {
    const tree = (name: string) => screen.getByRole("button", { exact: true, name });
    await signIn(app, screen, edger, edger.rootKey);
    await openWebIde(app, screen, edger);
    await createProject(screen);
    await newEntry(screen, "New file", "old-name.js");
    await newEntry(screen, "New file", "gone.js");
    await edit(browser, screen, "manifest.yaml", manifest("1.0.0", { extra }));
    await edit(browser, screen, "index.html", page("1.0.0"));

    await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
      await newEntry(screen, "New file", "added.js");
      await newEntry(screen, "New folder", "assets");
      await fileAction(screen, "gone.js", /Delete/);
      await fileAction(screen, "old-name.js", /Rename/);
      const dialog = screen.getByRole("dialog", "Rename");
      await dialog.getByRole("textbox", "Name or path").fill("new-name.js");
      await dialog.getByRole("button", "Apply").tap();
      await screen.getByRole("switch", /Preserve logs/).tap();
      await edit(browser, screen, "index.html", page("2.0.0"));
      // Still waiting for the autosave when the deploy ends.
      await editor(screen, "index.html").fill(page("3.0.0"));
    });

    const check = async () => {
      await openPanel(screen, "deployments");
      await expect(screen.getByText(status, { exact: true })).toHaveCount(1);
      await expect(editor(screen, "index.html")).toHaveValue(page("3.0.0"));
      await expect(tree("assets")).toBeVisible();
      await expect(tree("added.js").first()).toBeVisible();
      await expect(tree("new-name.js").first()).toBeVisible();
      await expect(tree("old-name.js")).toHaveCount(0);
      await expect(tree("gone.js")).toHaveCount(0);
      await expect(screen.getByRole("switch", /Preserve logs/)).toBeChecked();
    };
    await check();
    await expect.poll(async () => (await savedProject(browser)).files["index.html"]).toBe(page("3.0.0"));
    const saved = (await savedProject(browser)) as Draft;
    expect(Object.keys(saved.files).sort()).toEqual(["added.js", "index.html", "manifest.yaml", "new-name.js"]);
    expect(saved.folders).toEqual(["assets"]);
    expect(saved.settings.logs?.preserveAcrossRestarts).toBe(true);
    expect(saved.deployments.map((deployment) => deployment.status)).toEqual([status]);
    if (status === "Succeeded") {
      await expectPreview(browser, "1.0.0");
      await expectAnswer(edger, "1.0.0");
    } else expect(await installedVersions(edger)).toEqual([]);

    await browser.reload();
    await check();
  });
}

/** Every project of the browser, by name. */
async function savedProjects(browser: Browser): Promise<Record<string, Draft>> {
  const text = await browser.evaluate(
    () =>
      new Promise<string>((done, fail) => {
        const opening = indexedDB.open("edger-webide");
        opening.onerror = () => fail(opening.error);
        opening.onsuccess = () => {
          const reading = opening.result.transaction("projects").objectStore("projects").getAll();
          reading.onerror = () => fail(reading.error);
          reading.onsuccess = () => {
            opening.result.close();
            done(JSON.stringify(reading.result));
          };
        };
      }),
  );
  return Object.fromEntries((JSON.parse(text) as Draft[]).map((project) => [project.name, project]));
}

test("deploy-and-preview: the result goes to the project that was deployed, with another one open", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const other = `${PROJECT}-2`;
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  let before: Draft | undefined;
  await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
    // Leaves before the autosave of this text.
    await editor(screen, "index.html").fill(page("2.0.0"));
    await screen.getByRole("button", { exact: true, name: "Dashboard" }).tap();
    await screen.getByRole("heading", "Build at the edge").waitFor();
    await createProject(screen);
    await expect(screen.getByText(other, { exact: true })).toBeVisible();
    await expect(deployButton(screen)).toBeDisabled();
    before = (await savedProjects(browser))[other];
  });
  await expect(deployButton(screen)).toBeEnabled();
  await openPanel(screen, "deployments");
  await expect(screen.getByText("No deployments yet.")).toBeVisible();
  await expect(screen.getByRole("heading", "No deployment to preview")).toBeVisible();
  const saved = await savedProjects(browser);
  expect(saved[other]).toEqual(before);
  expect(saved[PROJECT]!.previewUrl).toBe(`/${PROJECT}@1.0.0`);
  expect(saved[PROJECT]!.deployments.map(({ status }) => status)).toEqual(["Succeeded"]);
  expect(saved[PROJECT]!.files["index.html"]).toBe(page("2.0.0"));

  await browser.back();
  await screen.getByRole("heading", "Build at the edge").waitFor();
  await screen.getByRole("table").getByText(PROJECT, { exact: true }).tap();
  await expect(editor(screen, "index.html")).toHaveValue(page("2.0.0"));
  await expectPreview(browser, "1.0.0");
});

test("deploy-and-preview: a rename in the dashboard keeps the result that came with its dialog open", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Rename project");
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
    await screen.getByRole("button", { exact: true, name: "Dashboard" }).tap();
    await screen.getByRole("button", `Rename ${PROJECT}`).tap();
    await dialog.getByRole("textbox", "Project name").fill("renamed-app");
  });
  await expect
    .poll(async () => (await savedProject(browser)).deployments.map(({ status }) => status))
    .toEqual(["Succeeded"]);
  await dialog.getByRole("button", { exact: true, name: "Rename" }).tap();
  await expect(dialog).toHaveCount(0);
  const saved = (await savedProject(browser)) as Draft;
  expect(saved.name).toBe("renamed-app");
  expect(saved.files["manifest.yaml"]).toContain("name: renamed-app\n");
  expect(saved.files["index.html"]).toBe(page("1.0.0"));
  expect(saved.deployments.map(({ status }) => status)).toEqual(["Succeeded"]);
  expect(saved.previewUrl).toBe(`/${PROJECT}@1.0.0`);
});

test("deploy-and-preview: a rename in the dashboard stays when the deploy ends after it", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const dialog = screen.getByRole("dialog", "Rename project");
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
    await screen.getByRole("button", { exact: true, name: "Dashboard" }).tap();
    await screen.getByRole("button", `Rename ${PROJECT}`).tap();
    await dialog.getByRole("textbox", "Project name").fill("renamed-app");
    await dialog.getByRole("button", { exact: true, name: "Rename" }).tap();
    await expect(dialog).toHaveCount(0);
  });
  const row = screen.getByRole("table").getByRole("row").filter({ has: screen.getByText("renamed-app") });
  await expect(row).toContainText(`Deployed at /${PROJECT}@1.0.0`);
  const saved = (await savedProject(browser)) as Draft;
  expect(saved.name).toBe("renamed-app");
  expect(saved.files["manifest.yaml"]).toContain("name: renamed-app\n");
  expect(saved.deployments.map(({ status }) => status)).toEqual(["Succeeded"]);
});

test("deploy-and-preview: back and forward at once open the project with its last text", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await openWebIde(app, screen, edger);
  await createProject(screen);
  // The old copy came back in 7 of 10 turns, so one turn is not enough.
  const leaveAndReturn = async (name: string, pages: number) => {
    for (let turn = 1; turn <= 15; turn += 1) {
      const text = `<p>${name}, turn ${turn}</p>`;
      await editor(screen, "index.html").fill(text);
      await browser.evaluate(async (distance) => {
        const before = document.querySelector("textarea");
        for (const step of [-distance, distance]) {
          const arrived = new Promise((done) => window.addEventListener("popstate", done, { once: true }));
          history.go(step);
          await arrived;
        }
        // The project was closed, and it is open again.
        while ([null, before].includes(document.querySelector("textarea")))
          await new Promise((done) => requestAnimationFrame(done));
        return true;
      }, pages);
      expect(await editor(screen, "index.html").inputValue()).toBe(text);
      await browser.keyboard.press("Control+s");
      await expect(screen.getByText("Draft saved locally")).toBeVisible();
      expect((await savedProjects(browser))[name]!.files["index.html"]).toBe(text);
    }
  };
  // By the dashboard, and then straight to the other project.
  await leaveAndReturn(PROJECT, 1);
  await screen.getByRole("button", { exact: true, name: "Dashboard" }).tap();
  await screen.getByRole("heading", "Build at the edge").waitFor();
  await createProject(screen);
  await leaveAndReturn(`${PROJECT}-2`, 2);
});

test("deploy-and-preview: a project with a file of 5 MB is deployed", async ({ app, browser, edger, screen }) => {
  const size = 5 * 1024 * 1024;
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await screen.getByRole("button", { exact: true, name: "Dashboard" }).tap();
  await screen.getByRole("heading", "Build at the edge").waitFor();
  // Put in the saved project: the text field of the editor is not what is tested.
  await browser.evaluate(
    (length) =>
      new Promise<boolean>((done, fail) => {
        const opening = indexedDB.open("edger-webide");
        opening.onerror = () => fail(opening.error);
        opening.onsuccess = () => {
          const change = opening.result.transaction("projects", "readwrite");
          const store = change.objectStore("projects");
          const reading = store.getAll();
          reading.onsuccess = () => {
            const [project] = reading.result;
            project.files["big.txt"] = "x".repeat(length);
            store.put(project);
          };
          change.onerror = () => fail(change.error);
          change.oncomplete = () => {
            opening.result.close();
            done(true);
          };
        };
      }),
    size,
  );
  await screen.getByRole("table").getByText(PROJECT, { exact: true }).tap();
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0");
  const { body, status } = await edger.call(`/${PROJECT}@1.0.0/big.txt`);
  expect(status).toBe(200);
  expect(body === "x".repeat(size)).toBe(true);
});

test("deploy-and-preview: a reload during a deploy keeps the draft and frees the deploy button", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await duringDeploy(browser, () => deployButton(screen).tap(), async () => {
    await edit(browser, screen, "index.html", page("2.0.0"));
    await browser.reload();
    await expect(editor(screen, "index.html")).toHaveValue(page("2.0.0"));
    await expect(deployButton(screen)).toBeEnabled();
  });
});

test("deploy-and-preview: without the address of the apps, the Preview says why and opens nothing until it has it", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  const SESSION = "**/api/admin/session";
  const alert = screen.getByRole("alert");
  const reading = screen.getByText("Reading the address of the apps…");
  const tryAgain = screen.getByRole("button", "Try again");
  const frame = browser.locator(PREVIEW);
  const failed = (reason: string) => `The address of the apps could not be read. ${reason}`;
  const failing = () =>
    browser.route(SESSION, (route) => route.fulfill({ json: { message: "store unavailable" }, status: 500 }));
  await signIn(app, screen, edger, edger.rootKey);
  await openWebIde(app, screen, edger);
  await createProject(screen);
  await edit(browser, screen, "index.html", page("1.0.0"));
  await deployButton(screen).tap();
  await expectPreview(browser, "1.0.0");
  await browser.clock.install();

  await test.step("13. An EdgeR that never answers is an error after 30 seconds", async () => {
    let asked = 0;
    const release: (() => void)[] = [];
    await browser.route(SESSION, async (route) => {
      asked += 1;
      await new Promise<void>((done) => release.push(done));
      await route.abort().catch(() => undefined);
    });
    try {
      await browser.reload();
      await expect.poll(() => asked).toBe(1);
      await browser.clock.runFor(25_000);
      await expect(reading).toBeVisible();
      await expect(alert).toHaveCount(0);
      await expect(tryAgain).toHaveCount(0);
      await browser.clock.runFor(5_500);
      await expect(alert).toHaveText(failed("No answer from EdgeR after 30 seconds."));
      await expect(frame).toHaveCount(0);
      await expect(screen.getByRole("button", "Open preview")).toBeDisabled();
    } finally {
      for (const done of release) done();
      await browser.unroute(SESSION);
    }
  });

  await test.step("13. An EdgeR that fails is an error with its reason", async () => {
    await failing();
    await browser.reload();
    await expect(reading).toBeVisible();
    await browser.clock.runFor(5_000);
    await expect(alert).toHaveText(failed("Session failed (500)"));
    await expect(frame).toHaveCount(0);
    await browser.unroute(SESSION);
  });

  await test.step("14. Try again opens the version that was deployed", async () => {
    await tryAgain.tap();
    await expectPreview(browser, "1.0.0");
    await expect(alert).toHaveCount(0);
    await expect(tryAgain).toHaveCount(0);
  });

  await test.step("14. A later failure keeps the app open, with the notice", async () => {
    await failing();
    await screen.getByRole("button", "Refresh preview").tap();
    await expect(preview(browser).getByRole("button", "Tap me")).toBeVisible();
    await expect
      .poll(async () => {
        await browser.clock.runFor(3_000);
        return alert.count();
      })
      .toBe(1);
    await expect(alert).toHaveText(failed("Session failed (500)"));
    await expectPreview(browser, "1.0.0");
    await browser.unroute(SESSION);
    await tryAgain.tap();
    await expect(alert).toHaveCount(0);
    await expectPreview(browser, "1.0.0");
  });
});
