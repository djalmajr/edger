import "./routing-policy.dom";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { RuntimeData } from "../lib/api";

// The list of applications (EDG-221): what each column says, and what it says
// when the read behind it is missing. The times and the visits have reads of
// their own, and the table never waits for them.

if (!Element.prototype.getAnimations)
  Element.prototype.getAnimations = () => [];

const { cleanup, render, screen, waitFor, within } = await import(
  "@testing-library/react"
);
const userEvent = (await import("@testing-library/user-event")).default;
const { QueryClient, QueryClientProvider } = await import(
  "@tanstack/react-query"
);
const { I18nProvider } = await import("../lib/i18n");
const { AppList } = await import("./app-list");

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), {
    headers: { "content-type": "application/json" },
    status,
  });
const version = (name: string, number: string, over = {}) => ({
  address: { path: `/${name}` },
  kind: "fetch",
  name,
  origin: "user",
  source: "user",
  status: "enabled",
  version: number,
  visibility: "public",
  ...over,
});
const change = (app: string, live: string, over = {}) => ({
  action: "published",
  actor: { kind: "user", name: "ana" },
  app,
  at: new Date().toISOString(),
  default: live,
  id: 1,
  installed: true,
  note: null,
  previousDefault: null,
  version: live,
  via: "console",
  ...over,
});
const root = { isRoot: true, name: "root", role: "admin" };
const reader = {
  isRoot: false,
  name: "svc",
  namespaces: ["*"],
  permissions: ["workers:read"],
  role: "user",
  workers: ["*"],
};
const runtime = (over: Partial<RuntimeData> = {}): RuntimeData =>
  ({
    appsUrl: "https://apps.example.com",
    metricsStats: {
      workers: [
        { health: { status: "failing" }, name: "shop", version: "2.0.0" },
        { health: { status: "healthy" }, name: "shop", version: "1.0.0" },
      ],
    },
    principal: root,
    workerErrors: {},
    workers: [
      version("shop", "1.0.0"),
      version("shop", "2.0.0"),
      version("blog", "1.0.0"),
      version("off", "1.0.0", { address: null, status: "disabled" }),
    ],
    ...over,
  }) as RuntimeData;

const originalFetch = globalThis.fetch;
let live: () => Response;
let access: () => Response;
const asked = vi.fn();
globalThis.fetch = (async (input: RequestInfo | URL) => {
  const { pathname } = new URL(String(input));
  asked(pathname);
  if (pathname === "/api/admin/deployments") return live();
  if (pathname === "/api/admin/observability/access") return access();
  return json({});
}) as typeof fetch;

const opened = vi.fn();
function show(data = runtime()) {
  return render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <I18nProvider>
        <AppList
          apiKey="key"
          data={data}
          onOpen={vi.fn()}
          onOpenApp={opened}
          onRefresh={async () => {}}
        />
      </I18nProvider>
    </QueryClientProvider>,
  );
}
const cells = (app: string) => {
  const row = screen
    .getByRole("link", { name: `Deployments for ${app}` })
    .closest("tr");
  if (!row) throw new Error(`no row for ${app}`);
  return [...row.children].map((cell) => cell.textContent);
};

