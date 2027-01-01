import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// Root-app test under a simulated clock: importing ./main mounts the REAL app.
// Story: the console reads the API every 5 s, and the API fails before or
// after the first answer. Each test starts with a fresh sign-in.
vi.useFakeTimers({ now: new Date("2026-12-25T12:00:00Z") });

const { act, fireEvent, screen, within } = await import("@testing-library/react");
const { SESSION_KEY } = await import("./lib/api");
const { permissionPhrase } = await import("./lib/permissions");

const originalFetch = globalThis.fetch;
const SERIES = "/api/admin/observability/series";
const EVENTS = "/api/admin/observability/events";
const WORKERS = "/api/admin/workers";
const SUMMARY = "/api/admin/workers/error-summary";
const STATS = "/metrics/stats";
const FILES = "/api/admin/workers/shop/files";
const KEYS = "/api/admin/keys";
const DEPLOYMENTS = "/api/admin/deployments";
const ACCESS = "/api/admin/observability/access";
const NO_ANSWER = "No answer from EdgeR after 30 seconds.";

type Answer = () => Promise<Response> | Response;
// The body of a real Response is read outside the simulated clock.
const answer = (body: string, status: number): Answer => () =>
  ({
    ok: status < 400,
    status,
    statusText: "",
    text: async () => body,
  }) as Response;
const json = (body: unknown, status = 200) =>
  answer(JSON.stringify(body), status);
const down: Answer = () => Promise.reject(new TypeError("Failed to fetch"));
const broken = json({ message: "store unavailable" }, 500);
const never: Answer = () => new Promise<Response>(() => {});

const good: Record<string, Answer> = {
  "/api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "/api/admin/session": json({
    mustChangePassword: false,
    principal: { isRoot: true, name: "root", role: "admin" },
  }),
  [EVENTS]: json({
    events: [{ atMs: 1, id: 1, kind: "worker.deploy", level: "info" }],
  }),
  [SERIES]: json({
    points: [{ durationP95Ms: 18, errorCount: 3, requestCount: 41, startMs: 0 }],
  }),
  [STATS]: json({
    pool: { spawnLatencyMsP50: 14 },
    workers: [{ activeProcesses: 2, health: { status: "healthy" }, idleProcesses: 5, name: "shop", version: "1.0.0" }],
  }),
  [DEPLOYMENTS]: json({ live: [] }),
  [ACCESS]: json({ apps: [] }),
  [SUMMARY]: json({ summary: { shop: { count: 7, latest: { code: "UPSTREAM_503" } } } }),
  [WORKERS]: json({
    workers: [
      { address: { path: "/shop" }, kind: "fetch", name: "shop", origin: "user", status: "enabled", version: "1.0.0" },
    ],
  }),
};
const shopAndDisabledBlog = json({
  workers: [
    { address: { path: "/shop" }, kind: "fetch", name: "shop", origin: "user", status: "enabled", version: "1.0.0" },
    { address: { path: "/blog@2.0.0" }, kind: "fetch", name: "blog", origin: "user", status: "disabled", version: "2.0.0" },
  ],
});
let api = { ...good };

globalThis.fetch = vi.fn(async (input: RequestInfo | URL, _init?: RequestInit) =>
  (api[new URL(String(input)).pathname] ?? json({}))(),
) as typeof fetch;

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
await import("./main");

// React renders at the end of each act, so the time goes by in small steps.
const pass = async (ms: number) => {
  for (let left = ms; left > 0; left -= 50)
    await act(() => vi.advanceTimersByTimeAsync(Math.min(left, 50)));
};
const click = async (element: HTMLElement) => {
  fireEvent.click(element);
  await pass(10);
};
const text = () => document.body.textContent ?? "";
const card = (label: string) => screen.getByRole("group", { name: label });
const alerts = () => screen.queryAllByRole("alert").map((alert) => alert.textContent);
const headers = () =>
  screen.getAllByRole("columnheader").map((header) => header.textContent);
/** The items of Needs attention, or `null` without the block. */
const attention = () => {
  const block = screen
    .queryByText("Needs attention")
    ?.closest('[data-slot="card"]')
    ?.querySelector('[data-slot="card-content"]');
  return block
    ? Array.from(block.querySelectorAll("button"), (item) => item.textContent)
    : null;
};
const skeletons = () => document.querySelectorAll('[data-slot="skeleton"]').length;
const notice = (time: number) =>
  `Outdated data. Last update: ${new Date(time).toLocaleString("en-US")}.`;

const SCREENS = {
  Logs: async () => {
    await click(screen.getByRole("button", { name: "Observability" }));
    await click(screen.getByRole("tab", { name: "Logs" }));
  },
  Observability: () => click(screen.getByRole("button", { name: "Observability" })),
  Overview: () => click(screen.getByRole("button", { name: "Overview" })),
  Workers: () => click(screen.getByRole("button", { name: "Applications" })),
};

/** Signs in. The console opens on Overview. */
async function signIn() {
  const token = screen.queryByLabelText("Token") ?? undefined;
  if (!token) await click(screen.getByRole("button", { name: "Sign in with token" }));
  const field = screen.getByLabelText("Token");
  fireEvent.change(field, { target: { value: "root-key" } });
  fireEvent.submit(field.closest("form") as HTMLFormElement);
  await pass(500);
}

/** Opens an address of the console, as the address bar or a link does. */
async function open(path: string) {
  history.replaceState(null, "", path);
  dispatchEvent(new PopStateEvent("popstate"));
  await pass(500);
}

