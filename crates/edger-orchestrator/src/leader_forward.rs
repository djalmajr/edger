//! (EDG-234) An instance on standby forwards the visits of apps that keep
//! data on workerd to the instance that leads, over a Unix socket next to
//! the leader lock. The leader serves the same router on that socket, so
//! nothing reaches an app that the public port would not give.
//!
//! The socket exists only while this process holds the leader lock and only
//! in an installation whose engine is workerd. A standby that finds no
//! socket, or a refused connection, serves the visit as before: it waits
//! for the data. A request that may have reached a process is never sent
//! again.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Request, Response};
use axum::Router;
use edger_core::WorkerRef;
use hyper::body::Bytes;
use tokio::net::UnixStream;

/// Header the leader sets, only on the socket, when no process received the
/// request. The standby strips it before the answer leaves.
pub const NOT_RUN_HEADER: &str = "x-edger-leader-not-run";
/// Private header carrying the visitor's `SocketAddr` (address and port)
/// from a standby to the leader. The leader reads it only on the socket,
/// removes it always there, and never forwards it to an app.
pub const PEER_HEADER: &str = "x-edger-leader-peer";
/// The answer when the leader may have run the request and no answer came.
pub const LEADER_LOST: &str = "WORKERD_LEADER_LOST";
/// How long a standby waits to connect to the leader.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Extra time over the version's timeout and queue timeout, for the head.
pub const HEAD_SLACK: Duration = Duration::from_secs(5);

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
];

fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP.contains(&name.to_ascii_lowercase().as_str())
}

/// Whether the version resolved here keeps data that only the leader opens.
/// One rule for the pool and the `Keeper`: a store, or a `triggers.crons`
/// state. (A `wakes` only version starts without the data folder.)
pub fn keeps_data(worker: &WorkerRef) -> bool {
    worker.config.workerd_data.stores || worker.config.workerd_data.crons
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ForwardDecision {
    pub role_standby: bool,
    pub engine_workerd: bool,
    pub keeps_data: bool,
    pub is_core: bool,
    pub is_invoke: bool,
    pub is_internal: bool,
    pub is_websocket: bool,
    pub already_forwarded: bool,
    pub has_socket: bool,
    /// The request already came by the socket: forwarding it again would
    /// loop between the two instances.
    pub via_socket: bool,
}

/// Decision 3 of EDG-234: forward only from a standby, only on workerd, only
/// for a version that keeps data, never for a core app, `invoke`, the cron
/// or an internal visit, never for a WebSocket upgrade, never twice, and
/// never for a request that already came by the socket.
pub fn should_forward(d: ForwardDecision) -> bool {
    d.role_standby
        && d.engine_workerd
        && d.keeps_data
        && !d.is_core
        && !d.is_invoke
        && !d.is_internal
        && !d.is_websocket
        && !d.already_forwarded
        && d.has_socket
        && !d.via_socket
}

pub fn asks_for_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
        })
}

