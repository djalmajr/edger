//! The client side of the WebSockets of the apps on workerd (EDG-216).
//!
//! The app decides about the request, and its 101 goes to the client like any
//! other answer. Only then the two connections are joined, and EdgeR passes the
//! bytes on without reading them. A WebSocket holds no slot of the pool, so what
//! bounds them is here: how many there are in all and for each app, counted from
//! before the app sees the request until the connection ends.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::http::{header, HeaderValue, Request, Response};
use bytes::BytesMut;
use edger_core::{BodyStream, CoreError, IsolationError, JoinConnection};
use futures_util::{stream, StreamExt};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The refusal of a WebSocket for which there is no room.
pub const WEBSOCKET_CAPACITY: &str = "WEBSOCKET_CAPACITY";

const MAX_CONNECTIONS_ENV: &str = "EDGER_WEBSOCKET_MAX_CONNECTIONS";
const MAX_PER_APP_ENV: &str = "EDGER_WEBSOCKET_MAX_CONNECTIONS_PER_APP";
const DEFAULT_MAX_CONNECTIONS: usize = 1024;
const DEFAULT_MAX_PER_APP: usize = 256;
/// Read from the client at a time.
const READ_SIZE: usize = 8 * 1024;

/// How many WebSockets may be open at once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WebSocketLimits {
    /// In the whole process; `0` accepts none.
    pub total: usize,
    pub per_app: usize,
}

impl WebSocketLimits {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let limit = |name: &str, default: usize, least: usize| {
            let Some(raw) = lookup(name) else {
                return default;
            };
            match raw.trim().parse() {
                Ok(limit) if limit >= least => limit,
                _ => {
                    tracing::warn!(
                        variable = name,
                        "invalid WebSocket limit; using the default"
                    );
                    default
                }
            }
        };
        Self {
            total: limit(MAX_CONNECTIONS_ENV, DEFAULT_MAX_CONNECTIONS, 0),
            per_app: limit(MAX_PER_APP_ENV, DEFAULT_MAX_PER_APP, 1),
        }
    }
}

/// What `/metrics` says about one app.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WebSocketCounts {
    /// Places taken now.
    pub open: usize,
    /// Accepted by the app so far.
    pub accepted: u64,
    /// Refused because there was no room.
    pub refused: u64,
}

/// The WebSockets of this EdgeR.
pub struct WebSockets {
    limits: WebSocketLimits,
    /// By the whole name of the app.
    apps: Mutex<BTreeMap<String, WebSocketCounts>>,
}

impl WebSockets {
    pub fn new(limits: WebSocketLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            apps: Mutex::default(),
        })
    }

    fn apps(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, WebSocketCounts>> {
        self.apps.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for one more WebSocket of `app`, before the app is asked.
    pub(crate) fn reserve(self: &Arc<Self>, app: &str) -> Result<Place, CoreError> {
        let mut apps = self.apps();
        let total: usize = apps.values().map(|counts| counts.open).sum();
        let counts = apps.entry(app.to_owned()).or_default();
        if total >= self.limits.total || counts.open >= self.limits.per_app {
            counts.refused += 1;
            return Err(CoreError::new(
                WEBSOCKET_CAPACITY,
                "no room for another WebSocket now",
            ));
        }
        counts.open += 1;
        Ok(Place {
            sockets: Arc::clone(self),
            app: app.to_owned(),
        })
    }

    pub fn counts(&self) -> BTreeMap<String, WebSocketCounts> {
        self.apps().clone()
    }
}

/// One place of [`WebSockets`], given back when it is dropped.
pub(crate) struct Place {
    sockets: Arc<WebSockets>,
    app: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(counts) = self.sockets.apps().get_mut(&self.app) {
            counts.open -= 1;
        }
    }
}

/// A request that opens a WebSocket, while the app did not answer it.
pub(crate) struct Opening {
    client: OnUpgrade,
    place: Place,
}

