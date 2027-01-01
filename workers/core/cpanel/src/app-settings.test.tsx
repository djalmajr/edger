import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app. Story (EDG-221): the
// Settings screen of an app — the General rows, the scheduled tasks the
// manifest keeps, and the Danger zone that takes the whole app off the air
// or removes it. The tab is open with `workers:read` alone.
// The times on the screen are of the person: the same one in every machine.
process.env.TZ = "UTC";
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

const root = { isRoot: true, name: "root", role: "admin" };
let principal: Record<string, unknown> = root;

const worker = (version: string, extra: Record<string, unknown> = {}) => ({
  address: { path: `/shop/${version}` },
  kind: "fetch",
  limits: { memoryMb: 128, timeoutMs: 30000 },
  name: "shop",
  origin: "user",
  source: "user",
  status: "enabled",
  visibility: "public",
  ...extra,
  version,
});
let workers: unknown[] = [
  worker("2.0.0", { defaultVersion: "2.0.0" }),
  worker("1.0.0"),
];

// The cron answer and the deployment page the Settings screen reads.
let cron: unknown = { enabled: true, jobs: [] };
let page: unknown = {
  defaultVersion: "2.0.0",
  deployments: [],
  name: "shop",
  next: null,
  unrecorded: [],
};

/** `METHOD path?query` of every write, oldest first. */
let writes: string[] = [];
let deleteAnswer: unknown = { secrets: "deleted", versions: [] };
let deleteStatus = 200;

const job = (extra: Record<string, unknown>) => ({
  method: "GET",
  nextRunAt: null,
  path: "/tick",
  schedule: "@every 30s",
  state: "active",
  version: "2.0.0",
  worker: "shop",
  ...extra,
});

const routes: Record<string, Answer> = {
  "/api/admin/cron/jobs": () => json(cron)(),
  "/api/admin/login-options": json({ passwordEnabled: true, rootSeeded: true }),
  "/api/admin/observability/events": json({ events: [] }),
  "/api/admin/routing-policy": json({ policy: null }),
  "/api/admin/session": (init) =>
    json({
      mustChangePassword: false,
      principal,
      tenantRoutingEnabled: false,
      weightedRoutingEnabled: false,
    })(init),
  "/api/admin/workers": (init) => json({ workers })(init),
  "/api/admin/workers/error-summary": json({ summary: {} }),
  "/api/admin/workers/shop/deployments": () => json(page)(),
  "/metrics/stats": json({ pool: {}, workers: [] }),
};

globalThis.fetch = vi.fn(
  async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input));
    const method = init?.method ?? "GET";
    const query = url.searchParams.toString();
    if (
      method === "POST" &&
      /^\/api\/admin\/workers\/shop\/(disable|enable)$/.test(url.pathname)
    ) {
      writes.push(`${method} ${url.pathname}${query && `?${query}`}`);
      return json({
        name: "shop",
        prewarm: "scheduled",
        recycled: 0,
        status: "disabled",
        versions: ["2.0.0", "1.0.0"],
      })();
    }
    if (method === "DELETE" && url.pathname === "/api/admin/workers/shop") {
      writes.push(`${method} ${url.pathname}${query && `?${query}`}`);
      return json(deleteAnswer, deleteStatus)();
    }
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
  await pass(800);
}

const SETTINGS = "/cpanel/workers/shop/settings";
const openSettings = async () => {
  await open(SETTINGS);
  await reload();
};

const cardNamed = (name: string) => {
  const title = screen.getByText(name);
  const card = title.closest('[data-slot="card"]');
  if (!card) throw new Error(`no card named ${name}`);
  return card as HTMLElement;
};

