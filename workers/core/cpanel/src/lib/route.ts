// Pure route helpers for the cPanel SPA. The mount prefix comes from the
// runtime-injected <base href> — the proxied prefix behind a stripping
// proxy, or the bare fallback when the page has no base — so no path is
// hardcoded and nothing here touches window/document/location.
export type View =
  | "overview"
  | "workers"
  | "observability"
  | "logs"
  | "files"
  | "env"
  | "secrets"
  | "keys"
  | "users"
  | "sessions"
  | "settings"
  | "missing";
export type Target = { name: string; version: string };
export type RouteState = { path: string; target?: Target; view: View };

export function cpanelBasePath(workerBasePath: string): string {
  return workerBasePath || "/cpanel";
}

// Parses `pathname` relative to `basePath` (no trailing slash, e.g.
// "/apps/cpanel"). Paths equal to or under `basePath + "/"` are interpreted
// with the SPA's view rules; anything else resolves to the overview. A path
// under the base that no screen uses resolves to `missing`.
export function readRoute(pathname: string, basePath: string): RouteState {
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
  if (parts[0] !== "workers") return { path: "", view: "missing" };
  if (parts.length === 1) return { path: "", view: "workers" };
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
// encoding worker name, version and file-path segments.
export function routePath(route: RouteState, basePath: string): string {
  if (route.view === "overview" || route.view === "missing")
    return `${basePath}/`;
  if (route.view === "workers" && !route.target) return `${basePath}/workers`;
  if (route.view === "keys") return `${basePath}/keys`;
  if (route.view === "users") return `${basePath}/users`;
  if (route.view === "sessions") return `${basePath}/sessions`;
  if (route.view === "settings") return `${basePath}/settings`;
  if (route.view === "observability" && !route.target)
    return `${basePath}/observability`;
  if (route.view === "logs" && !route.target)
    return `${basePath}/observability/logs`;
  if (!route.target) return `${basePath}/workers`;
  const suffix =
    route.view === "files" && route.path
      ? `/${route.path.split("/").map(encodeURIComponent).join("/")}`
      : "";
  return `${basePath}/workers/${encodeURIComponent(route.target.name)}/${encodeURIComponent(route.target.version)}/${route.view}${suffix}`;
}