impl Opening {
    /// `None` for a request that opens none, or that came in a way that cannot
    /// become one. The app must not see an `Upgrade` then, as RFC 9110 (7.8) lets
    /// a server ignore it.
    pub(crate) fn of(
        req: &mut Request<Body>,
        sockets: &Arc<WebSockets>,
        app: &str,
        joinable: bool,
    ) -> Result<Option<Self>, CoreError> {
        let Some(client) = req
            .extensions_mut()
            .remove::<OnUpgrade>()
            .filter(|_| joinable)
        else {
            req.headers_mut().remove(header::UPGRADE);
            return Ok(None);
        };
        if !has_token(req, header::UPGRADE, "websocket")
            || !has_token(req, header::CONNECTION, "upgrade")
        {
            return Ok(None);
        }
        let place = sockets.reserve(app)?;
        Ok(Some(Self { client, place }))
    }

    /// The 101 of the app for the client. Both are joined when it was sent.
    pub(crate) fn accept(self, response: &mut Response<Body>, join: JoinConnection) {
        let headers = response.headers_mut();
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        let Self { client, place } = self;
        if let Some(counts) = place.sockets.apps().get_mut(&place.app) {
            counts.accepted += 1;
        }
        tokio::spawn(async move {
            // An error: the client left before it got the answer.
            if let Ok(client) = client.await {
                pass_on(client, join).await;
            }
            drop(place);
        });
    }
}

fn has_token(req: &Request<Body>, name: header::HeaderName, token: &str) -> bool {
    req.headers()
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(token))
}

/// Until the app ends its side, or the client cannot be written to.
async fn pass_on(client: Upgraded, join: JoinConnection) {
    let (from_client, mut to_client) = tokio::io::split(TokioIo::new(client));
    let sent: BodyStream = Box::pin(stream::unfold(
        (from_client, BytesMut::new()),
        |(mut from_client, mut buffer)| async move {
            buffer.reserve(READ_SIZE);
            match from_client.read_buf(&mut buffer).await {
                Ok(0) => None,
                Ok(_) => Some((Ok(buffer.split().freeze()), (from_client, buffer))),
                Err(err) => {
                    let err = IsolationError::new("CLIENT_IO", err.to_string());
                    Some((Err(err), (from_client, buffer)))
                }
            }
        },
    ));
    let mut answers = join(sent);
    while let Some(Ok(bytes)) = answers.next().await {
        if to_client.write_all(&bytes).await.is_err() {
            break;
        }
    }
    let _ = to_client.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(total: usize, per_app: usize) -> Arc<WebSockets> {
        WebSockets::new(WebSocketLimits { total, per_app })
    }

    #[test]
    fn a_place_is_of_one_app_and_comes_back() {
        let sockets = limits(3, 2);
        let first = sockets.reserve("a").unwrap();
        let _second = sockets.reserve("a").unwrap();
        let refused = sockets.reserve("a").err().unwrap();
        assert_eq!(refused.code, WEBSOCKET_CAPACITY);
        let _other = sockets.reserve("b").unwrap();
        assert!(sockets.reserve("c").is_err(), "the total is for all");
        drop(first);
        let _third = sockets.reserve("a").unwrap();
        let a = sockets.counts()["a"];
        assert_eq!((a.open, a.refused), (2, 1));
    }

    #[test]
    fn zero_accepts_none() {
        assert!(limits(0, 1).reserve("a").is_err());
    }

    #[test]
    fn the_limits_come_from_the_environment() {
        let read = |total: &str, per_app: &str| {
            WebSocketLimits::from_lookup(|name| match name {
                MAX_CONNECTIONS_ENV => Some(total.to_owned()),
                MAX_PER_APP_ENV => Some(per_app.to_owned()),
                _ => None,
            })
        };
        let limits = |total, per_app| WebSocketLimits { total, per_app };
        assert_eq!(read("0", " 7 "), limits(0, 7));
        assert_eq!(read("-1", "0"), limits(1024, 256));
        assert_eq!(
            WebSocketLimits::from_lookup(|_| None),
            limits(1024, 256),
            "the defaults"
        );
    }

    #[test]
    fn a_request_that_cannot_be_joined_loses_its_upgrade() {
        let sockets = limits(1, 1);
        let request = || {
            Request::builder()
                .header("connection", "keep-alive, Upgrade")
                .header("upgrade", "websocket")
                .body(Body::empty())
                .unwrap()
        };
        // Without the connection of a server behind it.
        let mut req = request();
        let opening = Opening::of(&mut req, &sockets, "a", true).unwrap();
        assert!(opening.is_none());
        assert!(!req.headers().contains_key("upgrade"));
        assert_eq!(sockets.counts().get("a"), None, "no place was taken");
    }
}