/** A credential that is not root, with these permissions. */
function allow(...permissions: string[]) {
  api["/api/admin/session"] = json({
    mustChangePassword: false,
    principal: { isRoot: false, name: "operator-01", permissions, role: "operator" },
  });
}

/** The credential has no observability:read, and the server refuses what needs it. */
function restrict() {
  api["/api/admin/session"] = json({
    mustChangePassword: false,
    principal: {
      isRoot: false,
      name: "operator-01",
      permissions: ["workers:read", "workers:toggle"],
      role: "operator",
    },
  });
  for (const path of [EVENTS, SERIES, STATS])
    api[path] = json({ message: "permission required: observability:read" }, 403);
}

async function signOut() {
  api = { ...good };
  if (!sessionStorage.getItem(SESSION_KEY)) return;
  api["/api/admin/session"] = json({ message: "unauthorized" }, 401);
  await pass(8000);
  expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
  api = { ...good };
}

describe("screens that read the API every 5 s", () => {
  beforeAll(() => ensureAppDom());
  beforeEach(async () => {
    await signOut();
    history.replaceState(null, "", "/cpanel/");
    dispatchEvent(new PopStateEvent("popstate"));
    await pass(50);
  });
  afterAll(async () => {
    await signOut();
    globalThis.fetch = originalFetch;
    vi.useRealTimers();
  });

  it.each([
    ["Logs", EVENTS, "Loading logs", "worker.deploy"],
    ["Observability", SERIES, "Loading metrics", "41"],
  ] as const)(
    "E1 %s keeps the first error on the screen until there is data",
    async (name, path, loading, data) => {
      api[path] = broken;
      await signIn();
      await SCREENS[name]();
      expect(text()).toContain(loading);
      await pass(1500);
      for (let step = 0; step < 40; step += 1) {
        expect(alerts()).toEqual(["store unavailable"]);
        expect(text()).not.toContain(loading);
        expect(skeletons()).toBe(0);
        await pass(500);
      }

      // Leaving and coming back does not bring the loading state either.
      await SCREENS.Workers();
      await pass(12_000);
      await SCREENS[name]();
      expect(alerts()).toEqual(["store unavailable"]);
      expect(text()).not.toContain(loading);

      api[path] = good[path];
      await pass(6000);
      expect(alerts()).toEqual([]);
      expect(text()).toContain(data);
    },
  );

  it("E1 Logs opens with the error that came while it was closed", async () => {
    await signIn();
    api[EVENTS] = () =>
      new Promise((_, fail) => setTimeout(fail, 500, new Error("store unavailable")));
    await SCREENS.Logs();
    expect(text()).toContain("Loading logs");
    await SCREENS.Workers();
    await pass(5000);
    await SCREENS.Logs();
    expect(alerts()).toEqual(["store unavailable"]);
    expect(text()).not.toContain("Loading logs");
  });

  it("E2 Overview shows that the numbers are loading, never 0", async () => {
    api[SERIES] = never;
    api[EVENTS] = never;
    await signIn();
    await pass(3000);
    const requests = card("Requests · 5 min");
    expect(requests.textContent).toBe("Requests · 5 min");
    expect(requests.querySelector('[data-slot="skeleton"]')).not.toBeNull();
    expect(text()).toContain("Loading metrics");
    expect(text()).toContain("Loading logs");
    expect(text()).not.toContain("No recent operational events.");
    expect(alerts()).toEqual([]);
  });

  it("E2 Overview shows 0 when the API says 0", async () => {
    api[SERIES] = json({ points: [] });
    api[EVENTS] = json({ events: [] });
    await signIn();
    expect(within(card("Requests · 5 min")).getByText("0")).toBeTruthy();
    expect(text()).toContain("No recent operational events.");
    expect(text()).not.toContain("Loading");
    expect(alerts()).toEqual([]);
  });

  it("E2 Overview shows the error of the first answer, and no number", async () => {
    api[SERIES] = broken;
    api[EVENTS] = json({ message: "events unavailable" }, 500);
    api[STATS] = json({ message: "stats unavailable" }, 500);
    api[SUMMARY] = json({ message: "summary unavailable" }, 500);
    await signIn();
    await pass(1500);
    for (let step = 0; step < 24; step += 1) {
      expect(alerts()).toEqual([
        "store unavailable · stats unavailable · summary unavailable",
        "events unavailable",
      ]);
      expect(card("Requests · 5 min").textContent).toBe("Requests · 5 minNo data");
      expect(card("Processes").textContent).toBe("ProcessesNo data");
      expect(text()).not.toContain("No recent operational events.");
      expect(text()).not.toContain("No disabled, degraded or failing versions");
      expect(text()).not.toContain("Loading");
      await pass(500);
    }
  });

  it.each([
    ["Overview", "41"],
    ["Observability", "41"],
    ["Logs", "worker.deploy"],
    ["Workers", "shop"],
  ] as const)(
    "E3 %s keeps the data with a notice while the whole API is down",
    async (name, data) => {
      await signIn();
      await SCREENS[name]();
      await pass(5100);
      expect(alerts()).toEqual([]);
      const before = Date.now();

      for (const path of Object.keys(api)) api[path] = down;
      await pass(12_000);
      const shown = screen.getByRole("alert");
      const said = shown.textContent;
      // The time is that of the last good answer, not of the failure.
      const times = Array.from({ length: 6 }, (_, back) => notice(before - back * 1000));
      expect(times).toContain(said);

      // Nothing changes at the next failures, so nothing is announced again.
      const changes = vi.fn();
      const observer = new MutationObserver(changes);
      observer.observe(shown, {
        characterData: true,
        childList: true,
        subtree: true,
      });
      for (let step = 0; step < 40; step += 1) {
        await pass(500);
        expect(screen.getByRole("alert")).toBe(shown);
        expect(shown.textContent).toBe(said);
        expect(text()).toContain(data);
      }
      observer.disconnect();
      expect(changes).not.toHaveBeenCalled();
      expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");

      api = { ...good };
      await pass(6000);
      expect(alerts()).toEqual([]);
      expect(text()).toContain(data);
    },
  );

  it.each([
    ["Overview", SERIES, "41"],
    ["Overview", EVENTS, "worker.deploy"],
    ["Overview", STATS, "2 active · 5 idle"],
    ["Overview", SUMMARY, "7 recent errors"],
    ["Overview", WORKERS, "shop@1.0.0"],
    ["Observability", SERIES, "41"],
    ["Observability", STATS, "2 active · 5 idle"],
    ["Observability", WORKERS, "2 active · 5 idle"],
    ["Logs", EVENTS, "worker.deploy"],
  ] as const)(
    "E3 %s keeps the data with a notice when only %s fails",
    async (name, path, data) => {
      await signIn();
      await SCREENS[name]();
      await pass(5100);
      api[path] = broken;
      await pass(12_000);
      const said = alerts();
      expect(said).toHaveLength(1);
      expect(said[0]).toMatch(/^Outdated data\. Last update: /);
      await pass(10_000);
      expect(alerts()).toEqual(said);
      expect(text()).toContain(data);

      api[path] = good[path];
      await pass(6000);
      expect(alerts()).toEqual([]);
      expect(text()).toContain(data);
    },
  );

  it("E3 the data has the notice while the browser is offline", async () => {
    await signIn();
    await pass(5100);
    dispatchEvent(new Event("offline"));
    await pass(6000);
    expect(alerts()).toHaveLength(1);
    expect(alerts()[0]).toMatch(/^Outdated data\. Last update: /);
    expect(text()).toContain("41");
    dispatchEvent(new Event("online"));
    await pass(6000);
    expect(alerts()).toEqual([]);
  });

  it("without observability:read, Overview and Workers leave out what it gives and do not ask for it", async () => {
    restrict();
    const asked = vi.mocked(globalThis.fetch);
    asked.mockClear();
    await signIn();
    await pass(12_000);

    expect(alerts()).toEqual([]);
    expect(card("Apps").textContent).toContain("1 routable version");
    expect(card("Worker versions").textContent).toContain("1");
    expect(text()).toContain("Access context");
    // No empty row above the cards: this profile has no page action.
    expect(
      document.querySelector('[data-slot="page-actions"]')?.parentElement?.className,
    ).toBe("hidden");
    expect(headers()).toEqual(["Worker"]);
    for (const left of [
      "Requests",
      "Processes",
      "Runtime capacity",
      "Health distribution",
      "Recent activity",
      "Highest request volume",
      "No data",
      "Loading",
    ])
      expect(text()).not.toContain(left);

    // Disabled versions and recent errors need only workers:read.
    expect(attention()).toEqual(["shop7 recent errors · UPSTREAM_503"]);
    expect(text()).toContain("Routing and recent errors.");
    expect(text()).not.toMatch(/health|capacity/i);

    // The row leads to a screen that this profile has.
    await click(screen.getByText("shop@1.0.0"));
    expect(screen.getByRole("heading", { name: "Applications" })).toBeTruthy();
    // Without observability:read the table keeps its three columns the
    // profile can fill; the runtime columns are not even there.
    expect(headers()).toEqual(["Application", "Status", "Live"]);
    for (const row of screen.getAllByRole("row"))
      expect(row.querySelectorAll("th, td")).toHaveLength(3);
    expect(text()).not.toMatch(/no recent visits|Visits/i);
    await pass(12_000);

    expect(alerts()).toEqual([]);
    const paths = asked.mock.calls.map(([input]) => new URL(String(input)).pathname);
    expect(paths.filter((path) => path === WORKERS).length).toBeGreaterThan(3);
    expect(
      paths.filter((path) =>
        [EVENTS, SERIES, STATS, ACCESS].includes(path),
      ),
    ).toEqual([]);
  });

  it("without observability:read, the items of Needs attention come and go, and lead to Workers", async () => {
    restrict();
    api[SUMMARY] = json({ summary: {} });
    await signIn();
    await pass(6000);
    expect(attention()).toBeNull();

    api[SUMMARY] = good[SUMMARY];
    api[WORKERS] = shopAndDisabledBlog;
    await pass(6000);
    expect(attention()).toEqual([
      "blog@2.0.0Version is not routable",
      "shop7 recent errors · UPSTREAM_503",
    ]);
    for (const item of ["blog@2.0.0", "shop"]) {
      await SCREENS.Overview();
      const found = screen.getAllByRole("button").find((button) =>
        button.querySelector("strong")?.textContent === item);
      await click(found as HTMLElement);
      expect(screen.getByRole("heading", { name: "Applications" })).toBeTruthy();
    }

    await SCREENS.Overview();
    api = { ...api, [SUMMARY]: json({ summary: {} }), [WORKERS]: good[WORKERS] };
    await pass(6000);
    expect(attention()).toBeNull();
    expect(alerts()).toEqual([]);
  });

  it("without observability:read, a failure of the recent errors is an error first and a notice later", async () => {
    restrict();
    api[SUMMARY] = broken;
    api[WORKERS] = shopAndDisabledBlog;
    await signIn();
    for (let step = 0; step < 24; step += 1) {
      expect(alerts()).toEqual(["store unavailable"]);
      expect(attention()).toEqual(["blog@2.0.0Version is not routable"]);
      await pass(500);
    }

    api[SUMMARY] = good[SUMMARY];
    await pass(6000);
    expect(alerts()).toEqual([]);
    expect(attention()).toHaveLength(2);

    api[SUMMARY] = broken;
    await pass(6000);
    const said = alerts();
    expect(said).toHaveLength(1);
    expect(said[0]).toMatch(/^Outdated data\. Last update: /);
    await pass(12_000);
    expect(alerts()).toEqual(said);
    expect(attention()).toHaveLength(2);

    api[SUMMARY] = good[SUMMARY];
    await pass(6000);
    expect(alerts()).toEqual([]);
  });

  it("with observability:read, Needs attention is the whole list and stays when it is empty", async () => {
    api[STATS] = json({
      pool: {},
      workers: [{ health: { status: "failing" }, name: "shop", queued: 4, version: "1.0.0" }],
    });
    api[WORKERS] = shopAndDisabledBlog;
    await signIn();
    expect(text()).toContain("Routing, passive health, recent errors and capacity pressure.");
    expect(attention()).toEqual([
      "blog@2.0.0Version is not routable",
      "shop@1.0.0Passive health is failing",
      "shop@1.0.04 queued · 0 rejected · 0 timed out",
      "shop7 recent errors · UPSTREAM_503",
    ]);
    await click(screen.getByText("7 recent errors · UPSTREAM_503"));
    expect(screen.getByRole("tab", { name: "Logs" }).getAttribute("aria-selected")).toBe("true");

    await SCREENS.Overview();
    await click(screen.getByText("Passive health is failing"));
    expect(screen.getByRole("heading", { name: "shop" })).toBeTruthy();

    await SCREENS.Overview();
    api = { ...good, [SUMMARY]: json({ summary: {} }) };
    await pass(6000);
    expect(attention()).toEqual([]);
    expect(text()).toContain("No disabled, degraded or failing versions");
  });

  it("Overview follows a permission that is taken away and given back", async () => {
    await signIn();
    expect(text()).toContain("2 active · 5 idle");
    restrict();
    await pass(6000);
    expect(alerts()).toEqual([]);
    expect(text()).not.toMatch(/41|2 active|worker\.deploy/);
    expect(attention()).toEqual(["shop7 recent errors · UPSTREAM_503"]);
    expect(card("Apps")).toBeTruthy();

    // What was read before does not come back while the new reads run.
    api = { ...good, [EVENTS]: never, [SERIES]: never };
    await pass(6000);
    expect(text()).toContain("2 active · 5 idle");
    expect(text()).not.toMatch(/41|worker\.deploy/);
    expect(text()).toContain("Loading logs");
  });

  it.each([
    ["Overview", SERIES, "41"],
    ["Overview", EVENTS, "worker.deploy"],
    ["Overview", STATS, "2 active"],
    ["Observability", SERIES, "41"],
    ["Observability", STATS, "2 active"],
    ["Logs", EVENTS, "worker.deploy"],
    ["Workers", STATS, "healthy"],
  ] as const)(
    "%s drops the data of %s and says why when the server refuses it",
    async (name, path, data) => {
      await signIn();
      await SCREENS[name]();
      expect(text()).toContain(data);
      for (const status of [401, 403]) {
        api[path] = json({ message: `refused ${status}` }, status);
        // The reason takes the place of the data at once, with no loading state.
        for (let step = 0; step < 24; step += 1) {
          await pass(250);
          expect(text()).not.toContain("Loading");
        }
        for (let step = 0; step < 10; step += 1) {
          await pass(500);
          expect(alerts()).toEqual([`refused ${status}`]);
          expect(text()).not.toContain(data);
        }
        // A failure of another kind does not bring the refused data back.
        api[path] = broken;
        await pass(8000);
        expect(alerts()).toEqual(["store unavailable"]);
        expect(text()).not.toContain(data);

        api[path] = good[path];
        await pass(6000);
        expect(alerts()).toEqual([]);
        expect(text()).toContain(data);
      }
    },
  );

  it.each(["Overview", "Observability", "Logs", "Workers"] as const)(
    "%s does not render again at equal answers after a failure",
    async (name) => {
      await signIn();
      await SCREENS[name]();
      await pass(5100);
      for (const path of Object.keys(api)) api[path] = down;
      await pass(8000);
      expect(alerts()).toHaveLength(1);
      api = { ...good };
      await pass(12_000);
      expect(alerts()).toEqual([]);

      const changes: MutationRecord[] = [];
      const observer = new MutationObserver((records) => changes.push(...records));
      observer.observe(document.body, {
        attributes: true,
        characterData: true,
        childList: true,
        subtree: true,
      });
      await pass(30_000);
      expect(changes).toHaveLength(0);

      // The screen is still alive: a different answer changes it.
      api[WORKERS] = json({ workers: [] });
      api[EVENTS] = json({ events: [] });
      api[SERIES] = json({ points: [] });
      await pass(6000);
      observer.disconnect();
      expect(changes.length).toBeGreaterThan(0);
    },
  );

  it.each([
    ["Logs", EVENTS, "Loading logs", "worker.deploy"],
    ["Observability", SERIES, "Loading metrics", "41"],
  ] as const)(
    "read timeout: %s shows an error 30 s after a first read without an answer",
    async (name, path, loading, data) => {
      api[path] = never;
      await signIn();
      await SCREENS[name]();
      await pass(29_000);
      expect(text()).toContain(loading);
      expect(alerts()).toEqual([]);
      await pass(1100);
      for (let step = 0; step < 80; step += 1) {
        expect(alerts()).toEqual([NO_ANSWER]);
        expect(text()).not.toContain(loading);
        await pass(500);
      }
      api[path] = good[path];
      await pass(36_000);
      expect(alerts()).toEqual([]);
      expect(text()).toContain(data);
    },
  );

  it.each([
    ["Overview", SERIES, "41"],
    ["Overview", WORKERS, "shop@1.0.0"],
    ["Overview", STATS, "2 active · 5 idle"],
    ["Observability", SERIES, "41"],
    ["Logs", EVENTS, "worker.deploy"],
  ] as const)(
    "read timeout: %s keeps its data with a notice when %s stops answering",
    async (name, path, data) => {
      await signIn();
      await SCREENS[name]();
      await pass(5100);
      api[path] = never;
      await pass(29_000);
      expect(alerts()).toEqual([]);
      await pass(6500);
      const said = alerts();
      expect(said).toHaveLength(1);
      expect(said[0]).toMatch(/^Outdated data\. Last update: /);
      expect(text()).toContain(data);
      await pass(40_000);
      expect(alerts()).toEqual(said);
      expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");

      api[path] = good[path];
      await pass(36_000);
      expect(alerts()).toEqual([]);
    },
  );

  it("read timeout: Files shows an error, never an empty folder", async () => {
    api[FILES] = never;
    await signIn();
    await open("/cpanel/workers/shop/1.0.0/files");
    expect(text()).toContain("Loading files");
    expect(text()).not.toContain("This folder is empty.");
    await pass(30_100);
    expect(alerts()).toEqual([NO_ANSWER]);
    expect(text()).not.toContain("Loading files");
    expect(text()).not.toContain("This folder is empty.");

    // The next visit gets the list, and an empty one is said to be empty.
    api[FILES] = json({ entries: [] });
    await SCREENS.Workers();
    await open("/cpanel/workers/shop/1.0.0/files");
    expect(alerts()).toEqual([]);
    expect(text()).toContain("This folder is empty.");
  });

  const SESSION = "/api/admin/session";
  const html = answer("<h1>Sign in</h1>", 200);
  /** The sign-in form reads `path` well, and the console that opens then does not. */
  function failAfterSignIn(path: string, failure: Answer) {
    let reads = 0;
    // The form reads the identity once; the lists only fail once they are read.
    api[path] = () => (path === SESSION && (reads += 1) === 1 ? good[path]() : failure());
  }
  const heading = () => screen.queryByRole("heading", { name: "Overview" });
  const FAILURES = [
    ["never answers", never, 31_000, NO_ANSWER],
    ["is out of reach", down, 1500, "Failed to fetch"],
    ["answers 500", broken, 1500, "store unavailable"],
    ["answers 503 with HTML", answer("<h1>503</h1>", 503), 1500, "503 "],
    ["answers 200 with HTML", html, 1500, "The answer did not come from EdgeR."],
    ["answers 200 with another JSON", json({ status: "ok" }), 1500, "The answer did not come from EdgeR."],
    ["answers 200 with null", json(null), 1500, "The answer did not come from EdgeR."],
  ] as const;
  const FIRST_LOADS = [SESSION, WORKERS].flatMap((path) =>
    FAILURES.map(([what, failure, wait, said]) => [path, what, failure, wait, said] as const),
  );

  it.each(FIRST_LOADS)(
    "first load: %s %s, and the session stays until the console opens",
    async (path, _what, failure, wait, said) => {
      failAfterSignIn(path, failure);
      await signIn();
      // A form that waits for the same read says nothing more before its limit.
      await pass(wait * 2);
      for (let step = 0; step < 20; step += 1) {
        expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");
        expect(alerts().map((text) => text?.trim())).toEqual([said.trim()]);
        expect(text()).toContain("The console did not open");
        expect(text()).not.toMatch(/Admin access|Restoring session|No workers|0 routable/);
        await pass(500);
      }
      api[path] = good[path];
      await click(screen.getByRole("button", { name: "Try again" }));
      await pass(1000);
      expect(heading()).toBeTruthy();
      expect(alerts()).toEqual([]);
      expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");
    },
  );

  it.each([SESSION, WORKERS])(
    "first load: the console opens by itself when %s answers again",
    async (path) => {
      failAfterSignIn(path, broken);
      await signIn();
      await pass(3000);
      expect(alerts()).toEqual(["store unavailable"]);
      api[path] = good[path];
      await pass(8000);
      expect(heading()).toBeTruthy();
      expect(alerts()).toEqual([]);
    },
  );

  it.each([SESSION, WORKERS])(
    "first load: Try again does not wait for an attempt on %s that has no answer",
    async (path) => {
      failAfterSignIn(path, broken);
      await signIn();
      await pass(3000);
      api[path] = never;
      await pass(6000);
      await click(screen.getByRole("button", { name: "Try again" }));
      expect(screen.getByRole("status").textContent).toBe("Trying again…");
      expect(alerts()).toEqual(["store unavailable"]);
      api[path] = good[path];
      await click(screen.getByRole("button", { name: "Try again" }));
      await pass(500);
      expect(heading()).toBeTruthy();
    },
  );

  it("first load: Log out leaves for the sign-in page and forgets the session", async () => {
    failAfterSignIn(SESSION, broken);
    await signIn();
    await pass(3000);
    await click(screen.getByRole("button", { name: "Log out" }));
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
    expect(text()).toContain("Admin access");
    expect(alerts()).toEqual([]);
    api = { ...good };
    await signIn();
    expect(heading()).toBeTruthy();
  });

  it.each([
    [SESSION, 401],
    [SESSION, 403],
    [WORKERS, 401],
    [WORKERS, 403],
  ])("first load: %s refuses the credential with %i, and the sign-in page says why", async (path, status) => {
    failAfterSignIn(path, broken);
    await signIn();
    await pass(3000);
    expect(alerts()).toEqual(["store unavailable"]);
    api[path] = json({ message: "refused" }, status);
    await pass(8000);
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
    expect(text()).toContain("Admin access");
    expect(alerts()).toEqual(["Sign in again. EdgeR refused your credential."]);
    api = { ...good };
    await signIn();
    expect(heading()).toBeTruthy();
  });

  it.each([401, 403])(
    "first load: the form does not take a credential whose list is refused with %i",
    async (status) => {
      api[WORKERS] = json({ message: "refused" }, status);
      await signIn();
      await pass(8000);
      expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
      expect(text()).toContain("Admin access");
      expect(alerts()).toEqual([status === 401 ? "Invalid token." : "refused"]);
      expect(screen.getByLabelText("Token")).toHaveProperty("value", "root-key");
      await click(screen.getByRole("button", { name: "Sign in with token" }));
    },
  );

  it("first load: a password that became temporary is asked for, without a storm of reads", async () => {
    api[WORKERS] = broken;
    await signIn();
    await pass(2000);
    // The list says it, also when asked once more, and the identity cannot be read then.
    let refusals = 0;
    let told = false;
    let reads = 0;
    api[WORKERS] = () => {
      told = (refusals += 1) === 2;
      return json({ message: "password change required" }, 403)();
    };
    api[SESSION] = () => {
      if (told) reads += 1;
      return (told ? broken : good[SESSION])();
    };
    for (let step = 0; step < 100 && !told; step += 1) await pass(100);
    expect(told).toBe(true);
    await pass(4000);
    // One read and its retry, not one after another.
    expect(reads).toBe(2);
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");
    expect(alerts()).toEqual(["store unavailable"]);

    api[SESSION] = json({
      mustChangePassword: true,
      principal: { isRoot: true, name: "root", role: "admin" },
    });
    await pass(8000);
    expect(text()).toContain("Set a new password");
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");

    // The screen of the change stays when the server stops answering.
    api[SESSION] = down;
    await pass(40_000);
    expect(text()).toContain("Set a new password");
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");
    await click(screen.getByRole("button", { name: "Log out" }));
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
  });

  it("the p95 is the one of the window, the same in Overview and Observability", async () => {
    await signIn();
    const points = [
      { durationP95Ms: 90, errorCount: 0, requestCount: 4, startMs: 0 },
      { durationP95Ms: 0, errorCount: 0, requestCount: 1, startMs: 15_000 },
    ];
    api[SERIES] = json({ durationP95Ms: 38, points });
    await SCREENS.Overview();
    await pass(6000);
    expect(text()).toContain("38 ms p95");
    // An app without visits has no latency, and 0 ms would be one.
    const row = screen.getAllByRole("row").find((line) => line.textContent?.includes("shop@1.0.0"));
    expect(within(row!).queryByText("0 ms")).toBeNull();
    await SCREENS.Observability();
    await pass(6000);
    const card = screen.getByRole("group", { name: "P95 latency" });
    expect(card.textContent).toContain("38 ms");
    expect(card.textContent).toContain("Five-minute local window");
  });

  it("the logs without a duration go last, whatever the order", async () => {
    await signIn();
    const event = (id: number, kind: string, durationMs: number | null) => ({
      atMs: id, durationMs, id, kind, level: "info",
    });
    api[EVENTS] = json({
      events: [event(1, "fast", 5), event(2, "none", null), event(3, "slow", 90), event(4, "zero", 0)],
    });
    await SCREENS.Logs();
    await pass(6000);
    const order = () =>
      screen
        .getAllByRole("row")
        .map((line) => /fast|none|slow|zero/.exec(line.textContent ?? "")?.[0])
        .filter(Boolean);
    const header = () => screen.getByRole("button", { name: "Duration" });
    await click(header());
    expect(order()).toEqual(["zero", "fast", "slow", "none"]);
    await click(header());
    expect(order()).toEqual(["slow", "fast", "zero", "none"]);
  });

  it("Files has a button that reads again after an error", async () => {
    await signIn();
    api[FILES] = broken;
    await open("/cpanel/workers/shop/1.0.0/files");
    await pass(1500);
    expect(alerts()).toEqual(["store unavailable"]);
    api[FILES] = json({ entries: [{ kind: "file", name: "index.ts", size: 3 }] });
    await click(screen.getByRole("button", { name: "Try again" }));
    await pass(500);
    expect(alerts()).toEqual([]);
    expect(text()).toContain("index.ts");
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  const NOWHERE = "An administrator can grant it.";
  // The sentence a credential missing `permission` reads, with the name and
  // the code the console shows (EDG-221).
  const missing = (permission: string) =>
    `This account does not have the ${permissionPhrase("en-US", permission)} permission. ${NOWHERE}`;
  const tabs = () => screen.queryAllByRole("tab").map((tab) => tab.textContent);

  it.each([
    ["/cpanel/observability", "observability:read", SERIES],
    ["/cpanel/observability/logs", "observability:read", EVENTS],
    ["/cpanel/workers/shop/1.0.0/observability", "observability:read", SERIES],
    ["/cpanel/workers/shop/1.0.0/logs", "observability:read", EVENTS],
    ["/cpanel/workers/shop/1.0.0/files", "files:read", FILES],
    ["/cpanel/keys", "keys:manage", KEYS],
  ] as const)(
    "missing permission: %s says that %s is missing and asks for nothing",
    async (path, permission, route) => {
      const asked = vi.mocked(globalThis.fetch);
      const reads = () =>
        asked.mock.calls.filter(
          ([input]) => new URL(String(input)).pathname === route,
        ).length;
      const all = ["files:read", "keys:manage", "observability:read"];
      allow("workers:read", ...all.filter((name) => name !== permission));
      await signIn();
      await SCREENS.Workers();
      asked.mockClear();
      await open(path);
      await pass(12_000);
      expect(text()).toContain(missing(permission));
      expect(text().split(NOWHERE)).toHaveLength(2);
      expect(alerts()).toEqual([]);
      expect(text()).not.toMatch(/Loading|No data|No events|folder is empty|New API key/);
      expect(reads()).toBe(0);

      // Given the permission, the same screen opens and reads.
      allow("workers:read", ...all);
      await pass(6000);
      expect(text()).not.toContain(NOWHERE);
      expect(reads()).toBeGreaterThan(0);
    },
  );

  it("missing permission: without workers:read the console opens, and says what is missing", async () => {
    allow("observability:read", "keys:manage");
    api[WORKERS] = api[SUMMARY] = json({ code: "FORBIDDEN", message: "permission required" }, 403);
    api[KEYS] = json({ keys: [] });
    const asked = vi.mocked(globalThis.fetch);
    asked.mockClear();
    await signIn();
    await pass(6000);
    expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");
    expect(text()).toContain(missing("workers:read"));
    expect(alerts()).toEqual([]);
    expect(screen.queryByRole("button", { name: "Applications" })).toBeNull();
    expect(
      asked.mock.calls.filter(([input]) => new URL(String(input)).pathname.startsWith(WORKERS)),
    ).toEqual([]);
    await SCREENS.Observability();
    await pass(500);
    expect(text()).toContain("P95 latency");
    expect(text()).not.toContain(NOWHERE);
  });

  it("missing permission: without workers:read the files of a version still open", async () => {
    allow("files:read", "files:write", "files:delete");
    api[WORKERS] = api[SUMMARY] = json({ code: "FORBIDDEN", message: "permission required" }, 403);
    api[FILES] = json({ entries: [{ kind: "file", name: "index.ts", size: 3 }] });
    await signIn();
    await open("/cpanel/workers/shop/1.0.0/files");
    await pass(500);
    expect(text()).toContain("index.ts");
    expect(alerts()).toEqual([]);
  });

  it.each([
    [["files:read", "observability:read"], ["Files", "Observability", "Logs", "Environment"]],
    [["files:read"], ["Files", "Environment"]],
    // (EDG-221) The Secrets tab left the version: reading secrets belongs to
    // the app, so a secrets-only credential has no tab of a version.
    [["secrets:read"], []],
    [["observability:read"], ["Observability", "Logs"]],
    [[], []],
  ])("missing permission: with %j an app has the tabs %j", async (permissions, names) => {
    allow("workers:read", ...permissions);
    await signIn();
    await open("/cpanel/workers/shop/1.0.0/logs");
    expect(screen.getByRole("heading", { name: "shop" })).toBeTruthy();
    expect(tabs()).toEqual(names);
  });

  // (EDG-221) The old address of the Secrets tab of a version opens the
  // app's Data and secrets tab, and the address in the bar says so.
  it("the old address of a version's Secrets opens the app's Data tab", async () => {
    allow("workers:read", "secrets:read");
    api["/api/admin/workers/shop/secrets"] = json([]);
    await signIn();
    await open("/cpanel/workers/shop/1.0.0/secrets");
    await pass(500);
    expect(window.location.pathname).toBe("/cpanel/workers/shop/data");
    expect(tabs()).toContain("Data and secrets");
    await pass(500);
    expect(text()).toContain("This app has no secrets.");
  });

  // (EDG-221) The Data tab opens with either of the two reads its cards
  // need: without both, it is there, off, and says which ones.
  it("keeps the Data tab off for a credential that can read neither card", async () => {
    allow("workers:read");
    await signIn();
    await open("/cpanel/workers/shop/deployments");
    await pass(500);
    const tab = screen.getByRole("tab", { name: "Data and secrets" });
    expect(
      tab.hasAttribute("disabled") || tab.getAttribute("aria-disabled") === "true",
    ).toBe(true);
    expect(text()).toContain(
      `Needs ${permissionPhrase("en-US", "files:read")} or ${permissionPhrase("en-US", "secrets:read")}.`,
    );
  });

  it.each(["files:read", "secrets:read"])("opens the Data tab with %s alone", async (permission) => {
    allow("workers:read", permission);
    await signIn();
    await open("/cpanel/workers/shop/deployments");
    await pass(500);
    const tab = screen.getByRole("tab", { name: "Data and secrets" });
    expect(tab.getAttribute("aria-disabled")).not.toBe("true");
    expect(tab.hasAttribute("disabled")).toBe(false);
    expect(tab.getAttribute("title")).toBeNull();
  });

  const USERS = "/api/admin/users";
  const SETTINGS = "/api/admin/settings";
  const READ_ONCE = [
    [
      "API Keys",
      KEYS,
      { keys: [{ createdAt: 1, id: 1, keyPrefix: "egk_ab", name: "deployer", namespaces: ["*"], permissions: ["workers:read"], role: "operator", workers: ["*"] }] },
      "deployer",
      "Could not load API keys.",
      "Loading API keys",
    ],
    [
      "Users",
      USERS,
      { users: [{ createdAt: 1, disabled: false, id: 2, isRoot: false, lastLoginAt: null, manageable: true, mustChangePassword: false, namespaces: ["*"], permissions: ["workers:read"], role: "operator", username: "olivia", workers: ["*"] }] },
      "olivia",
      "store unavailable",
      "Loading users",
    ],
    [
      "Settings",
      SETTINGS,
      { loginMaxFailures: 5, loginWindowSeconds: 300, passwordEnabled: true, passwordMaxLength: 64, passwordMinLength: 8, runtimeVersion: "0.9.1", sessionTtlSeconds: 86_400, tenantRoutingEnabled: false, weightedRoutingEnabled: false },
      "0.9.1",
      "The settings could not be read.",
      "Loading settings",
    ],
  ] as const;
  const visit = async (name: string) => {
    await click(screen.getByRole("button", { name }));
    await pass(500);
  };
  const tryAgain = () => screen.queryByRole("button", { name: "Try again" });

  it.each(READ_ONCE)(
    "read once: %s keeps its data with a notice and a button when a new read fails",
    async (name, path, body, data) => {
      api[path] = json(body);
      await signIn();
      const before = Date.now();
      await visit(name);
      expect(text()).toContain(data);
      expect(alerts()).toEqual([]);
      expect(tryAgain()).toBeNull();

      // A later visit reads again.
      await SCREENS.Overview();
      await pass(12_000);
      api[path] = broken;
      await visit(name);
      await pass(1500);
      const times = [0, 1000].map((later) => notice(before + later));
      const said = alerts();
      expect(said).toHaveLength(1);
      expect(times).toContain(said[0]);
      expect(text()).toContain(data);
      expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");

      // Another failure changes nothing.
      await click(tryAgain() as HTMLElement);
      await pass(1500);
      expect(alerts()).toEqual(said);
      expect(text()).toContain(data);

      api[path] = json(body);
      await click(tryAgain() as HTMLElement);
      await pass(500);
      expect(alerts()).toEqual([]);
      expect(tryAgain()).toBeNull();
      expect(text()).toContain(data);
    },
  );

  it.each(READ_ONCE)(
    "read once: %s says why it has nothing to show, and reads again on request",
    async (name, path, body, data, failure, loading) => {
      api[path] = broken;
      await signIn();
      await visit(name);
      expect(text()).toContain(loading);
      await pass(1500);
      expect(alerts()).toEqual([failure]);
      expect(text()).not.toContain(loading);
      expect(text()).not.toMatch(/No API keys|No additional users/);
      api[path] = json(body);
      await click(tryAgain() as HTMLElement);
      await pass(500);
      expect(alerts()).toEqual([]);
      expect(text()).toContain(data);
    },
  );

  it.each(READ_ONCE)(
    "read once: %s forgets its data when the server refuses it, and a refused credential ends the session",
    async (name, path, body, data, failure) => {
      api[path] = json(body);
      await signIn();
      await visit(name);
      expect(text()).toContain(data);
      await SCREENS.Overview();
      await pass(12_000);
      api[path] = json({ message: "store unavailable" }, 403);
      await visit(name);
      await pass(1500);
      expect(alerts()).toEqual([failure]);
      expect(text()).not.toContain(data);
      expect(sessionStorage.getItem(SESSION_KEY)).toBe("root-key");

      for (const route of Object.keys(api)) api[route] = json({ message: "unauthorized" }, 401);
      await pass(8000);
      expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
      expect(screen.getByRole("button", { name: "Sign in with token" })).toBeTruthy();
    },
  );

  it("a credential that the server refuses still ends the session", async () => {
    await signIn();
    // A proxy in front may refuse with HTML.
    api["/api/admin/session"] = answer("<h1>401</h1>", 401);
    await pass(8000);
    expect(sessionStorage.getItem(SESSION_KEY)).toBeNull();
    expect(screen.getByRole("button", { name: "Sign in with token" })).toBeTruthy();
  });

  it("data that the credential may no longer read does not stay", async () => {
    await signIn();
    expect(text()).toContain("2 active · 5 idle");
    api[STATS] = json({ message: "missing permission" }, 403);
    await pass(6000);
    expect(text()).not.toContain("2 active · 5 idle");
    expect(alerts()).toEqual(["missing permission"]);
  });
});
