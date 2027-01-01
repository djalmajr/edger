// Pure route helpers for the cPanel SPA. The mount prefix comes from the
// runtime-injected <base href> — the proxied prefix behind a stripping
// proxy, or the bare fallback when the page has no base — so no path is
// hardcoded and nothing here touches window/document/location.
export type View =
  | "overview"
  | "workers"
  | "observability"
  | "logs"
  | "metrics"
  | "deployments"
  | "data"
  | "files"
  | "env"
  | "secrets"
  | "keys"
  | "users"
  | "sessions"
  | "settings"
  | "missing";
export type Target = { name: string; version: string };
/** The periods of the access statistics, as the API names them. */
export type MetricsRange = "24h" | "7d" | "30d";
export type RouteState = {
  /** The app of the per-app Metrics or Deployments screen; absent on the all-apps one. */
  app?: string;
  path: string;
  /** The period kept in the address of a Metrics screen. */
  range?: MetricsRange;
  target?: Target;
  view: View;
};

export function cpanelBasePath(workerBasePath: string): string {
  return workerBasePath || "/cpanel";
}

const METRICS_RANGES: MetricsRange[] = ["24h", "7d", "30d"];

// The period lives in the query so the screen's address keeps it. A value
// the API would refuse (400 there) is dropped here and the screen opens on
// its default, as if the address had none.
function metricsRange(search: string): MetricsRange | undefined {
  const value = new URLSearchParams(search).get("range");
  return METRICS_RANGES.find((range) => range === value);
}

// Parses `pathname` relative to `basePath` (no trailing slash, e.g.
// "/apps/cpanel"). Paths equal to or under `basePath + "/"` are interpreted
// with the SPA's view rules; anything else resolves to the overview. A path
// under the base that no screen uses resolves to `missing`. `search` is the
// location's query string, read only for the Metrics views.
export function readRoute(
  pathname: string,
  basePath: string,
  search = "",
): RouteState {
  const inside =
    pathname === basePath || pathname.startsWith(basePath + "/");
  if (!inside) return { path: "", view: "overview" };
  const parts = pathname.slice(basePath.length).split("/").filter(Boolean);
  if (parts.length === 0) return { path: "", view: "overview" };
  if (parts[0] === "keys" || parts[0] === "users" || parts[0] === "sessions" || parts[0] === "settings") {
    return parts.length === 1
      ? { path: "", view: parts[0] }
      : { path: "", view: "missing" };
  }
  if (parts[0] === "observability") {
    if (parts.length === 1) return { path: "", view: "observability" };
    if (parts.length === 2 && parts[1] === "logs") {
      return { path: "", view: "logs" };
    }
    return { path: "", view: "missing" };
  }
  const range = metricsRange(search);
  if (parts[0] === "metrics") {
    return parts.length === 1
      ? { ...(range ? { range } : {}), path: "", view: "metrics" }
      : { path: "", view: "missing" };
  }
  if (parts[0] !== "workers") return { path: "", view: "missing" };
  if (parts.length === 1) return { path: "", view: "workers" };
  // The Metrics, Deployments, Data and Settings screens of one app are per
  // app, not per version: no version segment between the name and the view.
  if (
    parts.length === 3 &&
    ["metrics", "deployments", "data", "settings"].includes(parts[2])
  ) {
    return {
      ...(parts[2] === "metrics" && range ? { range } : {}),
      app: decodeURIComponent(parts[1]),
      path: "",
      view: parts[2] as View,
    };
  }
  if (
    parts.length < 4 ||
    !["files", "logs", "observability", "env", "secrets"].includes(parts[3]) ||
    (parts[3] !== "files" && parts.length !== 4)
  ) {
    return { path: "", view: "missing" };
  }
  return {
    path:
      parts[3] === "files"
        ? parts.slice(4).map(decodeURIComponent).join("/")
        : "",
    target: {
      name: decodeURIComponent(parts[1]),
      version: decodeURIComponent(parts[2]),
    },
    view: parts[3] as View,
  };
}

// Builds the SPA URL for `route` under `basePath` (no trailing slash),
// encoding worker name, version and file-path segments. The chosen period of
// a Metrics screen rides in the query, so the address keeps the period the
// screen shows.
export function routePath(route: RouteState, basePath: string): string {
  if (route.view === "overview" || route.view === "missing")
    return `${basePath}/`;
  if (route.view === "workers" && !route.target) return `${basePath}/workers`;
  if (route.view === "keys") return `${basePath}/keys`;
  if (route.view === "users") return `${basePath}/users`;
  if (route.view === "sessions") return `${basePath}/sessions`;
  if (route.view === "settings" && route.app)
    return `${basePath}/workers/${encodeURIComponent(route.app)}/settings`;
  if (route.view === "settings") return `${basePath}/settings`;
  if (route.view === "observability" && !route.target)
    return `${basePath}/observability`;
  if (route.view === "logs" && !route.target)
    return `${basePath}/observability/logs`;
  if (route.view === "metrics" && route.app)
    return `${basePath}/workers/${encodeURIComponent(route.app)}/metrics${route.range ? `?range=${route.range}` : ""}`;
  if (route.view === "deployments" && route.app)
    return `${basePath}/workers/${encodeURIComponent(route.app)}/deployments`;
  if (route.view === "data" && route.app)
    return `${basePath}/workers/${encodeURIComponent(route.app)}/data`;
  if (route.view === "metrics" && !route.target)
    return `${basePath}/metrics${route.range ? `?range=${route.range}` : ""}`;
  if (!route.target) return `${basePath}/workers`;
  const suffix =
    route.view === "files" && route.path
      ? `/${route.path.split("/").map(encodeURIComponent).join("/")}`
      : "";
  return `${basePath}/workers/${encodeURIComponent(route.target.name)}/${encodeURIComponent(route.target.version)}/${route.view}${suffix}`;
}
