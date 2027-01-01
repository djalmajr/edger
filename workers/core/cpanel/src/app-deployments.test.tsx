import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app. Story (EDG-221): the
// Deployments screen shows the version answering the visits, when and by whom
// it went live, and the history to go back to — and keeps the versions when
// the history cannot be read.
vi.useFakeTimers({ now: new Date("2027-01-01T12:00:00Z") });

const { act, fireEvent, screen, within } = await import("@testing-library/react");
const { SESSION_KEY } = await import("./lib/api");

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

const DEPLOYMENTS = "/api/admin/workers/shop/deployments";

const root = { isRoot: true, name: "root", role: "admin" };
let principal: Record<string, unknown> = root;
const worker = (version: string) => ({
  kind: "fetch",
  name: "shop",
  origin: "user",
  source: "user",
  status: "enabled",
  version,
  visibility: "public",
});
let workers: unknown[] = [worker("2.0.0"), worker("1.0.0")];

const published = (over: Record<string, unknown>) => ({
  action: "published",
  actor: { kind: "user", name: "ana" },
  at: "2027-01-01T09:00:00Z",
  default: null,
  installed: true,
  note: null,
  previousDefault: null,
  version: null,
  via: "console",
  ...over,
});

// The pages the test controls: the newest page and its status, the older one
// asked only with the `before` the server named, and whether the first
// request stays waiting until the test answers it.
let page: unknown = {};
let pageOld: unknown = {};
let pageStatus = 200;
let holdPage = false;
let answerPage: ((body: unknown, status?: number) => void) | null = null;
let asked: string[] = [];
let answerOther: (() => void) | null = null;
let holdPromote = false;
let weighted = false;
let answerPromote: (() => void) | null = null;

const pageNow = () => ({
  defaultVersion: "2.0.0",
  deployments: [
    published({
      default: "2.0.0",
      id: 5,
      note: "hotfix",
      previousDefault: "1.0.0",
      version: "2.0.0",
    }),
    published({
      actor: { kind: "key", name: "ci" },
      at: "2026-12-20T10:00:00Z",
      id: 2,
      version: "1.0.0",
      via: "api",
    }),
    published({
      at: "2026-12-10T10:00:00Z",
      id: 1,
      installed: false,
      version: "0.9.0",
    }),
  ],
  name: "shop",
  next: null,
  unrecorded: [],
});

const routes: Record<string, Answer> = {
  "/api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "/api/admin/observability/events": json({ events: [] }),
  "/api/admin/observability/series": json({ partialWindow: false, points: [] }),
  "/api/admin/routing-policy": json({ policy: null }),
  "/api/admin/session": (init) =>
    json({
      mustChangePassword: false,
      principal,
      tenantRoutingEnabled: false,
      weightedRoutingEnabled: weighted,
    })(init),
  "/api/admin/workers": (init) => json({ workers })(init),
  "/api/admin/workers/error-summary": json({ summary: {} }),
  "/api/admin/workers/shop/promote": (init) => {
    const answer = json({
      name: "shop",
      retired: ["0.9.0"],
      version: "1.0.0",
    })(init) as Response;
    return holdPromote
      ? new Promise<Response>((done) => (answerPromote = () => done(answer)))
      : answer;
  },
  "/metrics/stats": json({
    pool: {},
    workers: [
      { health: { status: "healthy" }, name: "shop", version: "2.0.0" },
    ],
  }),
};

globalThis.fetch = vi.fn(
  async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input));
    if (url.pathname === DEPLOYMENTS) {
      asked.push(url.searchParams.toString());
      if (holdPage && answerPage === null)
        return new Promise<Response>((done) => {
          answerPage = (body, status = 200) =>
            done(json(body, status)(init) as Response);
        });
      return json(url.searchParams.has("before") ? pageOld : page, pageStatus)(
        init,
      );
    }
    if (url.pathname === "/api/admin/workers/other/deployments")
      return new Promise<Response>((done) => {
        answerOther = () =>
          done(
            json({
              defaultVersion: "7.0.0",
              deployments: [],
              name: "other",
              next: null,
              unrecorded: ["7.0.0"],
            })(init) as Response,
          );
      });
    const route = routes[url.pathname];
    return route ? route(init) : json({})(init);
  },
) as typeof fetch;

localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
sessionStorage.setItem(SESSION_KEY, "root-key");
await import("./main");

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

// Reads the runtime and every screen query again, as the header button does.
async function reload() {
  await click(screen.getByRole("button", { name: "Refresh" }));
  await pass(600);
}

const openDeployments = () => open("/cpanel/workers/shop/deployments");
const cardNamed = (name: string) => {
  const title = screen.getByText(name);
  const card = title.closest('[data-slot="card"]');
  if (!card) throw new Error(`no card named ${name}`);
  return card as HTMLElement;
};

describe("Deployments screen", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  beforeEach(async () => {
    // Whatever a previous test left waiting gets its answer first: the
    // screen must start each test without a read in flight.
    answerPage?.(page);
    await pass(200);
    principal = root;
    workers = [worker("2.0.0"), worker("1.0.0")];
    page = pageNow();
    pageOld = { ...pageNow(), deployments: [], next: null };
    pageStatus = 200;
    holdPage = false;
    answerPage = null;
    asked = [];
    holdPromote = false;
    weighted = false;
    answerPromote = null;
  });

  // The first test reads the route for the first time: no answer of this
  // screen is cached yet, so the 503 below IS the first load.
  it("keeps the versions with their buttons when the history cannot be read", async () => {
    pageStatus = 503;
    page = { code: "DEPLOYMENTS_UNAVAILABLE" };
    await openDeployments();
    // The query insists its three reads before the screen believes it.
    await pass(9000);
    expect(text()).toContain("The deployment history could not be read.");
    expect(text()).toContain("The installed versions are listed below");
    // Never an empty history: the versions of the runtime are there, each
    // with its button, and the version answering comes from the runtime too.
    const history = cardNamed("History");
    expect(history.textContent).toContain("1.0.0");
    expect(history.textContent).not.toContain("No other version");
    expect(
      within(history).getByRole("button", { name: "Go back to this one" }),
    ).toBeTruthy();
    expect(cardNamed("Live now").textContent).toContain("2.0.0");
    // Without the store's row there is no suggested version to go back to.
    expect(screen.queryByRole("button", { name: "Go back to 1.0.0" })).toBeNull();
  }, 30000);

  it("shows that the history is loading, then the live version and the rest", async () => {
    holdPage = true;
    await openDeployments();
    await reload();
    expect(
      screen.getByRole("status", { name: "Loading deployments…" }),
    ).toBeTruthy();
    expect(screen.queryByText("Live now")).toBeNull();
    expect(asked[0]).toContain("limit=100");
    answerPage?.(pageNow());
    await pass(200);

    const live = cardNamed("Live now");
    expect(live.textContent).toContain("2.0.0");
    // The health of the version answering, and when and by whom it went
    // live: the row of the store that took it there.
    expect(live.textContent).toContain("healthy");
    expect(live.textContent).toContain("hotfix");
    expect(live.textContent).toContain("by ana, Console");
    expect(
      live.querySelector('time[datetime="2027-01-01T09:00:00Z"]'),
    ).toBeTruthy();
    expect(
      within(live).getByRole("button", { name: "Go back to 1.0.0" }),
    ).toBeTruthy();

    // One line per other version: 1.0.0 installed with its button, 0.9.0
    // removed saying so.
    const history = cardNamed("History");
    expect(history.textContent).toContain("by key ci, API");
    expect(history.textContent).toContain("Package removed");
    expect(
      within(history).getAllByRole("button", { name: "Go back to this one" }),
    ).toHaveLength(1);
    expect(history.textContent).not.toContain("No other version");
  }, 30000);

  it("goes back with the confirmation of the list, retired versions and all", async () => {
    await openDeployments();
    const readsBefore = asked.length;
    await click(screen.getByRole("button", { name: "Go back to 1.0.0" }));
    const dialog = screen.getByRole("dialog");
    expect(text()).toContain("Go back to 1.0.0?");
    expect(text()).toContain(
      "2.0.0 stops answering and stays installed. The data do not go back: they stay as they are now.",
    );
    holdPromote = true;
    await click(within(dialog).getByRole("button", { name: "Go back" }));
    // While the change runs, nothing else of the page starts another one.
    const off = (name: string) =>
      screen
        .getAllByRole("button", { hidden: true, name })
        .every((button) => button.hasAttribute("disabled"));
    expect(off("Go back to 1.0.0")).toBe(true);
    expect(off("Go back to this one")).toBe(true);
    expect(off("Worker actions")).toBe(true);
    answerPromote?.();
    await pass(600);
    expect(text()).toContain("shop@1.0.0 is the default version now.");
    expect(text()).toContain("Older versions disabled: 0.9.0.");
    // The history and the runtime were read again after the change.
    expect(asked.length).toBeGreaterThan(readsBefore);
    expect(screen.queryByRole("dialog")).toBeNull();
  }, 30000);

  it("says what a version-less installation and an empty history mean", async () => {
    // Only the live version is installed, and the history has only its row.
    workers = [worker("2.0.0")];
    page = {
      ...pageNow(),
      deployments: [
        published({ default: "2.0.0", id: 5, version: "2.0.0" }),
      ],
    };
    await openDeployments();
    await reload();
    expect(cardNamed("History").textContent).toContain("No other version");
    expect(cardNamed("Live now").textContent).toContain("2.0.0");
    // previousDefault null on a first install: nowhere to go back to.
    expect(screen.queryByRole("button", { name: "Go back to 1.0.0" })).toBeNull();

    // Nothing installed and no default: the card says nobody answers.
    workers = [];
    page = {
      defaultVersion: null,
      deployments: [],
      name: "shop",
      next: null,
      unrecorded: [],
    };
    await reload();
    expect(cardNamed("Live now").textContent).toContain(
      "No version answers the visits",
    );
  }, 30000);

  it("appends the older page under the button, unrecorded last, focus kept", async () => {
    page = {
      ...pageNow(),
      deployments: [
        published({ default: "2.0.0", id: 5, previousDefault: null, version: "2.0.0" }),
      ],
      next: 2,
    };
    pageOld = {
      defaultVersion: "2.0.0",
      deployments: [
        published({
          actor: { kind: "user", name: "ana" },
          at: "2026-12-15T10:00:00Z",
          id: 2,
          version: "1.0.0",
        }),
      ],
      name: "shop",
      next: null,
      unrecorded: ["0.8.0"],
    };
    await openDeployments();
    await reload();
    const history = cardNamed("History");
    // The installed version is there to go back to, without a time: its
    // publication may be in an older page.
    expect(history.textContent).toContain("1.0.0");
    expect(history.textContent).not.toContain("Published before");
    await click(within(history).getByRole("button", { name: "Show older" }));
    expect(asked.some((search) => search.includes("before=2"))).toBe(true);
    // The older publication joined, and the version from before the history
    // is the last line, without a time.
    expect(history.textContent).toContain("by ana, Console");
    expect(history.textContent).toContain("Published before the history began");
    expect(history.textContent!.lastIndexOf("0.8.0")).toBeGreaterThan(
      history.textContent!.lastIndexOf("1.0.0"),
    );
    // The focus stayed in the list, not on the button that moved away.
    const older = screen.getByText("0.8.0");
    expect(document.activeElement?.contains(older)).toBe(true);
  }, 30000);

  it("shows nothing of an app in the page of another one", async () => {
    await openDeployments();
    await reload();
    // A dialog and the older pages are of this app too.
    await click(screen.getByRole("button", { name: "Go back to 1.0.0" }));
    expect(screen.getByRole("dialog")).toBeTruthy();
    await open("/cpanel/workers/other/deployments");
    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe("other");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(
      screen.getByRole("status", { name: "Loading deployments…" }),
    ).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Go back/ })).toBeNull();
    expect(text()).not.toContain("hotfix");
    answerOther?.();
    await pass(200);
    expect(cardNamed("Live now").textContent).toContain("7.0.0");
  }, 30000);

  it("keeps the Settings of the app with routing off (EDG-221)", async () => {
    await open("/cpanel/workers/shop/settings");
    await reload();
    // Off: the tab is there, the address stays on the Settings screen, and
    // only the routing card of the screen follows the flag.
    const tab = screen.getByRole("tab", { name: "Settings" });
    expect(tab.getAttribute("aria-selected")).toBe("true");
    expect(screen.queryByText("Live now")).toBeNull();
    expect(screen.queryByText("Routing policy")).toBeNull();

    weighted = true;
    workers = [worker("1.9.0"), worker("1.10.0")];
    await pass(6000);
    await reload();
    expect(screen.getByText("Routing policy")).toBeTruthy();
    // The newest version first, as in the history.
    await click(
      screen.getByRole("checkbox", {
        name: /Distribute sessions across versions/,
      }),
    );
    expect(
      screen
        .getAllByRole("checkbox")
        .slice(1)
        .map((box) => (box as HTMLInputElement).labels?.[0]?.textContent),
    ).toEqual(["1.10.0", "1.9.0"]);
  }, 30000);

  it("says why nobody goes back to an internal version", async () => {
    workers = [
      worker("2.0.0"),
      { ...worker("1.0.0"), visibility: "internal" },
    ];
    await openDeployments();
    await reload();
    const button = within(cardNamed("History")).getByRole("button", {
      name: "Go back to this one",
    });
    expect(button.getAttribute("aria-disabled")).toBe("true");
    const reason = button.getAttribute("aria-describedby") ?? "";
    expect(document.getElementById(reason)?.textContent).toBe(
      "Internal version",
    );
  }, 30000);

  // (EDG-221) The menu of a version lost Secrets, which moved to the app,
  // and gained Environment, which is of the version.
  it("offers Environment, not Secrets, in the menu of a version", async () => {
    await openDeployments();
    await reload();
    await click(
      within(cardNamed("Live now")).getByRole("button", {
        name: "Worker actions",
      }),
    );
    const items = screen
      .getAllByRole("menuitem")
      .map((item) => item.textContent ?? "");
    expect(items.some((item) => item.includes("Environment"))).toBe(true);
    expect(items.some((item) => item.includes("Secrets"))).toBe(false);
  }, 30000);

  it("is the first screen for a key that only reads the workers", async () => {
    principal = {
      isRoot: false,
      keyPrefix: "egk_",
      name: "svc",
      permissions: ["workers:read"],
      role: "user",
    };
    await open("/cpanel/workers");
    // The runtime query reads the session again on its interval.
    await pass(6000);
    await openDeployments();
    // The screen itself needs only workers:read.
    expect(cardNamed("Live now").textContent).toContain("2.0.0");
    // Without observability:read the health is not drawn and the Metrics tab
    // is there, disabled, saying why in its accessible description.
    expect(within(cardNamed("Live now")).queryByText("healthy")).toBeNull();
    const metrics = screen.getByRole("tab", { name: "Metrics" });
    expect(
      metrics.hasAttribute("disabled") ||
        metrics.getAttribute("aria-disabled") === "true",
    ).toBe(true);
    expect(text()).toContain(
      'This account does not have the "View metrics and logs" (observability:read) permission',
    );
    // It may not change the version: the buttons are there, off, with the
    // reason, and a click opens nothing.
    const back = screen.getAllByRole("button", { name: /^Go back to/ });
    expect(back).toHaveLength(2);
    for (const button of back) {
      expect(button.getAttribute("aria-disabled")).toBe("true");
      const reason = button.getAttribute("aria-describedby") ?? "";
      expect(document.getElementById(reason)?.textContent).toContain(
        "workers:promote",
      );
      await click(button);
    }
    expect(screen.queryByRole("dialog")).toBeNull();
    // The menu has only what the key may do.
    await click(
      within(cardNamed("Live now")).getByRole("button", {
        name: "Worker actions",
      }),
    );
    expect(
      screen.getAllByRole("menuitem").map((item) => item.textContent),
    ).toEqual(["Open this versionNo public address leads to this version."]);
  }, 30000);
});
