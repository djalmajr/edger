//! Buntime-compatible path resolution (story 05.02).
//!
//! Mapping table (Buntime -> Rust):
//! - `/health`, `/ready` -> `Reserved`
//! - `/api`, `/.well-known/*` -> `Reserved`
//! - exact `Host` alias -> `Worker` before shell fallback
//! - plugin `base` prefix -> `PluginBase` (longest match wins)
//! - `/name`, `/name@ver`, `/@scope/name`, `/@scope/name@ver` -> `Worker`
//! - `/`, or a path no app and no EdgeR path answers -> `HomepageFallback`
//!   when the app with `base: /` exists (EDG-220): the root app answers what
//!   today answers "no such app", last, and `name_absence` is the single
//!   place that decides it.

use std::collections::HashSet;

use edger_core::{CoreError, ExecutionKind, WorkerRef, WorkerVisibility};

use crate::apps_origin::HostSurface;
use crate::manifest_index_stub::ManifestIndex;

/// Reserved platform paths (no worker dispatch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReservedPath {
    Health,
    Ready,
    Api,
    WellKnown,
}

/// Plugin identity for base-path precedence routing.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginRef {
    pub name: String,
    pub base: String,
    pub dir: std::path::PathBuf,
    pub manifest: edger_core::WorkerManifest,
}

/// Result of path resolution before auth/pipeline dispatch.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedRoute {
    Worker {
        worker: WorkerRef,
        rewritten_path: String,
        kind_hint: ExecutionKind,
        /// `true` when the URL named `@versão`. That route ignores weights.
        version_pinned: bool,
    },
    Reserved {
        kind: ReservedPath,
    },
    /// The app with `base: /` answers the path (EDG-101, EDG-220): the
    /// homepage at `/`, and every path that no other app and no EdgeR path
    /// answers, when that app exists. It receives the path as it arrived.
    /// `absence` is the error the route would answer without it: the
    /// visitor of a root app that the route guard does not admit on this
    /// origin sees that error, so the app stays indistinguishable from its
    /// absence (EDG-31).
    HomepageFallback {
        worker: WorkerRef,
        /// The path the app receives: the path of the request, normalized.
        rewritten_path: String,
        absence: Box<CoreError>,
    },
    PluginBase {
        plugin: Box<PluginRef>,
        /// The version that answers the base, read with the route.
        worker: WorkerRef,
        remainder: String,
    },
}

/// Parsed worker address segment from the URL path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathParser {
    pub name: String,
    pub version: Option<String>,
    pub remainder: String,
}

impl PathParser {
    pub fn parse(path: &str) -> Result<Self, CoreError> {
        let normalized = normalize_path(path);
        if normalized == "/" {
            return Err(CoreError::new("HOMEPAGE", "root path"));
        }

        let parts: Vec<&str> = normalized
            .trim_start_matches('/')
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(CoreError::new("HOMEPAGE", "empty path"));
        }

        if parts[0].starts_with('@') {
            return parse_namespaced(&parts);
        }
        parse_unscoped(&parts)
    }
}

fn normalize_path(path: &str) -> String {
    if path.is_empty() || !path.starts_with('/') {
        format!("/{}", path.trim_start_matches('/'))
    } else {
        path.to_string()
    }
}

fn parse_namespaced(parts: &[&str]) -> Result<PathParser, CoreError> {
    if parts.len() < 2 {
        return Err(CoreError::parse("namespaced path requires @scope/name"));
    }
    let scope = parts[0];
    let (local, version) = split_name_version(parts[1]);
    let name = format!("{scope}/{local}");
    let remainder = join_remainder(&parts[2..]);
    Ok(PathParser {
        name,
        version,
        remainder,
    })
}

fn parse_unscoped(parts: &[&str]) -> Result<PathParser, CoreError> {
    let (local, version) = split_name_version(parts[0]);
    let remainder = join_remainder(&parts[1..]);
    Ok(PathParser {
        name: local,
        version,
        remainder,
    })
}

