import { describe, expect, it } from "vitest";

import {
  cpanelBasePath,
  readRoute,
  routePath,
  type RouteState,
} from "./route";

const target = { name: "@team/app", version: "1.2.3" };

const routes: Record<string, RouteState> = {
  overview: { path: "", view: "overview" },
  workers: { path: "", view: "workers" },
  keys: { path: "", view: "keys" },
  users: { path: "", view: "users" },
  sessions: { path: "", view: "sessions" },
  settings: { path: "", view: "settings" },
  observability: { path: "", view: "observability" },
  logs: { path: "", view: "logs" },
  "worker files": { path: "src/hello world/índex.txt", target, view: "files" },
  "worker logs": { path: "", target, view: "logs" },
  "worker observability": { path: "", target, view: "observability" },
  metrics: { path: "", view: "metrics" },
  "metrics 24h": { path: "", range: "24h", view: "metrics" },
  "metrics 7d": { path: "", range: "7d", view: "metrics" },
  "metrics 30d": { path: "", range: "30d", view: "metrics" },
  "metrics app": { app: "@team/app", path: "", view: "metrics" },
  "metrics app 30d": {
    app: "@team/app",
    path: "",
    range: "30d",
    view: "metrics",
  },
  deployments: { app: "@team/app", path: "", view: "deployments" },
};

function roundTrip(base: string) {
  for (const route of Object.values(routes)) {
    const [pathname, search] = routePath(route, base).split("?");
    expect(readRoute(pathname, base, search ?? "")).toEqual(route);
  }
}

for (const base of ["/apps/cpanel", "/cpanel"]) {
  describe(`basePath ${base}`, () => {
    it("round-trips every view through routePath/readRoute", () => {
      roundTrip(base);
    });

    it("maps the base path and its trailing slash to overview", () => {
      expect(readRoute(base, base)).toEqual({ path: "", view: "overview" });
      expect(readRoute(`${base}/`, base)).toEqual({
        path: "",
        view: "overview",
      });
    });

    it("returns overview for paths outside the base", () => {
      const outside =
        base === "/apps/cpanel" ? "/cpanel/keys" : "/apps/cpanel/keys";
      expect(readRoute(outside, base)).toEqual({ path: "", view: "overview" });
    });
  });
}

describe("explicit prefix examples", () => {
  it("parses a proxied path under the proxied base", () => {
    expect(readRoute("/apps/cpanel/keys", "/apps/cpanel")).toEqual({
      path: "",
      view: "keys",
    });
  });

  it("ignores the bare prefix when mounted proxied", () => {
    expect(readRoute("/cpanel/keys", "/apps/cpanel")).toEqual({
      path: "",
      view: "overview",
    });
  });

  it("parses a bare path under the bare base", () => {
    expect(readRoute("/cpanel/keys", "/cpanel")).toEqual({
      path: "",
      view: "keys",
    });
  });
});

describe("versioned basePath /cpanel@0.3.1", () => {
  const base = "/cpanel@0.3.1";

  it("round-trips every view", () => {
    roundTrip(base);
  });

  it("parses top-level views under the versioned prefix", () => {
    expect(readRoute(`${base}/keys`, base)).toEqual({ path: "", view: "keys" });
    expect(readRoute(`${base}/workers`, base)).toEqual({
      path: "",
      view: "workers",
    });
    expect(readRoute(`/cpanel/keys`, base)).toEqual({
      path: "",
      view: "overview",
    });
  });
});

describe("missing routes", () => {
  const base = "/cpanel";
  it("returns missing for unknown top-level paths", () => {
    expect(readRoute(`${base}/bogus`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/sessions/bogus`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/keys/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/observability/bogus`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/observability/logs/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
  });

  it("returns missing for incomplete or wrongly shaped worker paths", () => {
    expect(readRoute(`${base}/workers/deep`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop/1.0.0`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop/1.0.0/bogus`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop/1.0.0/logs/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
  });

  it("keeps the root, with and without trailing slash, as overview", () => {
    expect(readRoute(base, base)).toEqual({ path: "", view: "overview" });
    expect(readRoute(`${base}/`, base)).toEqual({
      path: "",
      view: "overview",
    });
    expect(readRoute(`${base}/workers`, base)).toEqual({
      path: "",
      view: "workers",
    });
    expect(readRoute(`${base}/workers/shop/1.0.0/files/a.txt`, base)).toEqual({
      path: "a.txt",
      target: { name: "shop", version: "1.0.0" },
      view: "files",
    });
  });
});

describe("metrics addresses", () => {
  const base = "/cpanel";

  it("keeps the chosen period in the query", () => {
    expect(readRoute(`${base}/metrics`, base, "range=7d")).toEqual({
      path: "",
      range: "7d",
      view: "metrics",
    });
    expect(readRoute(`${base}/workers/shop/metrics`, base, "range=30d")).toEqual(
      {
        app: "shop",
        path: "",
        range: "30d",
        view: "metrics",
      },
    );
    expect(routePath({ path: "", range: "7d", view: "metrics" }, base)).toBe(
      `${base}/metrics?range=7d`,
    );
    expect(
      routePath(
        { app: "@team/app", path: "", range: "24h", view: "metrics" },
        base,
      ),
    ).toBe(`${base}/workers/%40team%2Fapp/metrics?range=24h`);
  });

  it("drops a period the API would refuse", () => {
    expect(readRoute(`${base}/metrics`, base, "range=bogus")).toEqual({
      path: "",
      view: "metrics",
    });
  });

  it("has no version segment and no extra segment", () => {
    // The screen is per app: the version-shaped path is not its address.
    expect(readRoute(`${base}/workers/shop/1.0.0/metrics`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop/metrics/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/metrics/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
  });

  it("builds the per-app address without a version", () => {
    expect(
      routePath({ app: "shop", path: "", view: "metrics" }, base),
    ).toBe(`${base}/workers/shop/metrics`);
  });
});

describe("deployments addresses", () => {
  const base = "/cpanel";

  it("parses the screen address of one app", () => {
    expect(readRoute(`${base}/workers/shop/deployments`, base)).toEqual({
      app: "shop",
      path: "",
      view: "deployments",
    });
    expect(readRoute(`${base}/workers/%40team%2Fapp/deployments`, base)).toEqual(
      { app: "@team/app", path: "", view: "deployments" },
    );
    expect(routePath({ app: "shop", path: "", view: "deployments" }, base)).toBe(
      `${base}/workers/shop/deployments`,
    );
  });

  it("keeps no period: the query is not part of the screen", () => {
    expect(
      readRoute(`${base}/workers/shop/deployments`, base, "range=7d"),
    ).toEqual({ app: "shop", path: "", view: "deployments" });
  });

  it("is per app: a version-shaped or longer path is missing", () => {
    expect(readRoute(`${base}/workers/shop/1.0.0/deployments`, base)).toEqual({
      path: "",
      view: "missing",
    });
    expect(readRoute(`${base}/workers/shop/deployments/extra`, base)).toEqual({
      path: "",
      view: "missing",
    });
  });
});

describe("cpanelBasePath", () => {
  it("keeps the worker base path when present", () => {
    expect(cpanelBasePath("/apps/cpanel")).toBe("/apps/cpanel");
  });

  it("falls back to /cpanel when empty", () => {
    expect(cpanelBasePath("")).toBe("/cpanel");
  });
});
