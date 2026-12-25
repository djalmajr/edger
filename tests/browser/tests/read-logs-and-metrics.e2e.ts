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
