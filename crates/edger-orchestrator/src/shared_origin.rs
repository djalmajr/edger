//! Response headers that act on a whole origin (EDG-136).
//!
//! A browser applies these headers to every page of the origin of the answer,
//! not only to the page that brought them. An app without its own host shares
//! the origin of the console, so its answers do not carry them there; on its
//! own host it decides for its origin. The caller decides which one it is.

use axum::http::{header, HeaderMap, HeaderName};

const WHOLE_ORIGIN_HEADERS: [HeaderName; 11] = [
    HeaderName::from_static("accept-ch"),
    HeaderName::from_static("alt-svc"),
    HeaderName::from_static("clear-site-data"),
    HeaderName::from_static("nel"),
    HeaderName::from_static("origin-agent-cluster"),
    HeaderName::from_static("report-to"),
    HeaderName::from_static("reporting-endpoints"),
    HeaderName::from_static("service-worker-allowed"),
    HeaderName::from_static("set-login"),
    header::STRICT_TRANSPORT_SECURITY,
    HeaderName::from_static("use-as-dictionary"),
];

/// Removes every value of each header, whatever its case.
pub(crate) fn strip_whole_origin_headers(headers: &mut HeaderMap) {
    for name in &WHOLE_ORIGIN_HEADERS {
        headers.remove(name);
    }
}
