import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app. Story (EDG-218): the
// Metrics screen shows the access statistics exactly as the API answers them
// — and says what is missing when the answer is off, empty, late or refused.
vi.useFakeTimers({ now: new Date("2026-12-31T12:00:00Z") });

const { act, fireEvent, screen, within } = await import("@testing-library/react");
const { SESSION_KEY } = await import("./lib/api");
const { isAlone } = await import("./components/access-metrics");

const originalFetch = globalThis.fetch;
type Answer = (init?: RequestInit) => Promise<Response> | Response;
const json = (body: unknown, status = 200): Answer => () =>
  ({
    json: async () => body,
    ok: status < 400,
    status,
    statusText: "",
    text: async () => JSON.stringify(body),
  }) as Response;

const ACCESS = "/api/admin/observability/access";

const point = (start: string, requests: number, p95: number | null) => ({
  bytes: requests * 1024,
  p95,
  start,
  status: { "2xx": requests, "3xx": 0, "4xx": 0, "5xx": 0 },
  visitors: null,
});

const withErrors = (p: ReturnType<typeof point>, errors: number) => ({
  ...p,
  status: { "2xx": p.status["2xx"] - errors, "3xx": 0, "4xx": 0, "5xx": errors },
});

const stats = (over: Record<string, unknown> = {}) => ({
  apps: [
    {
      bytes: 12_000_000,
      errors: 7,
      name: "shop",
      namespace: null,
      requests: 12_000,
      visitors: 4_000,
    },
  ],
  enabled: true,
  points: [
    withErrors(point("2026-12-31T09:00:00Z", 8_000, 120), 5),
    withErrors(point("2026-12-31T10:00:00Z", 4_000, 240), 2),
  ],
  range: "24h",
  recordedSince: null,
  since: "2026-12-30T12:00:00Z",
  top: {
    countries: [{ key: "BR", requests: 9_000 }],
    devices: [{ key: "mobile", requests: 7_000 }],
    paths: [{ key: "/cart", requests: 6_000 }],
    referrers: [{ key: "google.com", requests: 5_000 }],
  },
  totals: {
    bytes: 12_000_000,
    durationMs: { p50: 90, p95: 240, p99: 900 },
    requests: 12_000,
    status: { "2xx": 11_993, "3xx": 0, "4xx": 0, "5xx": 7 },
    visitors: 4_321,
  },
  until: "2026-12-31T12:00:00Z",
  ...over,
});

let principal: Record<string, unknown> = {
  isRoot: true,
  name: "root",
  role: "admin",
};
// The access answers the test controls: `answers` answers once and goes away,
// `holdFor` keeps the request waiting for the test to answer it, and anything
// else gets `accessDefault`.
let answers = new Map<string, Answer>();
let holdFor = new Set<string>();
const held: Array<{
  answer(body: unknown, status?: number): void;
  search: string;
}> = [];
let accessAsked: string[] = [];
let accessDefault: Answer = json(stats());

const good: Record<string, Answer> = {
  "/api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "/api/admin/observability/events": json({ events: [] }),
  "/api/admin/observability/series": json({ partialWindow: false, points: [] }),
  "/api/admin/session": (init) =>
    json({
      mustChangePassword: false,
      principal,
      tenantRoutingEnabled: false,
      weightedRoutingEnabled: false,
    })(init),
  "/api/admin/workers": json({
    workers: [
      {
        kind: "fetch",
        name: "shop",
        origin: "user",
        source: "user",
        status: "enabled",
        version: "1.0.0",
        visibility: "public",
      },
    ],
  }),
  "/api/admin/workers/error-summary": json({ summary: {} }),
  "/metrics/stats": json({ pool: {}, workers: [] }),
};
let api = { ...good };

globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = new URL(String(input));
  if (url.pathname === ACCESS) {
    const search = url.searchParams.toString();
    accessAsked.push(search);
    const ready = answers.get(search);
    if (ready) {
      answers.delete(search);
      return ready(init);
    }
    if (holdFor.has(search))
      return new Promise<Response>((done) =>
        held.push({
          answer: (body, status = 200) =>
            done(json(body, status)(init) as Response),
          search,
        }),
      );
    return accessDefault(init);
  }
  const route = api[url.pathname];
  if (route) return route(init);
  return json({})(init);
}) as typeof fetch;

const pass = async (ms: number) => {
  for (let left = ms; left > 0; left -= 50)
    await act(() => vi.advanceTimersByTimeAsync(Math.min(left, 50)));
};
const click = async (element: HTMLElement) => {
  element.focus();
  fireEvent.click(element);
  await pass(100);
};
const text = () => document.body.textContent ?? "";

