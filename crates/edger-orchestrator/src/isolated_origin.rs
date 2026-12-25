//! Static files for a page with an isolated origin (EDG-130).
//!
//! The Preview of the WebIDE is a sandboxed iframe without
//! `allow-same-origin`, so its page has an opaque origin: the browser sends
//! `Origin: null` and needs a CORS answer for a module script, a font or a
//! `fetch` of a file. This module gives that answer, without credentials, and
//! only for the files that EdgeR itself serves for a user app. The caller
//! decides which responses those are.

use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};

/// What the rule needs from a request, read before the dispatch consumes it.
#[derive(Clone, Copy)]
pub(crate) struct FileRequest {
    reads: bool,
    isolated: bool,
}

impl FileRequest {
    pub(crate) fn new(method: &Method, headers: &HeaderMap) -> Self {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        // Exactly one field with exactly `null`: a repeated field, a list or
        // another case is not what a browser sends for an opaque origin.
        let isolated =
            origins.next().is_some_and(|origin| origin == "null") && origins.next().is_none();
        Self {
            reads: matches!(*method, Method::GET | Method::HEAD),
            isolated,
        }
    }

    /// `Vary: Origin` goes on every answer of the file, whatever the origin of
    /// this request: a shared cache must not give one answer to the other.
    pub(crate) fn finish(self, status: StatusCode, headers: &mut HeaderMap) {
        if !self.reads || !matches!(status, StatusCode::OK | StatusCode::NOT_MODIFIED) {
            return;
        }
        headers.append(header::VARY, HeaderValue::from_static("origin"));
        if self.isolated {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
        }
    }
}