describe("AppList", () => {
  beforeEach(() => {
    localStorage.clear();
    localStorage.setItem("edger.cpanel.locale", "en-US");
    asked.mockClear();
    opened.mockClear();
    live = () => json({ live: [change("shop", "2.0.0")] });
    access = () =>
      json({ apps: [{ name: "shop", requests: 12345 }], enabled: true });
  });
  afterEach(cleanup);
  afterAll(() => {
    globalThis.fetch = originalFetch;
  });

  it("has one line for each app, by name, with what answers", async () => {
    show();
    await waitFor(() => expect(cells("shop")[2]).toContain("by ana"));
    await waitFor(() => expect(cells("shop")[3]).toBe("12.3K"));
    expect(
      screen.getAllByRole("columnheader").map((head) => head.textContent),
    ).toEqual(["Application", "Status", "Live", "Visits in 24h"]);
    expect(
      screen
        .getAllByRole("link", { name: /^Deployments for/ })
        .map((link) => link.textContent),
    ).toEqual(["blog", "off", "shop"]);
    // The health is the one of the version that answers.
    expect(cells("shop")[0]).toBe("shopapps.example.com/shop");
    expect(cells("shop")[1]).toBe("failing");
    expect(cells("shop")[2]).toMatch(/^2\.0\.0today, .+, by ana$/);
    // No change in the history, and no visit.
    expect(cells("blog").slice(2)).toEqual(["1.0.0", "0"]);
    expect(cells("off")).toEqual(["off", "Off", "—", "0"]);
  });

  it("never gives the time of a version to another one", async () => {
    // The list already has the new default; the other read does not yet.
    live = () => json({ live: [change("shop", "1.0.0"), change("blog", "1.0.0")] });
    show();
    await waitFor(() => expect(cells("blog")[2]).toContain("by ana"));
    expect(cells("shop")[2]).toBe("2.0.0");
  });

  it("says that the visits are not known, which is not zero", async () => {
    access = () => json({ apps: [], enabled: false });
    show();
    await waitFor(() => expect(cells("shop")[2]).toContain("by ana"));
    await waitFor(() =>
      expect(asked).toHaveBeenCalledWith("/api/admin/observability/access"),
    );
    expect(cells("shop")[3]).toBe("—");
    expect(cells("blog")[3]).toBe("—");
  });

  it("keeps the apps when neither of the two reads answers", async () => {
    live = () => json({ code: "DEPLOYMENTS_UNAVAILABLE", message: "no" }, 503);
    access = () => json({ code: "ACCESS_UNAVAILABLE", message: "no" }, 503);
    show();
    await waitFor(
      () =>
        expect(screen.getByRole("alert").textContent).toBe(
          "Could not read when each version went live. · Could not read the visits of the last 24 hours.",
        ),
      { timeout: 15000 },
    );
    expect(cells("shop")).toEqual([
      "shopapps.example.com/shop",
      "failing",
      "2.0.0",
      "—",
    ]);
  }, 20000);

  it("asks for nothing that the account may not read", async () => {
    show(runtime({ metricsStats: null, principal: reader }));
    await waitFor(() => expect(cells("shop")[2]).toContain("by ana"));
    expect(
      screen.getAllByRole("columnheader").map((head) => head.textContent),
    ).toEqual(["Application", "Status", "Live"]);
    expect(cells("shop")[1]).toBe("—");
    expect(cells("off")[1]).toBe("Off");
    expect(asked).not.toHaveBeenCalledWith("/api/admin/observability/access");
    expect(screen.queryByRole("button", { name: "Deploy app" })).toBeNull();
  });

  it("searches, clears the search and opens an app", async () => {
    const user = userEvent.setup();
    show();
    await user.type(screen.getByRole("textbox"), "nothing");
    expect(screen.queryByRole("link")).toBeNull();
    await user.click(screen.getByRole("button", { name: /clear/i }));
    expect(screen.getAllByRole("link", { name: /^Deployments/ })).toHaveLength(3);
    const link = screen.getByRole("link", { name: "Deployments for shop" });
    expect(link.getAttribute("href")).toBe("/cpanel/workers/shop/deployments");
    await user.click(link);
    expect(opened).toHaveBeenCalledWith("shop");
  });

  it("tells an installation without apps from a scope without any", () => {
    show(runtime({ workers: [] }));
    expect(screen.getByText("No application")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Deploy app" })).toBeTruthy();
    cleanup();
    show(runtime({ principal: { ...reader, workers: ["other"] }, workers: [] }));
    expect(screen.queryByText("No application")).toBeNull();
    expect(within(document.body).queryByRole("button")).toBeNull();
  });
});
