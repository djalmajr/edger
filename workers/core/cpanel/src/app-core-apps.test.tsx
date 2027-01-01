import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app (router, query client,
// providers) into the #root element app.dom.ts creates. Story: an admin
// session that is not root, with every permission, opens the Workers list —
// the version actions of a core app are not offered, the ones of a user app
// are.
const { configure, screen, within } = await import("@testing-library/react");

configure({ asyncUtilTimeout: 10000 });
const { default: userEvent } = await import("@testing-library/user-event");
const { SESSION_KEY } = await import("./lib/api");

const originalFetch = globalThis.fetch;
const fetchMock = vi.fn();
globalThis.fetch = fetchMock;

type SessionBody = {
  appsUrl: string | null;
  mustChangePassword: boolean;
  principal: Record<string, unknown>;
  tenantRoutingEnabled: boolean;
  weightedRoutingEnabled: boolean;
};

const app = {
  sessionByToken: {} as Record<string, SessionBody>,
  workersByToken: {} as Record<string, unknown[]>,
};

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
}

function installFetch() {
  fetchMock.mockImplementation(
    async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const path = new URL(url).pathname;
      const token = init ? new Headers(init.headers).get("x-api-key") : null;
      if (path === "/api/admin/login-options")
        return jsonResponse({ passwordEnabled: true, rootSeeded: true });
      if (path === "/api/admin/workers/hello/disable")
        return jsonResponse(
          {
            code: "DEPLOY_IN_PROGRESS",
            message: "another mutation of hello is in flight",
          },
          409,
        );
      if (path === "/api/admin/logout")
        return new Response(null, { status: 204 });
      if (path === "/api/admin/session") {
        const answer = app.sessionByToken[token ?? ""];
        if (!answer) return jsonResponse({ message: "unauthorized" }, 401);
        return jsonResponse(answer);
      }
      if (path === "/api/admin/deployments")
        return jsonResponse({ live: [] });
      if (path === "/api/admin/workers/error-summary")
        return jsonResponse({ summary: {} });
      if (/^\/api\/admin\/workers\/[^/]+\/deployments$/.test(path))
        return jsonResponse({
          deployments: [],
          next: null,
          unrecorded: [],
        });
      if (path.startsWith("/api/admin/observability/access"))
        return jsonResponse({ apps: [] });
      if (path === "/api/admin/workers")
        return jsonResponse({ workers: app.workersByToken[token ?? ""] ?? [] });
      if (path === "/metrics/stats") return jsonResponse({ pool: {}, workers: [] });
      if (path.startsWith("/api/admin/observability/series"))
        return jsonResponse({ partialWindow: false, points: [] });
      if (path.startsWith("/api/admin/observability/events"))
        return jsonResponse({ events: [] });
      return jsonResponse({});
    },
  );
}

// Initial state: a non-pending session restored from sessionStorage (the
// reload entry path) for a ses- ADMIN principal. The app mounts (into
// #root) with exactly this state.
localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
sessionStorage.setItem(SESSION_KEY, "ses-restored");
app.sessionByToken["ses-restored"] = {
  appsUrl: "https://apps.example.com",
  mustChangePassword: false,
  principal: {
    isRoot: false,
    name: "boss",
    role: "admin",
    keyPrefix: "ses",
    permissions: ["*"],
    namespaces: ["*"],
    workers: ["*"],
  },
  tenantRoutingEnabled: false,
  weightedRoutingEnabled: false,
};
app.workersByToken["ses-restored"] = [
  {
    address: { path: "/hello" },
    kind: "fetch",
    name: "hello",
    origin: "user",
    source: "user",
    status: "enabled",
    version: "1.0.0",
    visibility: "public",
  },
  // Enabled, and never answers at the address of the app.
  {
    address: { path: "/hello@2.0.0" },
    kind: "fetch",
    name: "hello",
    origin: "user",
    source: "user",
    staged: true,
    status: "enabled",
    version: "2.0.0",
    visibility: "public",
  },
  // Answers only at its own host, where the default version is.
  ...["1.0.0", "2.0.0"].map((version) => ({
    address: version === "2.0.0" ? { host: "shop.example.com" } : null,
    kind: "fetch",
    name: "shop",
    origin: "user",
    source: "user",
    status: "enabled",
    version,
    visibility: "public",
  })),
  ...["1.0.0", "2.0.0"].map((version) => ({
    address: { path: version === "2.0.0" ? "/webide" : "/webide@1.0.0" },
    kind: "fetch",
    name: "webide",
    origin: "core_overlay",
    source: "core",
    status: "enabled",
    version,
    visibility: "public",
  })),
];
installFetch();
await import("./main");