/// The connections the accept loop has spawned, so `stop` can wait for
/// them inside the same drain as the connections of the port.
#[derive(Default)]
pub struct Connections {
    handles: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Connections {
    fn push(&self, handle: tokio::task::JoinHandle<()>) {
        if let Ok(mut handles) = self.handles.lock() {
            handles.retain(|handle| !handle.is_finished());
            handles.push(handle);
        }
    }

    /// Wait until every connection ended, or `deadline` (no deadline:
    /// until they all end).
    pub async fn wait_until_done(&self, deadline: Option<tokio::time::Instant>) -> bool {
        loop {
            let pending = self
                .handles
                .lock()
                .map(|handles| {
                    handles
                        .iter()
                        .filter(|handle| !handle.is_finished())
                        .count()
                })
                .unwrap_or(0);
            if pending == 0 {
                return true;
            }
            let Some(deadline) = deadline else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Accept what is already in the backlog, then stop. Called when the
/// socket file is gone, so no new connection can arrive: what was
/// accepted gets served, and what was not yet accepted is served now
/// instead of being dropped with the listener.
async fn accept_backlog(
    listener: &tokio::net::UnixListener,
    app: &Router,
    connections: &Connections,
) {
    while let Ok(Ok((stream, _))) =
        tokio::time::timeout(Duration::from_millis(10), listener.accept()).await
    {
        connections.push(tokio::spawn(serve_connection(stream, app.clone())));
    }
}

/// The leader's socket while it leads.
pub struct LeaderSocket {
    path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    connections: Arc<Connections>,
}

impl LeaderSocket {
    /// Bind the socket and serve `app` on it. `None`, with one `warn`, when
    /// it cannot listen: everything then works as before the socket.
    /// A file a dead leader left is removed only when it is a socket, and
    /// never through a link; anything else keeps the bind from happening.
    /// Call it only after this instance is the leader.
    pub fn bind_and_serve(path: PathBuf, app: Router) -> Option<Self> {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_socket() {
                    if let Err(err) = std::fs::remove_file(&path) {
                        tracing::warn!(path = %path.display(), %err, "the leader socket of a dead leader was not removed");
                        return None;
                    }
                } else {
                    tracing::warn!(
                        path = %path.display(),
                        "the leader socket path is not a socket; not listening"
                    );
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "the leader socket path cannot be looked at");
                return None;
            }
        }
        let listener = match tokio::net::UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "the leader socket was not bound");
                return None;
            }
        };
        #[cfg(unix)]
        if let Err(err) =
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        {
            tracing::warn!(path = %path.display(), %err, "the leader socket permissions were not set");
        }
        let (shutdown, mut stopped) = tokio::sync::watch::channel(false);
        let connections = Arc::new(Connections::default());
        let task_connections = Arc::clone(&connections);
        let task = tokio::spawn(async move {
            let mut warned = false;
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => {
                        // Nobody connects any more (the file is gone): accept
                        // what is already in the backlog, then close.
                        accept_backlog(&listener, &app, &task_connections).await;
                        return;
                    }
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            task_connections.push(tokio::spawn(serve_connection(stream, app.clone())));
                        }
                        Err(err) => {
                            // Too many open files and the like: wait a
                            // little and go on, one `warn` for the run.
                            if !warned {
                                warned = true;
                                tracing::warn!(%err, "the leader socket could not accept a connection; trying again");
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
        });
        Some(Self {
            path,
            task: Some(task),
            shutdown,
            connections,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stop the socket: remove the file first, so nobody connects any
    /// more, then let the accept loop take what is in the backlog and close.
    /// What is in progress goes on: the caller gives the lock back and then
    /// waits for the connections it gets, or a slow client would keep the
    /// next leader out.
    pub async fn stop(mut self) -> Arc<Connections> {
        self.unlink();
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        Arc::clone(&self.connections)
    }

    /// Remove the file, when it is still a socket. A link, or anything
    /// else in the place, is left alone: it is not ours any more.
    fn unlink(&self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if meta.file_type().is_socket() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

impl Drop for LeaderSocket {
    fn drop(&mut self) {
        // A socket dropped without `stop` ends its listener and its file,
        // so a later leader never finds a dead one behind.
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.unlink();
    }
}

/// Extension on a request that arrived on the leader socket, so the
/// `not run` mark is set only for those and never for a public visit.
#[derive(Clone, Debug)]
pub struct ViaLeaderSocket;

/// Extension on a response the leader marked `not run`. Only the socket
/// service turns it into the private header, so a header an app forged
/// never crosses the socket.
#[derive(Clone, Debug)]
pub struct NotRunMark;

async fn serve_connection(stream: UnixStream, app: Router) {
    use tower::ServiceExt;
    let service = hyper::service::service_fn(move |mut request: Request<hyper::body::Incoming>| {
        let app = app.clone();
        request.extensions_mut().insert(ViaLeaderSocket);
        // The visitor's address, only from a standby: read it here, remove
        // it always, and put it back as the connection's peer. A value a
        // visitor sent never crosses the socket.
        let peer = request
            .headers_mut()
            .remove(PEER_HEADER)
            .and_then(|value| value.to_str().ok()?.parse::<SocketAddr>().ok());
        if let Some(peer) = peer {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
        }
        async move {
            let mut response = app.oneshot(request).await?;
            // The app's own copy of the private header never survives: only
            // the leader's mark, carried as an extension, becomes one.
            response.headers_mut().remove(NOT_RUN_HEADER);
            if response.extensions_mut().remove::<NotRunMark>().is_some() {
                response.headers_mut().insert(
                    HeaderName::from_static(NOT_RUN_HEADER),
                    HeaderValue::from_static("1"),
                );
            }
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    // One request per connection: the client sends `Connection: close`,
    // so the connection ends with its answer and an idle one does not
    // hold the drain. (`graceful_shutdown` on an idle connection would
    // close it before the request is read.)
    let connection = hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
    let _ = connection.await;
}

/// How one forward ended.
pub enum ForwardOutcome {
    /// The leader answered; the body streams from the leader.
    Response(Response<Body>),
    /// The leader said no process received the request: the original
    /// request, to serve once here.
    NotRun(Request<Body>),
    /// No socket, or the connection was refused before anything was sent:
    /// the original request, to serve as before.
    NoLeader(Request<Body>),
    /// The request may have been written and no answer came back: 502.
    Lost,
    /// The head did not arrive in time: 504.
    HeadTimeout,
    /// The body passed the limit of the app: the local 413.
    OverLimit,
}

fn rebuild(parts: &axum::http::request::Parts, body: Bytes) -> Request<Body> {
    Request::from_parts(parts.clone(), Body::from(body))
}

fn build_request(
    parts: &axum::http::request::Parts,
    request_id: &str,
    peer: Option<SocketAddr>,
) -> Request<http_body_util::Full<Bytes>> {
    let mut builder = Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone());
    let headers = builder.headers_mut().expect("request builder");
    for (name, value) in &parts.headers {
        if is_hop_by_hop(name.as_str())
            || name.as_str().eq_ignore_ascii_case(NOT_RUN_HEADER)
            || name.as_str().eq_ignore_ascii_case(PEER_HEADER)
            || name.as_str().eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    // The visitor's address goes in a private header, never through
    // `X-Forwarded-For`: the leader reads it only on the socket and the
    // app sees exactly the headers it would see on the leader.
    if let Some(peer) = peer {
        if let Ok(value) = HeaderValue::from_str(&peer.to_string()) {
            headers.insert(HeaderName::from_static(PEER_HEADER), value);
        }
    }
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert(HeaderName::from_static("x-request-id"), value);
    }
    builder
        .body(http_body_util::Full::new(hyper::body::Bytes::new()))
        .expect("request")
}

/// Forward one request to the leader over the socket. `head_timeout` covers
/// the handshake, the write and the answer head.
pub async fn forward_to_leader(
    socket_path: &Path,
    req: Request<Body>,
    request_id: &str,
    peer: Option<SocketAddr>,
    max_body_bytes: usize,
    head_timeout: Duration,
) -> ForwardOutcome {
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(_) => return ForwardOutcome::OverLimit,
    };
    let request = build_request(&parts, request_id, peer);
    let mut request = request;
    *request.body_mut() = http_body_util::Full::new(bytes.clone());
    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(socket_path)).await
    {
        Ok(Ok(stream)) => stream,
        _ => return ForwardOutcome::NoLeader(rebuild(&parts, bytes)),
    };
    let deadline = tokio::time::Instant::now() + head_timeout;
    let (mut sender, connection) = match tokio::time::timeout_at(
        deadline,
        hyper::client::conn::http1::Builder::new().handshake(hyper_util::rt::TokioIo::new(stream)),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        // Nothing was sent yet.
        Ok(Err(_)) => return ForwardOutcome::NoLeader(rebuild(&parts, bytes)),
        Err(_) => return ForwardOutcome::HeadTimeout,
    };
    tokio::spawn(connection);
    let response = match tokio::time::timeout_at(deadline, sender.send_request(request)).await {
        Ok(Ok(response)) => response,
        // The request may have been written.
        Ok(Err(_)) => return ForwardOutcome::Lost,
        Err(_) => return ForwardOutcome::HeadTimeout,
    };
    if response.headers().contains_key(NOT_RUN_HEADER) {
        return ForwardOutcome::NotRun(rebuild(&parts, bytes));
    }
    let (parts, incoming) = response.into_parts();
    let mut headers = HeaderMap::new();
    for (name, value) in parts.headers.iter() {
        if is_hop_by_hop(name.as_str()) || name.as_str().eq_ignore_ascii_case(NOT_RUN_HEADER) {
            continue;
        }
        // `content-length` stays: a download loses its size and a `HEAD`
        // its length without it, and the standby's compression layer
        // needs it to tell a small answer from a large one.
        headers.append(name.clone(), value.clone());
    }
    use futures_util::StreamExt;
    let body = Body::from_stream(http_body_util::BodyStream::new(incoming).map(
        |frame| match frame {
            Ok(frame) => match frame.into_data() {
                Ok(data) => Ok(data),
                Err(_) => Ok(Bytes::new()),
            },
            Err(err) => Err(std::io::Error::other(err.to_string())),
        },
    ));
    let mut builder = Response::builder().status(parts.status);
    if let Some(hdrs) = builder.headers_mut() {
        *hdrs = headers;
    }
    match builder.body(body) {
        Ok(response) => ForwardOutcome::Response(response),
        Err(_) => ForwardOutcome::Lost,
    }
}

pub fn head_timeout(worker: &WorkerRef) -> Duration {
    let timeout = Duration::from_millis(
        worker
            .config
            .timeout_ms
            .saturating_add(worker.config.queue_timeout_ms),
    );
    timeout.saturating_add(HEAD_SLACK)
}

/// The counters of forwarded visits, and which apps were already logged.
#[derive(Default)]
pub struct ForwardMetrics {
    counts: Mutex<[u64; 3]>,
    logged: Mutex<HashSet<(String, String)>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ForwardKind {
    Ok,
    Returned,
    Failed,
}

impl ForwardMetrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn record(&self, kind: ForwardKind) {
        let index = match kind {
            ForwardKind::Ok => 0,
            ForwardKind::Returned => 1,
            ForwardKind::Failed => 2,
        };
        if let Ok(mut counts) = self.counts.lock() {
            counts[index] += 1;
        }
    }

    /// Whether this app and version was logged at its first forward.
    pub fn first_forward(&self, worker: &str, version: &str) -> bool {
        if let Ok(mut logged) = self.logged.lock() {
            logged.insert((worker.to_owned(), version.to_owned()))
        } else {
            true
        }
    }

    pub fn prometheus(&self) -> String {
        let counts = self
            .counts
            .lock()
            .map(|counts| *counts)
            .unwrap_or([0, 0, 0]);
        format!(
            "edger_workerd_forwarded_total{{outcome=\"ok\"}} {}\nedger_workerd_forwarded_total{{outcome=\"returned\"}} {}\nedger_workerd_forwarded_total{{outcome=\"failed\"}} {}\n",
            counts[0], counts[1], counts[2]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_with_data(stores: bool, crons: bool) -> WorkerRef {
        let mut config = edger_core::parse_worker_config(&edger_core::WorkerManifest::default());
        config.workerd_data = edger_core::WorkerdDataUse {
            stores,
            crons,
            wakes: false,
        };
        WorkerRef {
            id: uuid::Uuid::new_v4(),
            name: "w".into(),
            version: "1.0.0".into(),
            dir: PathBuf::from("/nowhere"),
            kind: edger_core::ExecutionKind::FetchHandler,
            config,
            namespace: None,
        }
    }

    fn decision(worker: &WorkerRef) -> ForwardDecision {
        ForwardDecision {
            role_standby: true,
            engine_workerd: true,
            keeps_data: keeps_data(worker),
            is_core: false,
            is_invoke: false,
            is_internal: false,
            is_websocket: false,
            already_forwarded: false,
            has_socket: true,
            via_socket: false,
        }
    }

    #[test]
    fn only_a_standby_on_workerd_for_a_version_that_keeps_data_forwards() {
        assert!(should_forward(decision(&worker_with_data(true, false))));
        assert!(should_forward(decision(&worker_with_data(false, true))));
        assert!(!should_forward(decision(&worker_with_data(false, false))));
    }

    #[test]
    fn each_condition_of_the_decision_blocks_on_its_own() {
        let base = decision(&worker_with_data(true, false));
        for (name, blocked) in [
            (
                "leader",
                ForwardDecision {
                    role_standby: false,
                    ..base
                },
            ),
            (
                "deno",
                ForwardDecision {
                    engine_workerd: false,
                    ..base
                },
            ),
            (
                "no data",
                ForwardDecision {
                    keeps_data: false,
                    ..base
                },
            ),
            (
                "core",
                ForwardDecision {
                    is_core: true,
                    ..base
                },
            ),
            (
                "invoke",
                ForwardDecision {
                    is_invoke: true,
                    ..base
                },
            ),
            (
                "cron",
                ForwardDecision {
                    is_internal: true,
                    ..base
                },
            ),
            (
                "websocket",
                ForwardDecision {
                    is_websocket: true,
                    ..base
                },
            ),
            (
                "again",
                ForwardDecision {
                    already_forwarded: true,
                    ..base
                },
            ),
            (
                "no socket",
                ForwardDecision {
                    has_socket: false,
                    ..base
                },
            ),
            (
                "already by the socket",
                ForwardDecision {
                    via_socket: true,
                    ..base
                },
            ),
        ] {
            assert!(!should_forward(blocked), "{name}");
        }
        assert!(should_forward(base));
    }

    #[test]
    fn a_websocket_upgrade_is_detected() {
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        assert!(asks_for_websocket(&headers));
        headers.insert(header::UPGRADE, HeaderValue::from_static("h2c"));
        assert!(!asks_for_websocket(&headers));
    }

    #[tokio::test]
    async fn a_socket_serves_the_router_and_stop_removes_only_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let app = Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
        let socket = LeaderSocket::bind_and_serve(path.clone(), app).unwrap();
        assert_eq!(socket.path(), path);
        let mut stream = UnixStream::connect(&path).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream
            .write_all(b"GET /ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert!(String::from_utf8_lossy(&answer).contains("pong"));
        socket.stop().await.wait_until_done(None).await;
        assert!(!path.exists());
        // A regular file in the place is left alone.
        std::fs::write(&path, b"not a socket").unwrap();
        let socket = LeaderSocket::bind_and_serve(path.clone(), Router::new());
        assert!(socket.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"not a socket");
        // A link in the place is left alone too.
        let target = dir.path().join("target");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(LeaderSocket::bind_and_serve(path.clone(), Router::new()).is_none());
        assert!(path.is_symlink());
    }

    /// Connections already in the backlog are served by the drain that
    /// `stop` runs, not dropped with the listener. No accept loop runs
    /// here, so every connection waits in the backlog.
    #[tokio::test]
    async fn the_drain_serves_connections_already_in_the_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let app = Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut streams = Vec::new();
        for _ in 0..16 {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            stream
                .write_all(b"GET /ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            streams.push(stream);
        }
        let connections = Connections::default();
        accept_backlog(&listener, &app, &connections).await;
        connections.wait_until_done(None).await;
        for mut stream in streams {
            let mut answer = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer))
                .await
                .expect("the backlog was not served")
                .unwrap();
            assert!(
                String::from_utf8_lossy(&answer).contains("pong"),
                "{answer:?}"
            );
        }
    }

    /// `stop` waits for a connection already in progress inside the
    /// deadline, so a streamed answer crosses the socket whole.
    #[tokio::test]
    async fn stop_waits_for_connections_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let app = Router::new().route(
            "/slow",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                "slow"
            }),
        );
        let socket = LeaderSocket::bind_and_serve(path.clone(), app).unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = UnixStream::connect(&path).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let connections = socket.stop().await;
        // The file and the listener are gone at once; the visit goes on.
        assert!(started.elapsed() < Duration::from_millis(400));
        assert!(!path.exists());
        assert!(connections.wait_until_done(Some(deadline)).await);
        assert!(
            started.elapsed() >= Duration::from_millis(450),
            "{:?}",
            started.elapsed()
        );
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert!(String::from_utf8_lossy(&answer).contains("slow"));
    }

    #[tokio::test]
    async fn dropping_a_socket_without_stop_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let socket = LeaderSocket::bind_and_serve(path.clone(), Router::new()).unwrap();
        assert!(path.exists());
        drop(socket);
        assert!(!path.exists());
    }

    /// The client does not touch `X-Forwarded-For` and sends the peer
    /// only in the private header, replacing a forged one.
    #[tokio::test]
    async fn forwarding_keeps_x_forwarded_for_and_sends_the_peer_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = stream.read(&mut chunk).await.unwrap();
                head.extend_from_slice(&chunk[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            String::from_utf8_lossy(&head).into_owned()
        });
        let request = Request::builder()
            .method("GET")
            .uri("/w/who")
            .header("x-forwarded-for", "203.0.113.7, 10.0.0.1")
            .header(PEER_HEADER, "1.2.3.4:9")
            .body(Body::empty())
            .unwrap();
        let outcome = forward_to_leader(
            &path,
            request,
            "req-1",
            Some(SocketAddr::from(([127, 0, 0, 1], 5555))),
            1024,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(outcome, ForwardOutcome::Response(_)));
        let head = server.await.unwrap();
        assert!(
            head.to_lowercase()
                .contains("x-forwarded-for: 203.0.113.7, 10.0.0.1"),
            "{head}"
        );
        assert!(
            head.contains("x-edger-leader-peer: 127.0.0.1:5555"),
            "{head}"
        );
        assert!(!head.contains("1.2.3.4"), "{head}");
    }