fn join_remainder(tail: &[&str]) -> String {
    if tail.is_empty() {
        "/".into()
    } else {
        format!("/{}", tail.join("/"))
    }
}

fn split_name_version(segment: &str) -> (String, Option<String>) {
    if let Some((name, ver)) = segment.rsplit_once('@') {
        if !ver.is_empty() && !name.is_empty() {
            return (name.to_string(), Some(ver.to_string()));
        }
    }
    (segment.to_string(), None)
}

fn reserved_kind(path: &str) -> Option<ReservedPath> {
    match path {
        "/health" => Some(ReservedPath::Health),
        "/ready" => Some(ReservedPath::Ready),
        p if p == "/api" || p.starts_with("/api/") => Some(ReservedPath::Api),
        p if p.starts_with("/.well-known") => Some(ReservedPath::WellKnown),
        _ => None,
    }
}

/// Resolve an HTTP path against manifests and Buntime routing rules.
pub fn resolve_route(
    path: &str,
    base_href: Option<&str>,
    index: &ManifestIndex,
) -> Result<ResolvedRoute, CoreError> {
    resolve_route_with_internal(path, base_href, index, false, HostSurface::Shared)
}

/// Resolve a path while optionally admitting workers marked for trusted
/// internal/control-plane dispatch only. Delegates to the excluding variant
/// with no base excluded: identical behavior.
pub(crate) fn resolve_route_with_internal(
    path: &str,
    base_href: Option<&str>,
    index: &ManifestIndex,
    allow_internal: bool,
    surface: HostSurface,
) -> Result<ResolvedRoute, CoreError> {
    resolve_route_with_internal_excluding(
        path,
        base_href,
        index,
        allow_internal,
        &HashSet::new(),
        surface,
    )
}

/// EDG-31 (emenda 3): resolve the path as if the plugin bases in
/// `excluded_bases` were not configured. Same path normalization and same
/// order as `resolve_route_with_internal` — reserved -> plugins -> parser —
/// with only the plugin lookup skipping the excluded bases (the same order
/// and the same match rule as `plugin_for_path`). The pipeline uses it
/// after a plugin alias refuses the request on the origin: the request
/// takes exactly the route the router answers without that base — the next
/// matching base, the nominal route, the homepage (or its absence) and the
/// router's own errors, the `HOMEPAGE` signal included.
///
/// (EDG-118) What does not answer on `surface` is not looked up: the error is
/// the one of an app that does not exist, whatever `allow_internal` says.
pub(crate) fn resolve_route_with_internal_excluding(
    path: &str,
    _base_href: Option<&str>,
    index: &ManifestIndex,
    allow_internal: bool,
    excluded_bases: &HashSet<String>,
    surface: HostSurface,
) -> Result<ResolvedRoute, CoreError> {
    let normalized = normalize_path(path);

    if let Some(kind) = reserved_kind(&normalized) {
        if !surface.serves_control_plane() {
            return Err(absent_app(&normalized));
        }
        return Ok(ResolvedRoute::Reserved { kind });
    }

    if let Some((plugin, worker, remainder)) =
        index.plugin_for_path_excluding(&normalized, excluded_bases, surface)
    {
        require_data_plane_visibility(&worker, allow_internal)?;
        return Ok(ResolvedRoute::PluginBase {
            plugin: Box::new(plugin),
            worker,
            remainder,
        });
    }

    match PathParser::parse(&normalized) {
        // (EDG-118) What does not answer on `surface` is not looked up: the
        // error is the one of an app that does not exist. (EDG-220) That
        // answer goes to the app of the root, unless the name itself is of
        // EdgeR: `cpanel` and `webide` stay refused with or without one.
        Ok(parsed) if !surface.serves_app(&parsed.name) => name_absence(
            index,
            surface,
            allow_internal,
            &normalized,
            &parsed.name,
            absent_app(&normalized),
        ),
        Ok(parsed) => {
            let resolved = if allow_internal {
                index.resolve_worker(&parsed.name, parsed.version.as_deref())
            } else {
                index.resolve_public_worker(&parsed.name, parsed.version.as_deref())
            };
            // (EDG-220) The name answers "no such app" on this origin —
            // no app, hidden app, unknown version — and the route below
            // takes the answer.
            let worker = match resolved {
                Ok(worker) => worker,
                Err(absence) => {
                    return name_absence(
                        index,
                        surface,
                        allow_internal,
                        &normalized,
                        &parsed.name,
                        absence,
                    )
                }
            };
            if let Err(absence) = require_data_plane_visibility(&worker, allow_internal) {
                return name_absence(
                    index,
                    surface,
                    allow_internal,
                    &normalized,
                    &parsed.name,
                    absence,
                );
            }
            Ok(ResolvedRoute::Worker {
                kind_hint: worker.kind.clone(),
                rewritten_path: parsed.remainder,
                version_pinned: parsed.version.is_some(),
                worker,
            })
        }
        Err(err) if err.code == "HOMEPAGE" => root_fallback(
            index,
            surface,
            allow_internal,
            // Every spelling of the empty path arrives at `/`, as today.
            "/",
            CoreError::new("NOT_FOUND", "no homepage configured"),
        )
        .map_or_else(
            || Err(CoreError::new("NOT_FOUND", "no homepage configured")),
            Ok,
        ),
        // (EDG-220) `/@alice` alone cannot name an app: the root app takes it
        // too, and without one the error is the one of today.
        Err(err) => name_absence(index, surface, allow_internal, &normalized, "", err),
    }
}

