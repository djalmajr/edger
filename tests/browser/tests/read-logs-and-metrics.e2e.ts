import { expect } from "e2e";

import { install } from "../lib/apps.ts";
import { chooseAction, openApp, section, signIn } from "../lib/console.ts";
import { journey } from "../lib/journey.ts";

const test = journey("read-logs-and-metrics");

test("read-logs-and-metrics: the visits to an app appear in Logs and Observability", async ({
  app,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "quiet", "1.0.0");
  const visits = screen.getByRole("row", "View details for dispatch");
  const successes = visits.filter({ hasText: "ok" });
  const failures = visits.filter({ hasText: "http_5xx" });
  const empty = screen.getByText("No events match the current filters.");
  const metric = (label: string, value: string) => screen.getByRole("group", label).getByText(value);
  const tab = (name: string) => screen.getByRole("tab", name);

  await test.step("1. Three good visits and one failed visit reach the app", async () => {
    for (let visit = 0; visit < 3; visit += 1) expect((await edger.call("/shop")).status).toBe(200);
    expect((await edger.call("/shop/fail")).status).toBe(500);
  });

  await test.step("2. View logs shows the visits of that version", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await openApp(screen, "shop");
    await chooseAction(screen, "1.0.0", "View logs");
    await expect(screen.getByText("shop@1.0.0 logs")).toBeVisible();
    await expect(successes).toHaveCount(3);
    await expect(failures).toHaveCount(1);
  });

  await test.step("3. A row opens the details of the failed visit", async () => {
    await failures.tap();
    const details = screen.getByRole("dialog", "Event details");
    await expect(details.getByText("500")).toBeVisible();
    await expect(details.getByText("/fail", { exact: true })).toBeVisible();
    await expect(details.getByText(/"path": "\/fail"/)).toBeVisible();
    await details.getByRole("button", "Close").tap();
    await expect(details).toHaveCount(0);
  });

  await test.step("4. The level filter keeps only the failed visit", async () => {
    await screen.getByRole("combobox", "Filter by log levels").tap();
    await screen.getByRole("option", "Error").tap();
    await screen.getByRole("listbox").press("Escape");
    await expect(successes).toHaveCount(0);
    await expect(failures).toHaveCount(1);
  });

  await test.step("5. A search without a match shows the empty message", async () => {
    await screen.getByLabel("Search logs").fill("no-such-event");
    await expect(empty).toBeVisible();
    await expect(visits).toHaveCount(0);
    await screen.getByLabel("Search logs").fill("");
    await expect(failures).toHaveCount(1);
    await expect(empty).toHaveCount(0);
  });

  await test.step("6. Observability counts the same visits", async () => {
    await tab("Observability").tap();
    await expect(metric("Requests", "4")).toBeVisible();
    await expect(metric("Errors", "1")).toBeVisible();
    const { body } = await edger.call(
      "/api/admin/observability/series?windowMs=300000&bucketMs=60000&worker=shop&version=1.0.0",
      { key: edger.rootKey },
    );
    const sum = (field: string) =>
      body.points.reduce((total: number, point: Record<string, number>) => total + point[field]!, 0);
    expect({ errors: sum("errorCount"), requests: sum("requestCount") }).toEqual({ errors: 1, requests: 4 });
  });

  await test.step("7. An app without visits has no visit in its logs and zero in its metrics", async () => {
    await openApp(screen, "quiet");
    await chooseAction(screen, "1.0.0", "Observability");
    await expect(metric("Requests", "0")).toBeVisible();
    await expect(metric("Errors", "0")).toBeVisible();
    await tab("Logs").tap();
    await expect(screen.getByText("quiet@1.0.0 logs")).toBeVisible();
    await expect(empty).toBeVisible();
    await expect(visits).toHaveCount(0);
  });
});