describe("Settings screen of an app", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  beforeEach(async () => {
    principal = root;
    workers = [worker("2.0.0", { defaultVersion: "2.0.0" }), worker("1.0.0")];
    cron = { enabled: true, jobs: [] };
    page = {
      defaultVersion: "2.0.0",
      deployments: [],
      name: "shop",
      next: null,
      unrecorded: [],
    };
    writes = [];
    deleteAnswer = { secrets: "deleted", versions: [] };
    deleteStatus = 200;
    history.replaceState(null, "", "/cpanel/workers");
    dispatchEvent(new PopStateEvent("popstate"));
    await pass(300);
  });

  it("opens with workers:read alone and shows the General rows", async () => {
    principal = {
      permissions: ["workers:install", "workers:read"],
      role: "operator",
      workers: ["*"],
    };
    await openSettings();
    expect(
      screen.getByRole("tab", { name: "Settings" }).getAttribute("aria-selected"),
    ).toBe("true");
    const card = cardNamed("General");
    // The same address the list shows, and the two limits the server sent.
    expect(card.textContent).toContain(`${location.host}/shop/2.0.0`);
    expect(card.textContent).toContain("128 MB");
    expect(card.textContent).toContain("30 seconds");
    // The actions the credential may not run stay there, saying why.
    const danger = cardNamed("Danger zone");
    expect(danger.textContent).toContain("workers:toggle");
    expect(danger.textContent).toContain("workers:delete");
  }, 30000);

  it("leaves a General row out when the server sent no value", async () => {
    workers = [worker("2.0.0", { defaultVersion: "2.0.0", limits: null })];
    await openSettings();
    const card = cardNamed("General");
    expect(card.textContent).toContain("/shop/2.0.0");
    expect(card.textContent).not.toContain("Memory per process");
    expect(card.textContent).not.toContain("Max visit time");
    // Nor how many versions stay, which only a newer server says.
    expect(card.textContent).not.toContain("Versions kept");
  }, 30000);

  it.each([
    [5, /Versions keptOlder ones leave.*stay\.5$/],
    [0, /Versions keptNone leaves by itselfAll$/],
  ])("says how many versions stay when it is %i", async (keepVersions, said) => {
    workers = [worker("2.0.0", { defaultVersion: "2.0.0", keepVersions })];
    await openSettings();
    expect(cardNamed("General").textContent).toMatch(said);
  }, 30000);

  it("says the schedule in words with the next run and the path", async () => {
    cron = {
      enabled: true,
      jobs: [
        {
          method: "GET",
          nextRunAt: "2027-01-01T12:30:00Z",
          path: "/tick",
          schedule: "@every 30s",
          state: "active",
          version: "2.0.0",
          worker: "shop",
        },
        {
          method: "POST",
          nextRunAt: "2027-01-02T05:00:00Z",
          path: "/report",
          schedule: "0 5 * * *",
          state: "active",
          version: "2.0.0",
          worker: "shop",
        },
        {
          method: "GET",
          nextRunAt: null,
          path: "/bye",
          schedule: "@every 1m",
          state: "draining",
          version: null,
          worker: "shop",
        },
        {
          method: "GET",
          nextRunAt: null,
          path: "/other",
          schedule: "@every 1m",
          state: "active",
          version: "1.0.0",
          worker: "other",
        },
      ],
    };
    await openSettings();
    const card = cardNamed("Scheduled tasks");
    expect(card.textContent).toContain("Every 30 seconds");
    expect(card.textContent).toMatch(/Next: today, 12:30/);
    expect(card.textContent).toContain("Every day at 05:00 UTC");
    expect(card.textContent).toMatch(/Next: tomorrow, 05:00/);
    // GET is the path alone; the rest keeps the method.
    expect(within(card).getByText("/tick")).toBeTruthy();
    expect(within(card).getByText("POST /report")).toBeTruthy();
    // The draining job and the other app's job are not of this card.
    expect(card.textContent).not.toContain("/bye");
    expect(card.textContent).not.toContain("/other");
  }, 30000);

  it("shows a raw schedule it cannot say, and what it needs to read", async () => {
    cron = {
      enabled: true,
      jobs: [
        {
          method: "GET",
          nextRunAt: null,
          path: "/x",
          schedule: "15 6 * * 1,3",
          state: "active",
          version: "2.0.0",
          worker: "shop",
        },
      ],
    };
    await openSettings();
    expect(cardNamed("Scheduled tasks").textContent).toContain("15 6 * * 1,3");

    cron = { enabled: false, jobs: [] };
    await reload();
    expect(cardNamed("Scheduled tasks").textContent).toContain(
      "Scheduled tasks are switched off in this installation.",
    );

    cron = { enabled: true, jobs: [] };
    await reload();
    expect(cardNamed("Scheduled tasks").textContent).toContain(
      "The manifest of this application has no scheduled tasks.",
    );

    principal = {
      permissions: ["workers:install", "workers:read"],
      role: "operator",
      workers: ["*"],
    };
    await reload();
    expect(cardNamed("Scheduled tasks").textContent).toContain(
      "observability:read",
    );
    expect(cardNamed("Scheduled tasks").textContent).not.toContain("/x");
  }, 30000);

  it("keeps the tasks on the screen when a later read fails", async () => {
    cron = { enabled: true, jobs: [job({ path: "/tick" })] };
    await openSettings();
    const good = routes["/api/admin/cron/jobs"];
    routes["/api/admin/cron/jobs"] = json({ message: "the scheduler is busy" }, 500);
    await reload();
    await pass(8000);
    const card = cardNamed("Scheduled tasks");
    expect(card.textContent).toContain("/tick");
    expect(within(card).getByRole("alert")).toBeTruthy();
    routes["/api/admin/cron/jobs"] = good;
    await click(within(card).getByRole("button", { name: "Try again" }));
    await pass(300);
    expect(within(card).queryByRole("alert")).toBeNull();
  }, 30000);

  it("takes the whole app off the air with all=true", async () => {
    await openSettings();
    await click(
      within(cardNamed("Danger zone")).getByRole("button", {
        name: "Take off the air",
      }),
    );
    const dialog = screen.getByRole("dialog");
    expect(dialog.textContent).toContain("Take shop off the air?");
    await click(within(dialog).getByRole("button", { name: "Take off the air" }));
    await pass(400);
    expect(writes).toEqual(["POST /api/admin/workers/shop/disable?all=true"]);
  }, 30000);

  it("shows no task while no version answers, before the scheduler stops them", async () => {
    cron = { enabled: true, jobs: [job({ path: "/tick" })] };
    workers = [worker("2.0.0", { status: "disabled" })];
    await openSettings();
    const card = cardNamed("Scheduled tasks");
    expect(card.textContent).toContain("No version is on the air.");
    expect(card.textContent).not.toContain("/tick");
  }, 30000);

  it("puts back the version the app went off from", async () => {
    workers = [
      worker("2.0.0", { status: "disabled" }),
      worker("1.0.0", { status: "disabled" }),
    ];
    page = {
      defaultVersion: null,
      deployments: [
        {
          action: "switched",
          actor: { kind: "root", name: "root" },
          at: "2027-01-01T10:00:00Z",
          default: null,
          id: 5,
          installed: true,
          note: null,
          previousDefault: "1.0.0",
          version: "2.0.0",
          via: "console",
        },
      ],
      name: "shop",
      next: null,
      unrecorded: [],
    };
    // The page of the history that was read while the app was on does not
    // have the row: the button waits for the new one.
    let free = () => {};
    routes["/api/admin/workers/shop/deployments"] = async () => {
      await new Promise<void>((done) => (free = done));
      return json(page)();
    };
    await openSettings();
    const waiting = within(cardNamed("Danger zone")).getByRole("button", {
      name: "Put on the air",
    });
    expect(waiting.getAttribute("aria-disabled")).toBe("true");
    await click(waiting);
    expect(screen.queryByRole("dialog")).toBeNull();
    free();
    await pass(300);
    routes["/api/admin/workers/shop/deployments"] = () => json(page)();
    await click(
      within(cardNamed("Danger zone")).getByRole("button", {
        name: "Put on the air",
      }),
    );
    const dialog = screen.getByRole("dialog");
    expect(dialog.textContent).toContain("Version 1.0.0 answers the visits again.");
    await click(
      within(dialog).getByRole("button", { name: "Put on the air" }),
    );
    await pass(400);
    expect(writes).toEqual([
      "POST /api/admin/workers/shop/enable?version=1.0.0",
    ]);
  }, 30000);

  async function askToDelete(typed: string) {
    await openSettings();
    await click(
      within(cardNamed("Danger zone")).getByRole("button", { name: "Delete" }),
    );
    const dialog = screen.getByRole("dialog");
    const field = within(dialog).getByLabelText("Type shop to confirm");
    fireEvent.change(field, { target: { value: typed } });
    await pass(50);
    const confirm = within(dialog).getByRole<HTMLButtonElement>("button", {
      name: "Delete application",
    });
    const enter = async () => {
      fireEvent.submit(field.closest("form") as HTMLFormElement);
      await pass(600);
    };
    return { confirm, dialog, enter };
  }

  it.each(["", "sho", "shop ", "Shop"])(
    "does not delete with %j typed",
    async (typed) => {
      const { confirm, enter } = await askToDelete(typed);
      expect(confirm.disabled).toBe(true);
      await enter();
      expect(writes).toEqual([]);
      expect(screen.getByRole("dialog")).toBeTruthy();
    },
    30000,
  );

  it("deletes the app and says so above the list of the others", async () => {
    const { confirm, dialog, enter } = await askToDelete("shop");
    expect(dialog.textContent).toContain(
      "The copies of the data stay on the server.",
    );
    expect(confirm.disabled).toBe(false);
    workers = [worker("1.0.0", { name: "other" })];
    await enter();
    expect(writes).toEqual(["DELETE /api/admin/workers/shop?purge=true"]);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(location.pathname).toBe("/cpanel/workers");
    expect(text()).toContain("shop was deleted.");
    await open("/cpanel/workers/other/settings");
    expect(text()).not.toContain("shop was deleted.");
  }, 30000);

  it("says what stayed after the versions left, and tries it again", async () => {
    deleteAnswer = { failures: ["the data are in use"], versions: ["2.0.0"] };
    const { enter } = await askToDelete("shop");
    // The list has no version of the app any more: the dialog has to stay.
    workers = [];
    await enter();
    await pass(1000);
    const kept = screen.getByRole("dialog");
    expect(kept.textContent).toContain("the data are in use");
    expect(location.pathname).toBe(SETTINGS);
    deleteAnswer = { data: "deleted", versions: [] };
    await click(within(kept).getByRole("button", { name: "Try again" }));
    await pass(600);
    expect(writes).toHaveLength(2);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(text()).toContain("shop was deleted.");
  }, 30000);

  it("shows why the server refused to delete, with the app still there", async () => {
    deleteStatus = 403;
    deleteAnswer = {
      code: "FORBIDDEN",
      message: "permission required: secrets:write",
    };
    const { dialog, enter } = await askToDelete("shop");
    await enter();
    expect(dialog.textContent).toContain("permission required: secrets:write");
    expect(location.pathname).toBe(SETTINGS);
    expect(cardNamed("General")).toBeTruthy();
  }, 30000);

  it("says that an app is not installed", async () => {
    workers = [];
    await openSettings();
    expect(text()).toContain("This application is not installed.");
  }, 30000);

  it("says a core app cannot be touched here", async () => {
    workers = [
      worker("2.0.0", {
        defaultVersion: "2.0.0",
        name: "other",
        origin: "core",
      }),
      worker("1.0.0", { name: "other" }),
    ];
    await open("/cpanel/workers/other/settings");
    await reload();
    expect(cardNamed("Danger zone").textContent).toContain("System app");
  }, 30000);
});