async function open(path: string) {
  history.replaceState(null, "", path);
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(500);
}
async function signIn() {
  const field = screen.queryByLabelText("Token");
  if (!field) {
    const button = screen.queryByRole("button", { name: "Sign in with token" });
    if (!button) return;
    await click(button);
  }
  const input = screen.getByLabelText("Token");
  fireEvent.change(input, { target: { value: "root-key" } });
  fireEvent.submit(input.closest("form") as HTMLFormElement);
  await pass(500);
}
async function signOut() {
  if (!sessionStorage.getItem(SESSION_KEY)) return;
  api["/api/admin/session"] = json({ message: "unauthorized" }, 401);
  await pass(8000);
  expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
}

/** Answers every access request held so far, so a refetch settles. */
async function drain() {
  for (const request of held.splice(0)) request.answer(stats());
  await pass(500);
}

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
sessionStorage.setItem(SESSION_KEY, "root-key");
await import("./main");

beforeAll(() => ensureAppDom());
beforeEach(async () => {
  await signOut();
  api = { ...good };
  principal = { isRoot: true, name: "root", role: "admin" };
  answers = new Map();
  holdFor = new Set();
  held.splice(0);
  accessDefault = json(stats());
  history.replaceState(null, "", "/cpanel/");
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(50);
  await signIn();
  accessAsked = [];
});
afterAll(async () => {
  await signOut();
  globalThis.fetch = originalFetch;
  vi.useRealTimers();
});