    /// The socket turns the private peer header into `ConnectInfo`,
    /// removes it always, and an app's own copy of the `not run` header
    /// never survives.
    #[tokio::test]
    async fn the_socket_reads_the_peer_and_strips_a_forged_not_run_header() {
        use axum::extract::ConnectInfo;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leader.sock");
        let app = Router::new()
            .route(
                "/peer",
                axum::routing::get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                    peer.to_string()
                }),
            )
            .route(
                "/echo",
                axum::routing::get(|headers: HeaderMap| async move {
                    headers
                        .get(PEER_HEADER)
                        .map(|value| value.to_str().unwrap_or("?").to_owned())
                        .unwrap_or_else(|| "absent".to_owned())
                }),
            )
            .route(
                "/forge",
                axum::routing::get(|| async {
                    let mut response = Response::new(Body::from("ok"));
                    response.headers_mut().insert(
                        HeaderName::from_static(NOT_RUN_HEADER),
                        HeaderValue::from_static("1"),
                    );
                    response
                }),
            );
        let socket = LeaderSocket::bind_and_serve(path.clone(), app).unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let raw = |request: &'static str| {
            let path = path.clone();
            async move {
                let mut stream = UnixStream::connect(&path).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut answer = Vec::new();
                stream.read_to_end(&mut answer).await.unwrap();
                String::from_utf8_lossy(&answer).into_owned()
            }
        };
        let peer_answer = raw(
            "GET /peer HTTP/1.1\r\nHost: x\r\nx-edger-leader-peer: 203.0.113.9:4242\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(peer_answer.contains("203.0.113.9:4242"), "{peer_answer}");
        let echo_answer = raw(
            "GET /echo HTTP/1.1\r\nHost: x\r\nx-edger-leader-peer: 203.0.113.9:4242\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(echo_answer.contains("absent"), "{echo_answer}");
        let forged = raw("GET /forge HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
        assert!(
            !forged.to_lowercase().contains("x-edger-leader-not-run"),
            "{forged}"
        );
        socket.stop().await.wait_until_done(None).await;
    }

    #[tokio::test]
    async fn forwarding_to_a_dead_socket_is_no_leader() {
        let dir = tempfile::tempdir().unwrap();
        let request = Request::builder()
            .method("GET")
            .uri("/w/lines")
            .body(Body::empty())
            .unwrap();
        let outcome = forward_to_leader(
            &dir.path().join("leader.sock"),
            request,
            "req-1",
            None,
            1024,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(outcome, ForwardOutcome::NoLeader(_)));
    }
}