const openList = async (user: ReturnType<typeof userEvent.setup>) => {
  await user.click(await screen.findByRole("button", { name: "Applications" }));
};

/** Opens the page of one app and returns its Live card. */
async function openAppPage(
  user: ReturnType<typeof userEvent.setup>,
  name: string,
) {
  await openList(user);
  await user.click(
    await screen.findByRole("link", { name: `Deployments for ${name}` }),
  );
  const card = (await screen.findByText("Live now")).closest<HTMLElement>(
    '[data-slot="card"]',
  );
  if (!card) throw new Error(`no Live card for ${name}`);
  return card;
}

describe("applications list — core apps for a session that is not root", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("offers the version toggle of a user app and not of a core app", async () => {
    const user = userEvent.setup();
    await screen.findByRole("heading", { name: "Overview" });
    for (const [name, offered] of [
      ["hello", true],
      ["webide", false],
    ] as const) {
      const card = await openAppPage(user, name);
      await user.click(within(card).getByRole("button", { name: "Worker actions" }));
      await screen.findByRole("menuitem", { name: "Observability" });
      expect(
        screen.queryByRole("menuitem", { name: "Disable version" }) !== null,
      ).toBe(offered);
      await user.keyboard("{Escape}");
    }
  }, 30000);

  it("shows the address of a user app on the apps origin and of a core app on the console", async () => {
    const user = userEvent.setup();
    await openList(user);
    for (const [name, url] of [
      ["hello", "https://apps.example.com/hello"],
      ["webide", new URL("/webide", document.baseURI).href],
    ] as const) {
      const row = screen
        .getByRole("link", { name: `Deployments for ${name}` })
        .closest("tr");
      if (!row) throw new Error(`no row for ${name}`);
      // The second line of the app is the address, as a link that opens in
      // a new tab: a user app on the origin of the apps, a core app on the
      // console itself.
      const shown = url.replace(/^[a-z][a-z0-9+.-]*:\/\//i, "");
      const address = within(row).getByRole("link", { name: shown });
      expect(address.getAttribute("href")).toBe(url);
      expect(address.getAttribute("target")).toBe("_blank");
    }
  }, 30000);

  it("opens an app at its own host, and never a version that no address leads to", async () => {
    const user = userEvent.setup();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      const card = await openAppPage(user, "shop");
      const { port, protocol } = new URL(document.baseURI);
      const url = `${protocol}//shop.example.com${port && `:${port}`}/`;
      await user.click(within(card).getByRole("button", { name: "Worker actions" }));
      await user.click(
        await screen.findByRole("menuitem", { name: "Open this version" }),
      );
      expect(open).toHaveBeenCalledWith(url, "_blank", "noopener,noreferrer");
      await user.keyboard("{Escape}");
      // The version that no address leads to keeps the item, disabled, with
      // the reason.
      const history = (await screen.findByText("History")).closest<HTMLElement>(
        '[data-slot="card"]',
      );
      if (!history) throw new Error("no history card");
      await user.click(within(history).getByRole("button", { name: "Worker actions" }));
      const item = await screen.findByRole("menuitem", {
        name: /Open this version/,
      });
      expect(item.getAttribute("aria-disabled")).toBe("true");
      expect(item.textContent).toContain(
        "No public address leads to this version.",
      );
    } finally {
      open.mockRestore();
    }
  }, 30000);

  it("shows the error of a refused version toggle", async () => {
    const user = userEvent.setup();
    const card = await openAppPage(user, "hello");
    expect(screen.queryByText(/another mutation of hello/)).toBeNull();
    await user.click(within(card).getByRole("button", { name: "Worker actions" }));
    await user.click(
      await screen.findByRole("menuitem", { name: "Disable version" }),
    );
    // The staged version cannot answer in its place: disabling asks first.
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("app URL stops responding");
    await user.click(within(dialog).getByRole("button", { name: "Disable" }));
    await screen.findByText(/another mutation of hello/);
  }, 30000);
});