describe("Metrics screen", () => {
  it("shows the cards, charts and lists the API answered", async () => {
    await open("/cpanel/metrics");
    await pass(500);

    // The exact value rides in the tooltip of the abbreviated one — and in
    // the card's text, where a keyboard or a screen reader reaches it.
    const requests = screen.getByRole("group", { name: "Requests" });
    expect(within(requests).getByText("12K").getAttribute("title")).toBe(
      "12,000",
    );
    expect(within(requests).getByText("— 12,000")).toBeTruthy();
    const visitors = screen.getByRole("group", { name: "Unique visitors" });
    expect(within(visitors).getByText("4.3K").getAttribute("title")).toBe(
      "4,321",
    );
    expect(within(visitors).getByText("— 4,321")).toBeTruthy();
    // Bandwidth keeps the exact byte count in its tooltip.
    expect(
      screen
        .getByRole("group", { name: "Bandwidth" })
        .querySelector("strong")!
        .getAttribute("title"),
    ).toBe("12,000,000 bytes");
    // The errors card says the share with the exact numbers.
    expect(text()).toContain("7 of 12,000 (0.1%)");

    // The top lists show the share of the visits.
    expect(text()).toContain("6,000 · 50%");
    // A country by its name in the screen language, with the code, no flag.
    expect(text()).toContain("Brazil (BR)");
    expect(text()).toContain("Mobile");

    // The apps table leads to the screen of one app, and says so.
    const appLink = screen.getByRole("link", {
      name: "Access statistics for shop",
    });
    expect(appLink.getAttribute("href")).toBe("/cpanel/workers/shop/metrics");

    // The screen says what a proxy cache hides and keeps the exact times in
    // the sr-only table.
    expect(text()).toContain("never reached EdgeR");
    expect(
      document.querySelectorAll(".sr-only table").length,
    ).toBeGreaterThan(0);
  });

  it("keeps the period in the address and asks for it", async () => {
    await open("/cpanel/metrics");
    await pass(500);
    accessAsked = [];

    await click(screen.getByRole("button", { name: "30 days" }));

    expect(location.search).toBe("?range=30d");
    expect(accessAsked.some((search) => search.includes("range=30d"))).toBe(
      true,
    );
    expect(
      screen.getByRole("button", { name: "30 days" }).getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("keeps the period when an app of the table is opened", async () => {
    answers.set("range=7d", json(stats({ range: "7d" })));
    await open("/cpanel/metrics?range=7d");
    await pass(500);

    // The link of the apps table carries the period the screen shows.
    const appLink = screen.getByRole("link", {
      name: "Access statistics for shop",
    });
    expect(appLink.getAttribute("href")).toBe(
      "/cpanel/workers/shop/metrics?range=7d",
    );

    accessAsked = [];
    await click(appLink);
    expect(location.pathname).toBe("/cpanel/workers/shop/metrics");
    expect(location.search).toBe("?range=7d");
    expect(
      accessAsked.some(
        (search) => search.includes("worker=shop") && search.includes("range=7d"),
      ),
    ).toBe(true);
  });

  it("labels a daily point with its UTC day in a time zone behind UTC", async () => {
    const savedTz = process.env.TZ;
    process.env.TZ = "America/Sao_Paulo";
    try {
      // Precondition of the scenario: in this zone a UTC midnight is still
      // the day before locally. Without it the test would prove nothing.
      expect(
        new Date("2026-12-31T00:00:00Z").toLocaleDateString("en-US", {
          day: "2-digit",
          month: "2-digit",
        }),
      ).toBe("12/30");
      answers.set(
        "range=30d",
        json(
          stats({
            points: [point("2026-12-31T00:00:00Z", 500, 100)],
            range: "30d",
            since: "2026-12-01T00:00:00Z",
          }),
        ),
      );
      await open("/cpanel/metrics?range=30d");
      await pass(500);

      // The tooltip, the axis and the screen-reader table all speak the same
      // string, built here: the UTC calendar day of the point, as a date
      // without a time. The shifted local day is nowhere on the screen.
      expect(text()).toContain("12/31");
      expect(text()).not.toContain("12/30");
    } finally {
      if (savedTz === undefined) delete process.env.TZ;
      else process.env.TZ = savedTz;
    }
  });

  it("opens from the app name and from the menu of the version", async () => {
    await open("/cpanel/workers");
    await pass(500);
    // The name of the app in the list leads to its Deployments screen
    // (EDG-221), and says so.
    await click(screen.getByRole("link", {
      name: "Deployments for shop",
    }));
    expect(location.pathname).toBe("/cpanel/workers/shop/deployments");
    expect(screen.getByRole("tab", { name: "Deployments" }).getAttribute("aria-selected")).toBe("true");

    // The menu of one version has the same entry.
    await open("/cpanel/workers");
    await pass(500);
    await click(screen.getByRole("button", { name: "shop: show versions" }));
    await pass(50);
    await click(screen.getByRole("button", { name: "Worker actions" }));
    await pass(50);
    await click(screen.getByRole("menuitem", { name: "Metrics" }));
    expect(location.pathname).toBe("/cpanel/workers/shop/metrics");
  });

  it("opens the screen of one app from the app name, without the apps table", async () => {
    await open("/cpanel/workers/shop/metrics");
    await pass(500);

    // The header has the way back and the app, and the menu stays on Workers.
    const way = screen.getByRole("navigation", { name: "Application page" });
    expect(way.textContent).toBe("Workers/shop");
    expect(within(way).getByRole("link").getAttribute("href")).toBe(
      "/cpanel/workers",
    );
    expect(
      screen.getByRole("button", { name: "Workers" }).hasAttribute("data-active"),
    ).toBe(true);
    expect(accessAsked.some((search) => search.includes("worker=shop"))).toBe(
      true,
    );
    expect(screen.queryByText("Apps")).toBeNull();
  });

  it("says the statistics are off, and shows nothing else", async () => {
    answers.set("range=24h", json(stats({ enabled: false })));
    await open("/cpanel/metrics");
    await pass(500);

    expect(text()).toContain(
      "Access statistics are off on this EdgeR. The option is EDGER_ACCESS_STATS.",
    );
    expect(screen.queryByRole("group", { name: "Requests" })).toBeNull();
    expect(screen.queryByRole("button", { name: "7 days" })).toBeNull();
  });

  it("says an empty period is empty, which is not an error", async () => {
    answers.set(
      "range=24h",
      json(
        stats({
          apps: [],
          points: [],
          top: { countries: [], devices: [], paths: [], referrers: [] },
          totals: {
            bytes: 0,
            durationMs: { p50: null, p95: null, p99: null },
            requests: 0,
            status: { "2xx": 0, "3xx": 0, "4xx": 0, "5xx": 0 },
            visitors: 0,
          },
        }),
      ),
    );
    await open("/cpanel/metrics");
    await pass(500);

    expect(text()).toContain("No visits recorded in this period.");
    expect(screen.queryByRole("alert")).toBeNull();
    // Zero is a number the API answered, not a missing value.
    expect(
      within(screen.getByRole("group", { name: "Requests" })).getByText("0"),
    ).toBeTruthy();
    // The p50 had nothing to measure: it says so.
    expect(text()).toContain("No data");
  });

  it("says when the recording started after the period", async () => {
    answers.set(
      "range=24h",
      json(stats({ recordedSince: "2026-12-31T08:00:00Z" })),
    );
    await open("/cpanel/metrics");
    await pass(500);
    expect(text()).toContain(
      `Recording started at ${new Date("2026-12-31T08:00:00Z").toLocaleString("en-US")}`,
    );
  });

  it("shows the refusal of the first answer, with a retry", async () => {
    accessDefault = json(
      { code: "ACCESS_STATS_UNAVAILABLE", message: "store unavailable" },
      503,
    );
    await open("/cpanel/metrics");
    await pass(2_000);

    expect(screen.getByRole("alert").textContent).toContain("store unavailable");
    expect(screen.queryByRole("group", { name: "Requests" })).toBeNull();
    expect(screen.queryByText("Loading metrics")).toBeNull();
  });

  it("keeps the data with a notice when a later answer fails", async () => {
    await open("/cpanel/metrics");
    await pass(500);
    const requests = screen.getByRole("group", { name: "Requests" });

    // The next reads fail: the screen keeps what it had and says it is old.
    accessDefault = json({ message: "store unavailable" }, 503);
    await pass(31_000);

    expect(within(requests).getByText("12K")).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("Outdated data");
    accessDefault = json(stats());
    await drain();
  });

  it("drops the late answer of the period it replaced", async () => {
    holdFor.add("range=24h");
    holdFor.add("range=7d");
    await open("/cpanel/metrics");
    // The first answer of 24h is held; the screen waits.
    await pass(100);
    expect(text()).toContain("Loading metrics");

    await click(screen.getByRole("button", { name: "7 days" }));
    // A late answer for the OLD period arrives with a value of its own.
    const late = held.filter((request) => request.search.includes("range=24h"));
    for (const request of late)
      request.answer(stats({ points: [point("2026-12-30T10:00:00Z", 999, 11)] }));
    await pass(100);
    // The 7d answer says 12K: the late 999 never shows.
    const waiting = held.filter((request) => request.search.includes("range=7d"));
    for (const request of waiting) request.answer(stats({ range: "7d" }));
    await pass(500);

    expect(
      within(screen.getByRole("group", { name: "Requests" })).getByText("12K"),
    ).toBeTruthy();
    expect(text()).not.toContain("999");
  });

  it("without observability:read says the permission and does not ask", async () => {
    principal = {
      isRoot: false,
      name: "operator-01",
      permissions: ["workers:read"],
      role: "operator",
    };
    await open("/cpanel/");
    await pass(8_000);
    expect(screen.queryByRole("button", { name: "Metrics" })).toBeNull();

    accessAsked = [];
    await open("/cpanel/metrics");
    expect(text()).toContain("does not have the observability:read permission");
    expect(accessAsked).toEqual([]);
  });

  it("formats the numbers of the period the API answered", async () => {
    answers.set(
      "range=24h",
      json(
        stats({
          totals: {
            bytes: 1_572_864,
            durationMs: { p50: 1_234, p95: 5_678, p99: 9_999 },
            requests: 1_234_567,
            status: { "2xx": 1_234_567, "3xx": 0, "4xx": 0, "5xx": 0 },
            visitors: 1_048_576,
          },
        }),
      ),
    );
    await open("/cpanel/metrics");
    await pass(500);

    expect(
      within(screen.getByRole("group", { name: "Requests" })).getByText("1.2M"),
    ).toBeTruthy();
    expect(
      within(screen.getByRole("group", { name: "Bandwidth" })).getByText("1.5 MB"),
    ).toBeTruthy();
    expect(text()).toContain("1,234 ms");
    expect(text()).toContain("5,678 ms");
  });

  it("refetches while the period is open and never shows an old zero", async () => {
    await open("/cpanel/metrics");
    await pass(500);
    const requests = screen.getByRole("group", { name: "Requests" });
    accessDefault = json(
      stats({
        totals: {
          bytes: 1,
          durationMs: { p50: 1, p95: 1, p99: 1 },
          requests: 42,
          status: { "2xx": 42, "3xx": 0, "4xx": 0, "5xx": 0 },
          visitors: 1,
        },
      }),
    );
    await pass(31_000);
    expect(within(requests).getByText("42")).toBeTruthy();
    expect(within(requests).queryByText("12K")).toBeNull();
    accessDefault = json(stats());
    await drain();
  });
});

describe("the line of the p95 time", () => {
  const at = (...values: (number | null)[]) => values.map((p95) => ({ p95 }));
  it("marks a point that has no line to be in", () => {
    const alone = (points: { p95: number | null }[]) =>
      points.flatMap((_, index) => (isAlone(points, index) ? [index] : []));
    expect(alone(at(null, null, 0))).toEqual([2]);
    expect(alone(at(5, null, 7, 8, null, 9))).toEqual([0, 5]);
    expect(alone(at(1, 2, 3))).toEqual([]);
    expect(alone(at(null, null))).toEqual([]);
  });
});
