import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app (router, query client,
// providers) into the #root element app.dom.ts creates. Story: the series and
// the events of an app answer only when the test says so, and until then the
// screens never show a zero or an empty list; an error is not a zero either.
const { configure, screen, waitFor, within } = await import(
  "@testing-library/react"
);

configure({ asyncUtilTimeout: 10000 });
const { default: userEvent } = await import("@testing-library/user-event");
const { SESSION_KEY } = await import("./lib/api");

const originalFetch = globalThis.fetch;
const EMPTY = "No events match the current filters.";

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
}

/** The answers of one endpoint, for the app `quiet` only: each request waits for the next one. */
function heldAnswers() {
  const waiting: Array<(response: Response) => void> = [];
  return {
    request: () => new Promise<Response>((answer) => waiting.push(answer)),
    waiting: () => waiting.length,
    answer: (body: unknown, status = 200) => {
      for (const answer of waiting.splice(0)) answer(jsonResponse(body, status));
    },
  };
}

const series = heldAnswers();
const events = heldAnswers();

globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
  const { pathname, searchParams } = new URL(String(input));
  const worker = searchParams.get("worker");
  if (pathname === "/api/admin/session")
    return jsonResponse({
      mustChangePassword: false,
      principal: { isRoot: true, name: "root", role: "admin" },
      tenantRoutingEnabled: false,
      weightedRoutingEnabled: false,
    });
  if (pathname === "/api/admin/deployments")
    return jsonResponse({ live: [] });
  if (/^\/api\/admin\/workers\/[^/]+\/deployments$/.test(pathname))
    return jsonResponse({
      deployments: [],
      next: null,
      unrecorded: searchParams ? ["1.0.0"] : [],
    });
  if (pathname.startsWith("/api/admin/observability/access"))
    return jsonResponse({ apps: [] });
  if (pathname === "/api/admin/workers/error-summary")
    return jsonResponse({ summary: {} });
  if (pathname === "/api/admin/workers")
    return jsonResponse({
      workers: ["quiet", "faulty"].map((name) => ({
        kind: "fetch",
        name,
        origin: "user",
        source: "user",
        status: "enabled",
        version: "1.0.0",
        visibility: "public",
      })),
    });
  if (pathname === "/metrics/stats")
    return jsonResponse({ pool: {}, workers: [] });
  if (pathname === "/api/admin/observability/series")
    return worker === "faulty"
      ? jsonResponse({ message: "series unavailable" }, 500)
      : worker === "quiet"
        ? series.request()
        : jsonResponse({ points: [] });
  if (pathname === "/api/admin/observability/events")
    return worker === "faulty"
      ? jsonResponse({ message: "events unavailable" }, 500)
      : worker === "quiet"
        ? events.request()
        : jsonResponse({ events: [] });
  return jsonResponse({});
}) as typeof fetch;

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
sessionStorage.setItem(SESSION_KEY, "root-key");
await import("./main");

async function openObservability(
  user: ReturnType<typeof userEvent.setup>,
  name: string,
) {
  await user.click(await screen.findByRole("button", { name: "Applications" }));
  await user.click(
    await screen.findByRole("link", { name: `Deployments for ${name}` }),
  );
  // The page of the app opens on its Deployments tab; Observability comes
  // from the menu of the version that answers.
  const live = (await screen.findByText("Live now")).closest<HTMLElement>(
    '[data-slot="card"]',
  );
  if (!live) throw new Error(`no card for ${name}`);
  await user.click(within(live).getByRole("button", { name: "Worker actions" }));
  await user.click(await screen.findByRole("menuitem", { name: "Observability" }));
}

const card = (label: string) => screen.getByRole("group", { name: label });

describe("Observability and Logs before the first answer", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("shows that the metrics are loading, and zero only when the API says zero", async () => {
    const user = userEvent.setup();
    await openObservability(user, "quiet");

    expect((await screen.findByRole("status")).textContent).toBe("Loading metrics");
    expect(series.waiting()).toBeGreaterThan(0);
    for (const label of ["Requests", "Errors", "P95 latency"]) {
      expect(within(card(label)).queryByText(/^0$|No data/)).toBeNull();
      expect(card(label).querySelector('[data-slot="skeleton"]')).not.toBeNull();
    }

    series.answer({ points: [] });

    await within(card("Requests")).findByText("0");
    expect(within(card("Errors")).getByText("0")).toBeTruthy();
    expect(within(card("P95 latency")).getByText("No data")).toBeTruthy();
    expect(screen.queryByText("Loading metrics")).toBeNull();
    expect(card("Requests").querySelector('[data-slot="skeleton"]')).toBeNull();
  }, 30000);

  it("shows that the logs are loading, and the empty message only for an empty answer", async () => {
    const user = userEvent.setup();
    await user.click(screen.getByRole("tab", { name: "Logs" }));

    expect((await screen.findByRole("status")).textContent).toBe("Loading logs");
    expect(events.waiting()).toBeGreaterThan(0);
    expect(screen.queryByText(EMPTY)).toBeNull();

    events.answer({ events: [] });

    await screen.findByText(EMPTY);
    expect(screen.queryByText("Loading logs")).toBeNull();
  }, 30000);

  it("shows the error, and neither a zero nor the empty message, when the first answer fails", async () => {
    const user = userEvent.setup();
    await openObservability(user, "faulty");

    expect((await screen.findByRole("alert")).textContent).toContain("series unavailable");
    expect(within(card("Requests")).getByText("No data")).toBeTruthy();
    expect(within(card("Errors")).getByText("No data")).toBeTruthy();
    expect(screen.queryByRole("status")).toBeNull();

    await user.click(screen.getByRole("tab", { name: "Logs" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain("events unavailable"),
    );
    expect(screen.queryByText(EMPTY)).toBeNull();
    expect(screen.queryByRole("status")).toBeNull();
  }, 30000);
});
