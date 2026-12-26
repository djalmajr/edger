//! The host a request is routed by (EDG-118).
//!
//! A proxy in front of EdgeR chooses its route from the same text. When EdgeR
//! cannot read that text it cannot know on which side of the proxy the request
//! came in, so it answers 400 `INVALID_HOST` before anything else looks at the
//! request, with and without `EDGER_APPS_URL`. After `settle_host`, `Host` is
//! the only place where the host of a request is read.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::http::{header, HeaderValue, Request};
use edger_core::is_readable_authority;
use tokio::time::Instant;

/// One line in this time goes to the log, for all the refusals together.
const LOG_WINDOW: Duration = Duration::from_secs(60);
/// Bytes of the refused value that the line shows.
const LOGGED_BYTES: usize = 100;

/// The refused text, cut to what the log shows.
#[derive(Debug, PartialEq)]
pub(crate) struct InvalidHost(String);

impl InvalidHost {
    fn new(raw: &[u8]) -> Self {
        let shown = &raw[..raw.len().min(LOGGED_BYTES)];
        Self(String::from_utf8_lossy(shown).into_owned())
    }
}

/// Checks the host of a request and leaves it in `Host`. HTTP/2 brings it in
/// `:authority`, which the server puts in the URI, and HTTP/1.1 may send the
/// same form: it replaces a different `Host` (RFC 9112, section 3.2.2), which
/// has to be readable too. An absent or an empty one is no host.
pub(crate) fn settle_host<B>(req: &mut Request<B>) -> Result<(), InvalidHost> {
    let mut fields = req.headers().get_all(header::HOST).iter();
    if let Some(field) = fields.next() {
        let readable = field.to_str().is_ok_and(is_readable_authority);
        if !readable || fields.next().is_some() {
            return Err(InvalidHost::new(field.as_bytes()));
        }
    }
    let Some(authority) = req.uri().authority() else {
        return Ok(());
    };
    // `userinfo@` is not part of the host of a URI (D20).
    let authority = authority.as_str().rsplit('@').next().unwrap_or_default();
    let refused = || InvalidHost::new(authority.as_bytes());
    if !is_readable_authority(authority) {
        return Err(refused());
    }
    let host = authority.strip_suffix(':').unwrap_or(authority);
    let host = HeaderValue::from_str(host).map_err(|_| refused())?;
    req.headers_mut().insert(header::HOST, host);
    Ok(())
}

/// Tells the operator about the refusals without a line for each one.
#[derive(Default)]
pub(crate) struct InvalidHostLog {
    state: Mutex<LogState>,
}

#[derive(Default)]
struct LogState {
    last: Option<Instant>,
    silent: u64,
}

impl InvalidHostLog {
    pub(crate) fn record(&self, refused: &InvalidHost) {
        if let Some(silent) = self.admits() {
            tracing::warn!(
                code = "INVALID_HOST",
                host = ?refused.0,
                refused_since_the_last_line = silent,
                "refused a request whose Host cannot be read; when a proxy sends it, make the proxy send one plain host name"
            );
        }
    }

    /// How many refusals had no line since the last one, when this one has.
    fn admits(&self) -> Option<u64> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .last
            .is_some_and(|last| now.duration_since(last) < LOG_WINDOW)
        {
            state.silent += 1;
            return None;
        }
        state.last = Some(now);
        Some(std::mem::take(&mut state.silent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn many_refusals_make_one_line_a_minute() {
        let log = InvalidHostLog::default();
        assert_eq!(log.admits(), Some(0));
        for _ in 0..1000 {
            assert_eq!(log.admits(), None);
        }
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(log.admits(), Some(1000));
        assert_eq!(log.admits(), None);
    }

    #[test]
    fn the_line_shows_only_the_start_of_the_value() {
        let refused = InvalidHost::new("a%0a".repeat(2048).as_bytes());
        assert_eq!(refused.0.len(), 100);
        let bytes = InvalidHost::new(b"a\xff\nb");
        assert_eq!(format!("{:?}", bytes.0), "\"a\u{fffd}\\nb\"");
    }
}
