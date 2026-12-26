//! Buntime-compatible path resolution (story 05.02).
//!
//! Mapping table (Buntime -> Rust):
//! - `/health`, `/ready` -> `Reserved`
//! - `/api`, `/.well-known/*` -> `Reserved`
//! - exact `Host` alias -> `Worker` before shell fallback
//! - plugin `base` prefix -> `PluginBase` (longest match wins)
//! - `/name`, `/name@ver`, `/@scope/name`, `/@scope/name@ver` -> `Worker`
//! - `/` or unknown path -> `HomepageFallback` when configured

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
    HomepageFallback {
        worker: WorkerRef,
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
        Ok(parsed) if !surface.serves_app(&parsed.name) => Err(absent_app(&normalized)),
        Ok(parsed) => {
            let worker = if allow_internal {
                index.resolve_worker(&parsed.name, parsed.version.as_deref())?
            } else {
                index.resolve_public_worker(&parsed.name, parsed.version.as_deref())?
            };
            require_data_plane_visibility(&worker, allow_internal)?;
            Ok(ResolvedRoute::Worker {
                kind_hint: worker.kind.clone(),
                rewritten_path: parsed.remainder,
                version_pinned: parsed.version.is_some(),
                worker,
            })
        }
        Err(err) if err.code == "HOMEPAGE" => match index.homepage() {
            Some(worker) if surface.serves_app(&worker.name) => {
                require_data_plane_visibility(&worker, allow_internal)?;
                Ok(ResolvedRoute::HomepageFallback { worker })
            }
            _ => Err(CoreError::new("NOT_FOUND", "no homepage configured")),
        },
        Err(err) => Err(err),
    }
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
