import { ensureAppDom } from "./app.dom";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

// Root-app test: importing ./main mounts the REAL app (router, query client,
// providers) into the #root element app.dom.ts creates. Story: an admin
// session that is not root, with every permission, opens the applications
// list — the version actions of a core app are not offered, the ones of a
// user app are.
const { configure, screen } = await import("@testing-library/react");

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
      if (path === "/api/admin/deployments")
        return jsonResponse({ live: [] });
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
// reload entry path) for a ses- operator restricted to a namespace without apps. The app mounts (into
// #root) with exactly this state.
localStorage.clear();
sessionStorage.clear();
localStorage.setItem("edger.cpanel.locale", "en-US");
sessionStorage.setItem(SESSION_KEY, "ses-restored");
app.sessionByToken["ses-restored"] = {
  appsUrl: null,
  mustChangePassword: false,
  principal: {
    isRoot: false,
    name: "analyst",
    role: "operator",
    keyPrefix: "ses",
    permissions: ["workers:read"],
    namespaces: ["@acme"],
    workers: ["*"],
  },
  tenantRoutingEnabled: false,
  weightedRoutingEnabled: false,
};
installFetch();
await import("./main");

describe("applications list of an account that sees no app", () => {
  beforeAll(() => ensureAppDom());
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("does not blame the filters", async () => {
    const user = userEvent.setup();
    await screen.findByRole("heading", { name: "Overview" });
    await user.click(screen.getByRole("button", { name: "Applications" }));
    expect(
      await screen.findByText(
        "This account sees no app: there is none in its namespaces and workers.",
      ),
    ).toBeTruthy();
    expect(screen.queryByText("No applications match the current filters.")).toBeNull();
  });
});