/// (EDG-220) The root app's route for the path: the app with `base: /` that
/// answers `surface` and is visible takes `absence` with it, so a refusal of
/// the route guard on this origin answers exactly what the absence answers.
/// `None` when there is no root app, when it does not answer on `surface`
/// (the console host answers no user app, EDG-118), when the path is of
/// EdgeR in any spelling, or when the app is not visible.
fn root_fallback(
    index: &ManifestIndex,
    surface: HostSurface,
    allow_internal: bool,
    path: &str,
    absence: CoreError,
) -> Option<ResolvedRoute> {
    // (EDG-220) What is of EdgeR stays of EdgeR on every surface, in every
    // spelling the router refuses a base over (EDG-103): the root app takes
    // only what answers "no such app" today.
    if names_edge_r_path(path) {
        return None;
    }
    let worker = index.homepage()?;
    if !surface.serves_app(&worker.name) {
        return None;
    }
    require_data_plane_visibility(&worker, allow_internal).ok()?;
    Some(ResolvedRoute::HomepageFallback {
        worker,
        rewritten_path: normalize_path(path),
        absence: Box::new(absence),
    })
}

/// The names that answer on EdgeR's own address whatever the surface: the
/// fixed routes of the pipeline (the control plane, `/health`, `/metrics`)
/// and `/.well-known`. Core app names are of EdgeR too (`is_core_app`).
const EDGE_R_NAMES: [&str; 8] = [
    "api",
    "health",
    "healthz",
    "livez",
    "metrics",
    "ready",
    "readyz",
    ".well-known",
];

/// Whether `path` names a path of EdgeR — a core app or one of the fixed
/// routes — in any of the EDG-103 spellings. The reading is the one of
/// `claims_core_path` (percent escapes decoded, `\` as a slash, empty and
/// `.` segments skipped, a name with an `@version` suffix): what a `..`
/// removes depends on who resolves it, so with one of them the name counts
/// in any segment. Case matters, as in the router. Change the two together.
fn names_edge_r_path(path: &str) -> bool {
    let decoded = crate::manifest_index_stub::percent_decode_fully(path).replace('\\', "/");
    let segments: Vec<&str> = decoded
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    let checked = if segments.contains(&"..") {
        segments.len()
    } else {
        1
    };
    segments.iter().take(checked).any(|segment| {
        let name = segment.split('@').next().unwrap_or_default();
        crate::manifest_index_stub::is_core_app(name) || EDGE_R_NAMES.contains(&name)
    })
}

