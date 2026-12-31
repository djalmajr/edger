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
      if (path === "/api/admin/workers/error-summary")
        return jsonResponse({ summary: {} });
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

describe("Workers list — core apps for a session that is not root", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("offers the version toggle of a user app and not of a core app", async () => {
    const user = userEvent.setup();
    await screen.findByRole("heading", { name: "Overview" });
    await user.click(screen.getByRole("button", { name: "Workers" }));
    for (const [name, offered] of [
      ["hello", true],
      ["webide", false],
    ] as const) {
      const link = await screen.findByRole("link", {
        name: `Access statistics for ${name}`,
      });
      const card = link.closest<HTMLElement>('[data-slot="card"]');
      if (!card) throw new Error(`no card for ${name}`);
      // The line of the app is one group named after it: the name, the kind,
      // the number of versions and the default, the same with and without
      // the entry link.
      const row = screen.getByRole("group", { name });
      const line = within(row).getByText(
        (_content, element) => element?.tagName === "SMALL",
      );
      expect(line.textContent).toMatch(/\d+ versions?/);
      await user.click(within(card).getByRole("button", { expanded: false }));
      await user.click(
        within(card).getAllByRole("button", { name: "Worker actions" })[0],
      );
      await screen.findByRole("menuitem", { name: "Observability" });
      expect(
        screen.queryByRole("menuitem", { name: "Disable version" }) !== null,
      ).toBe(offered);
      await user.keyboard("{Escape}");
    }
  }, 30000);

  it("opens a user app at the address of the apps and a core app at the console", async () => {
    const user = userEvent.setup();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      for (const [name, url] of [
        ["hello", "https://apps.example.com/hello"],
        ["webide", new URL("/webide", document.baseURI).href],
      ] as const) {
        const card = screen
          .getByRole("link", { name: `Access statistics for ${name}` })
          .closest<HTMLElement>('[data-slot="card"]');
        if (!card) throw new Error(`no card for ${name}`);
        const row = within(card).getByText(url).closest("tr");
        if (!row) throw new Error(`no row for ${name}`);
        await user.click(within(row).getByRole("button", { name: "Open URL" }));
        expect(open).toHaveBeenLastCalledWith(
          url,
          "_blank",
          "noopener,noreferrer",
        );
      }
    } finally {
      open.mockRestore();
    }
  }, 30000);

  it("opens an app at its own host, and never a version that no address leads to", async () => {
    const user = userEvent.setup();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      const link = screen.getByRole("link", {
        name: "Access statistics for shop",
      });
      const card = link.closest<HTMLElement>('[data-slot="card"]');
      if (!card) throw new Error("no card for shop");
      await user.click(within(card).getByRole("button", { expanded: false }));
      const { port, protocol } = new URL(document.baseURI);
      const url = `${protocol}//shop.example.com${port && `:${port}`}/`;
      const button = (text: string) => {
        const row = within(card).getByText(text).closest("tr");
        if (!row) throw new Error(`no row for ${text}`);
        return within(row).getByRole("button", { name: /Open URL/ });
      };
      expect(button("1.0.0").closest("tr")?.textContent).toContain("—");
      await user.click(button("1.0.0"));
      expect(open).not.toHaveBeenCalled();
      const reason = button("1.0.0").getAttribute("aria-describedby");
      expect(document.getElementById(reason ?? "")?.textContent).toBe(
        "No public address leads to this version.",
      );
      await user.click(button(url));
      expect(open).toHaveBeenCalledWith(url, "_blank", "noopener,noreferrer");
    } finally {
      open.mockRestore();
    }
  }, 30000);

  it("shows the error of a refused version toggle", async () => {
    const user = userEvent.setup();
    const card = screen
      .getByRole("link", { name: "Access statistics for hello" })
      .closest<HTMLElement>('[data-slot="card"]');
    if (!card) throw new Error("no card for hello");
    expect(screen.queryByText(/another mutation of hello/)).toBeNull();
    const row = within(card)
      .getByText("https://apps.example.com/hello")
      .closest("tr");
    if (!row) throw new Error("no row for hello@1.0.0");
    await user.click(
      within(row).getByRole("button", { name: "Worker actions" }),
    );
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