test("read-logs-and-metrics: a failing API shows its error, and later marks the data as outdated", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  expect((await edger.call("/shop")).status).toBe(200);
  const visits = screen.getByRole("row", "View details for dispatch");
  const requests = screen.getByRole("group", "Requests").getByText("1");
  const alert = screen.getByRole("alert");
  const outdated = alert.filter({ hasText: /^Outdated data\. Last update: / });
  const tab = (name: string) => screen.getByRole("tab", name);
  const OBSERVABILITY = /\/api\/admin\/observability\//;
  let failures = 0;
  const failing = () =>
    browser.route(OBSERVABILITY, async (route) => {
      failures += 1;
      await route.fulfill({ json: { message: "store unavailable" }, status: 500 });
    });

  /**
   * Watches the page from inside while the API fails `count` more times, and
   * returns every text that the notices and loading states had meanwhile.
   */
  const textsDuring = async (count: number) => {
    await browser.evaluate(() => {
      const page = window as unknown as { seen: string[]; watcher: MutationObserver };
      const read = () => {
        const texts = Array.from(document.querySelectorAll('[role="alert"], [role="status"], [data-slot="skeleton"]'));
        page.seen.push(texts.map((element) => element.textContent || "skeleton").join(" | "));
      };
      page.seen = [];
      page.watcher = new MutationObserver(read);
      page.watcher.observe(document.body, { characterData: true, childList: true, subtree: true });
      read();
      return true;
    });
    const until = failures + count;
    await expect.poll(() => failures, { timeout: 40_000 }).toBeGreaterThanOrEqual(until);
    return browser.evaluate(() => {
      const page = window as unknown as { seen: string[]; watcher: MutationObserver };
      page.watcher.disconnect();
      return [...new Set(page.seen)];
    });
  };

  await signIn(app, screen, edger, edger.rootKey);
  await failing();

  await test.step("8. The first error stays on the screen until there is data", async () => {
    await openApp(screen, "shop");
    await chooseAction(screen, "1.0.0", "Observability");
    await expect(alert).toHaveText("store unavailable");
    // One attempt asks twice: two more requests are one more attempt of the interval.
    expect(await textsDuring(2)).toEqual(["store unavailable"]);
    await tab("Logs").tap();
    await expect(alert).toHaveText("store unavailable");
    expect(await textsDuring(2)).toEqual(["store unavailable"]);

    await browser.unroute(OBSERVABILITY);
    await expect(visits).toHaveCount(1);
    await expect(alert).toHaveCount(0);
    await tab("Observability").tap();
    await expect(requests).toBeVisible();
    await expect(alert).toHaveCount(0);
  });

  await test.step("9. Data already shown stays, with a notice, until the API answers again", async () => {
    await failing();
    await expect(outdated).toHaveCount(1);
    await expect(requests).toBeVisible();
    const said = await outdated.textContent();
    expect(await textsDuring(2)).toEqual([said]);

    await browser.unroute(OBSERVABILITY);
    await expect(alert).toHaveCount(0);
    await expect(requests).toBeVisible();
    await tab("Logs").tap();
    await expect(visits).toHaveCount(1);
  });

  await test.step("10. An EdgeR that ended leaves the console open, with the data and the notice", async () => {
    await edger.stop();
    await expect(outdated).toHaveCount(1);
    await expect(visits).toHaveCount(1);
    await section(screen, "Overview").tap();
    await expect(outdated).toHaveCount(1);
    await expect(screen.getByRole("group", "Apps")).toBeVisible();
  });
});

test("read-logs-and-metrics: a read that never gets an answer ends as an error after 30 seconds", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  expect((await edger.call("/shop")).status).toBe(200);
  const visits = screen.getByRole("row", "View details for dispatch");
  const alert = screen.getByRole("alert");
  const loading = screen.getByRole("status").filter({ hasText: "Loading logs" });
  const EVENTS = /\/api\/admin\/observability\/events/;
  let asked = 0;
  const release: (() => void)[] = [];
  const silent = () =>
    browser.route(EVENTS, async (route) => {
      asked += 1;
      await new Promise<void>((done) => release.push(done));
      await route.abort().catch(() => undefined);
    });

  await browser.clock.install();
  await signIn(app, screen, edger, edger.rootKey);
  await openApp(screen, "shop");
  try {
    await test.step("12. Without data, the loading state becomes an error", async () => {
      await silent();
      await chooseAction(screen, "1.0.0", "View logs");
      await expect.poll(() => asked).toBe(1);
      await browser.clock.runFor(25_000);
      await expect(loading).toBeVisible();
      await expect(alert).toHaveCount(0);
      await browser.clock.runFor(5_500);
      await expect(alert).toHaveText("No answer from EdgeR after 30 seconds.");
      await expect(loading).toHaveCount(0);
    });

    await test.step("12. With data, it stays and is marked as outdated", async () => {
      await browser.unroute(EVENTS);
      await browser.clock.runFor(36_000);
      await expect(visits).toHaveCount(1);
      await expect(alert).toHaveCount(0);
      const before = asked;
      await silent();
      await browser.clock.runFor(6_000);
      await expect.poll(() => asked).toBeGreaterThan(before);
      await browser.clock.runFor(31_000);
      await expect(alert).toHaveText(/^Outdated data\. Last update: /);
      await expect(visits).toHaveCount(1);
    });
  } finally {
    for (const done of release) done();
  }
});