/// (EDG-220) The single decision of what answers "no such app" on a name
/// route: the root app when there is one that answers this surface, the
/// absence otherwise. A name of EdgeR (`cpanel`, `webide`) never falls to the
/// root app: it is refused today and stays refused on every surface (EDG-103,
/// EDG-118). The pipeline calls it for the refusal of the route guard after
/// the choice of the version, which is the absence of that app (EDG-31 F2).
/// An internal request names the app that it wants: the job of the cron of an
/// app that was removed must fail, and not run in the root app with the
/// internal mark.
pub(crate) fn name_absence(
    index: &ManifestIndex,
    surface: HostSurface,
    allow_internal: bool,
    path: &str,
    name: &str,
    absence: CoreError,
) -> Result<ResolvedRoute, CoreError> {
    if allow_internal || crate::manifest_index_stub::is_core_app(name) {
        return Err(absence);
    }
    root_fallback(index, surface, allow_internal, path, absence.clone()).ok_or(absence)
}

/// The error of `path` when no app has the name in it.
pub(crate) fn absent_app(path: &str) -> CoreError {
    match PathParser::parse(path) {
        Ok(parsed) => CoreError::new("NOT_FOUND", format!("worker not found: {}", parsed.name)),
        Err(err) => err,
    }
}

/// Resolve exact vhost mappings before shell fallback. On an owned Host
/// every path goes to the owning worker (reserved paths do not apply);
/// Hosts without an owner keep the reserved paths.
pub fn resolve_host_route(
    path: &str,
    host: Option<&str>,
    index: &ManifestIndex,
) -> Result<Option<ResolvedRoute>, CoreError> {
    resolve_host_route_with_internal(path, host, index, false)
}

pub(crate) fn resolve_host_route_with_internal(
    path: &str,
    host: Option<&str>,
    index: &ManifestIndex,
    allow_internal: bool,
) -> Result<Option<ResolvedRoute>, CoreError> {
    let normalized = normalize_path(path);

    // Domínio com dono é inteiro do app (D6): toda a requisição vai para o
    // worker dono e os caminhos reservados não se aplicam. Sem versão
    // servindo, o host não pode cair nas rotas por nome nem no control plane.
    if let Some(host) = host {
        if let Some(owner) = index.host_owner(host) {
            return match index.worker_for_host(host) {
                Some(worker) => {
                    require_data_plane_visibility(&worker, allow_internal)?;
                    Ok(Some(ResolvedRoute::Worker {
                        kind_hint: worker.kind.clone(),
                        rewritten_path: normalized,
                        version_pinned: false,
                        worker,
                    }))
                }
                None => Err(CoreError::new(
                    "NOT_FOUND",
                    format!("no version of {owner} serves host {host}"),
                )),
            };
        }
    }

    if let Some(kind) = reserved_kind(&normalized) {
        return Ok(Some(ResolvedRoute::Reserved { kind }));
    }

    Ok(None)
}

fn require_data_plane_visibility(
    worker: &WorkerRef,
    allow_internal: bool,
) -> Result<(), CoreError> {
    if allow_internal || worker.config.visibility == WorkerVisibility::Public {
        Ok(())
    } else {
        Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {}", worker.name),
        ))
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn parser_namespaced_with_version() {
        let parsed = PathParser::parse("/@acme/app@1.0.0/foo").unwrap();
        assert_eq!(parsed.name, "@acme/app");
        assert_eq!(parsed.version.as_deref(), Some("1.0.0"));
        assert_eq!(parsed.remainder, "/foo");
    }
}
