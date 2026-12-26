//! The scope of the service worker of an app (EDG-135).
//!
//! An app without its own host shares the origin of the console, and there its
//! service worker may control only the path of the app. A browser takes the
//! widest scope of a service worker from two places, and each one has a rule:
//!
//! - the `Service-Worker-Allowed` header of the script: no app sends it (see
//!   `shared_origin`);
//! - without the header, the directory of the script: a request for a script
//!   is refused when that directory is not inside the path of the app.
//!
//! The answer to an accepted request is the script itself, never a 304
//! (EDG-136).
//!
//! With an address of their own for the apps (EDG-118), no app answers on the
//! console host any more, but a service worker registered there before still
//! does, inside the browser. A request for any script there gets one that
//! removes itself.
//!
//! On the own host of the app the whole origin is of the app, and neither rule
//! applies. The caller decides when they do.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::{
    header, HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode,
};
use edger_core::CoreError;
use tokio::time::Instant;

use crate::manifest_index_stub::is_core_app;
use crate::router::PathParser;

/// A browser sends it, as `script`, with every request for the script of a
/// service worker.
const SERVICE_WORKER: HeaderName = HeaderName::from_static("service-worker");

/// One refusal per version in this time goes to the operational events.
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);
/// Versions remembered at once. With all of them inside the window, the
/// refusals of another version are not recorded.
const MAX_REFUSED_VERSIONS: usize = 1024;

/// Any value of the header counts.
pub(crate) fn asks_for_script(headers: &HeaderMap) -> bool {
    headers.contains_key(SERVICE_WORKER)
}

/// It takes the place of the script that a browser has and ends its
/// registration. Only then it loads again the pages that the old one controlled,
/// so they come from the server. It never claims a page: one that registers it
/// at each load could then load again for ever.
const REMOVAL_SCRIPT: &str = r#"self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => {
  event.waitUntil((async () => {
    await self.registration.unregister();
    for (const page of await self.clients.matchAll({ type: "window" })) {
      page.navigate(page.url).catch(() => {});
    }
  })());
});
"#;

/// (EDG-118) Whether a request to the console host asks for the script of an
/// app. The path decides nothing else, so the answer does not tell which apps
/// exist.
pub(crate) fn asks_for_removal(req: &Request<Body>) -> bool {
    matches!(*req.method(), Method::GET | Method::HEAD)
        && asks_for_script(req.headers())
        && !PathParser::parse(req.uri().path()).is_ok_and(|parsed| is_core_app(&parsed.name))
}

pub(crate) fn removal_script() -> Response<Body> {
    let mut response = Response::new(Body::from(REMOVAL_SCRIPT));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/javascript; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // Before EDG-135 an app could have a wider scope than its script, and a
    // browser takes the new script only when the scope still fits.
    headers.insert(
        HeaderName::from_static("service-worker-allowed"),
        HeaderValue::from_static("/"),
    );
    response
}

/// Refuses the script of a service worker outside the path of the app. `path`
/// is the one of the request, before any rewrite, and `base_path` is where the
/// app answers (`/` for the root).
pub(crate) fn refuse_wide_script(path: &str, base_path: &str) -> Result<(), CoreError> {
    if is_inside(path, base_path) {
        return Ok(());
    }
    Err(CoreError::new(
        "SERVICE_WORKER_SCOPE",
        "without its own host, an app can register a service worker only from a script inside \
         its own path; to use a wider scope, give the app its own host (`hosts` in the manifest)",
    ))
}

/// Without them neither the app nor EdgeR has a reason to answer 304.
pub(crate) fn drop_validators(headers: &mut HeaderMap) {
    headers.remove(header::IF_NONE_MATCH);
    headers.remove(header::IF_MODIFIED_SINCE);
}

/// Refuses a 304, and tells caches that the answer depends on the header.
pub(crate) fn finish_script(response: &mut Response<Body>) -> Result<(), CoreError> {
    if response.status() == StatusCode::NOT_MODIFIED {
        return Err(CoreError::new(
            "SERVICE_WORKER_NOT_MODIFIED",
            "the app answered 304 to a request for a service worker script that had no \
             If-None-Match or If-Modified-Since; it has to answer with the script",
        ));
    }
    let headers = response.headers_mut();
    let listed = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|name| name.trim().eq_ignore_ascii_case(SERVICE_WORKER.as_str()));
    if !listed {
        headers.append(header::VARY, HeaderValue::from_static("service-worker"));
    }
    Ok(())
}

/// Which refusals become an operational event: one per app and version in each
/// `REFUSAL_WINDOW`, for all the requests of this instance together.
#[derive(Default)]
pub(crate) struct RefusalLimit {
    recorded: Mutex<HashMap<(String, String), Instant>>,
}

impl RefusalLimit {
    /// Whether to record this refusal. The check and the note that it was
    /// recorded are one step under the lock.
    pub(crate) fn admits(&self, worker: &str, version: &str) -> bool {
        let now = Instant::now();
        let recent = |at: &Instant| now.duration_since(*at) < REFUSAL_WINDOW;
        let key = (worker.to_owned(), version.to_owned());
        let mut recorded = self.recorded.lock().unwrap_or_else(PoisonError::into_inner);
        if recorded.get(&key).is_some_and(recent) {
            return false;
        }
        if recorded.len() >= MAX_REFUSED_VERSIONS {
            recorded.retain(|_, at| recent(at));
            if recorded.len() >= MAX_REFUSED_VERSIONS {
                return false;
            }
        }
        recorded.insert(key, now);
        true
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_versions_remembered_are_bounded() {
        let limit = RefusalLimit::default();
        for n in 0..1024 {
            assert!(limit.admits("app", &n.to_string()), "{n}");
        }
        assert!(!limit.admits("app", "one more"));
        assert_eq!(limit.recorded.lock().unwrap().len(), 1024);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(limit.admits("app", "one more"));
        assert_eq!(limit.recorded.lock().unwrap().len(), 1);
    }
}
