//! The scope of the service worker of an app (EDG-135).
//!
//! An app without its own host shares the origin of the console, and there its
//! service worker may control only the path of the app. A browser takes the
//! widest scope of a service worker from two places, and each one has a rule:
//!
//! - the `Service-Worker-Allowed` header of the script: no app sends it;
//! - without the header, the directory of the script: a request for a script
//!   is refused when that directory is not inside the path of the app.
//!
//! On the own host of the app the whole origin is of the app, and neither rule
//! applies. The caller decides when they do.

use axum::http::{HeaderMap, HeaderName};
use edger_core::CoreError;

/// A browser sends it, as `script`, with every request for the script of a
/// service worker.
const SERVICE_WORKER: HeaderName = HeaderName::from_static("service-worker");
const SERVICE_WORKER_ALLOWED: HeaderName = HeaderName::from_static("service-worker-allowed");

/// Refuses the script of a service worker outside the path of the app. `path`
/// is the one of the request, before any rewrite, and `base_path` is where the
/// app answers (`/` for the root). Any value of the header counts.
pub(crate) fn refuse_wide_script(
    headers: &HeaderMap,
    path: &str,
    base_path: &str,
) -> Result<(), CoreError> {
    if !headers.contains_key(SERVICE_WORKER) || is_inside(path, base_path) {
        return Ok(());
    }
    Err(CoreError::new(
        "SERVICE_WORKER_SCOPE",
        "without its own host, an app can register a service worker only from a script inside \
         its own path; to use a wider scope, give the app its own host (`hosts` in the manifest)",
    ))
}

pub(crate) fn strip_allowed_scope(headers: &mut HeaderMap) {
    headers.remove(SERVICE_WORKER_ALLOWED);
}

/// Whether the directory of `path` is `<base_path>/` or below it. The prefix is
/// compared as written, so a repeated slash before the app is outside.
fn is_inside(path: &str, base_path: &str) -> bool {
    let base = base_path.trim_end_matches('/');
    !base.is_empty()
        && path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
        && !is_ambiguous(path)
}

/// A browser resolves dot segments and `\` before it sends a path, and accepts
/// no service worker with an escaped separator, so these come from something
/// else, which may read the path in another way.
fn is_ambiguous(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains('\\')
        || path.contains("%2f")
        || path.contains("%5c")
        || path
            .split('/')
            .any(|segment| matches!(segment.replace("%2e", ".").as_str(), "." | ".."))
}