test("read-logs-and-metrics: the search and the level filter fit a narrow screen", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  expect((await edger.call("/shop")).status).toBe(200);
  expect((await edger.call("/shop/fail")).status).toBe(500);
  const visits = screen.getByRole("row", "View details for dispatch");
  await signIn(app, screen, edger, edger.rootKey);
  await openApp(screen, "shop");
  await chooseAction(screen, "1.0.0", "View logs");
  await expect(visits).toHaveCount(2);

  for (const width of [390, 700, 1280]) {
    await test.step(`11. At ${width} px both controls are inside the screen`, async () => {
      await browser.setViewport({ height: 844, width });
      const outside = await browser.evaluate(() => {
        const controls = Array.from(
          document.querySelectorAll('[aria-label="Search logs"], [aria-label="Filter by log levels"]'),
        );
        const page = document.scrollingElement!;
        const main = document.querySelector('[data-slot="page-actions"]')!.parentElement!.parentElement!;
        return {
          controls: controls.length,
          cut: controls.filter((control) => {
            const box = control.getBoundingClientRect();
            return box.width < 80 || box.left < 0 || box.right > innerWidth;
          }).length,
          mainScrolls: main.scrollWidth > main.clientWidth,
          pageScrolls: page.scrollWidth > page.clientWidth,
        };
      });
      expect(outside).toEqual({ controls: 2, cut: 0, mainScrolls: false, pageScrolls: false });
    });
  }

  await test.step("11. At 390 px the level filter works", async () => {
    await browser.setViewport({ height: 844, width: 390 });
    await screen.getByRole("combobox", "Filter by log levels").tap();
    await screen.getByRole("option", "Error").tap();
    await screen.getByRole("listbox").press("Escape");
    await expect(visits).toHaveCount(1);
    await expect(visits).toContainText("http_5xx");
  });
});

test("read-logs-and-metrics: Metrics counts the visits of each app, for the chosen period", async ({
  app,
  browser,
  edger,
  screen,
}) => {
  await install(edger, "shop", "1.0.0");
  await install(edger, "quiet", "1.0.0");
  for (let visit = 0; visit < 3; visit += 1) expect((await edger.call("/shop")).status).toBe(200);
  expect((await edger.call("/shop/fail")).status).toBe(500);
  const card = (label: string, value: string) => screen.getByRole("group", label).getByText(value, { exact: true });
  const address = () => browser.evaluate(() => location.pathname + location.search);
  const period = (name: string) => screen.getByRole("group", "Period").getByRole("button", name);

  await test.step("13. The name of an app in Workers opens its deployments, and the Metrics tab its metrics", async () => {
    await signIn(app, screen, edger, edger.rootKey);
    await section(screen, "Applications").tap();
    await screen.getByRole("link", "Deployments for shop").tap();
    expect(await address()).toBe("/cpanel/workers/shop/deployments");
    await screen.getByRole("tab", "Metrics").tap();
    await expect(card("Requests", "4")).toBeVisible();
    await expect(card("Errors (5xx)", "1")).toBeVisible();
    expect(await address()).toBe("/cpanel/workers/shop/metrics");
    // All the visits are in one or two hours, and the line of the p95 needs
    // two points: the lone one has a mark of its own.
    // The bars grow from nothing, so the first look can find none.
    const bars = () =>
      browser.evaluate(
        () =>
          Array.from(document.querySelectorAll(".recharts-bar-rectangle path")).filter(
            (bar) => bar.getBoundingClientRect().height > 0,
          ).length,
      );
    const p95 = () =>
      browser.evaluate(
        () =>
          document.querySelectorAll("circle[data-alone]").length > 0 ||
          (document.querySelector(".recharts-line-curve")?.getBoundingClientRect().width ?? 0) > 0,
      );
    await expect.poll(bars).toBeGreaterThan(0);
    await expect.poll(p95).toBe(true);
  });

  await test.step("14. The period goes to the address, and the address gives the period", async () => {
    await period("7 days").tap();
    await expect(period("7 days")).toHaveAttribute("aria-pressed", "true");
    expect(await address()).toBe("/cpanel/workers/shop/metrics?range=7d");
    await expect(card("Requests", "4")).toBeVisible();
    await period("30 days").tap();
    await expect(card("Requests", "4")).toBeVisible();
  });

  await test.step("15. Metrics of all the apps has the visited ones, and leads to each with the same period", async () => {
    await section(screen, "Metrics").tap();
    await period("7 days").tap();
    await expect(card("Requests", "4")).toBeVisible();
    const shop = screen.getByRole("row").filter({ has: screen.getByRole("link", "Access statistics for shop") });
    await expect(shop).toContainText("4");
    await expect(screen.getByRole("link", "Access statistics for quiet")).toHaveCount(0);
    await shop.getByRole("link").tap();
    await expect(period("7 days")).toHaveAttribute("aria-pressed", "true");
    expect(await address()).toBe("/cpanel/workers/shop/metrics?range=7d");
  });

  await test.step("16. The notes say from when there are numbers, and what is not counted", async () => {
    await expect(screen.getByText(/^Recording started at /)).toBeVisible();
    await expect(screen.getByText(/^Estimate, about 2% off, with no identity attached/)).toBeVisible();
    await expect(
      screen.getByText("Responses served by a proxy cache in front (like Cloudflare) never reached EdgeR and are not counted."),
    ).toBeVisible();
  });

  await test.step("17. An app without visits has zeros and an explanation, not an error", async () => {
    await section(screen, "Applications").tap();
    await screen.getByRole("link", "Deployments for quiet").tap();
    await screen.getByRole("tab", "Metrics").tap();
    await expect(card("Requests", "0")).toBeVisible();
    await expect(screen.getByText("No visits recorded in this period.")).toHaveCount(4);
    await expect(screen.getByRole("alert")).toHaveCount(0);
  });
});
