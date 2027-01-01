//! One request to a workerd process, on a connection of its own.
//!
//! The body goes through the same queue as the one of a Deno process: the slot
//! is free when the app produced the whole response, even if the client still
//! downloads it. What ends a request early (the client left, `streamTimeout`,
//! or a body that stopped for longer than `timeout`) closes the connection, so
//! nothing has to be drained and the slot is always reusable.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use edger_core::wire::StreamProductionState;
use edger_core::{
    asks_for_websocket, AbandonedStream, IsolationError, SerializedRequest, StreamCompletion,
    StreamedResponse, UpgradedResponse, WorkerConfig, WorkerResponse,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, HOST, UPGRADE};
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::time::Instant;

use super::process::{Visit, WorkerdProcess};
use super::scheme::SCHEME_HEADER;
use super::socket::Socket;
use super::{Seat, WorkerdStreams, TIMEOUT_CODE, WORKERD_IO};
use crate::multiproc::{
    reserve_chunk, AbandonDrain, DenoWorkerProcess, DetachPipeline, DrainOrigin, QueueItem,
    ReceiverBody,
};

/// The host an app sees when it is not on a host of its own, as in Deno.
const PLACEHOLDER_HOST: &str = "edger.local";
/// The cap of one response body, as in the harness of the Deno process, where
/// the `env` of the manifest can change it too.
const MAX_BODY_ENV: &str = "EDGER_STREAM_MAX_BYTES";
const DEFAULT_MAX_BODY_BYTES: u64 = 256 * 1024 * 1024;
/// hyper accepts 100 unless told otherwise; EdgeR checks the size later.
const MAX_RESPONSE_HEADERS: usize = 1024;

/// About the connection, not about the message; or set again here.
const CONNECTION_HEADERS: [&str; 11] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "host",
    "content-length",
    SCHEME_HEADER,
];

/// The connection of one request. Dropped before the end of the response, it
/// closes and the process is asked whether it still answers.
struct Connection {
    process: Arc<WorkerdProcess>,
    task: tokio::task::JoinHandle<()>,
    finished: bool,
    _visit: Visit,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
        if !self.finished {
            self.process.suspect();
        }
    }
}

/// A request that has its connection, and of which nothing was sent yet.
pub(super) struct Begun {
    pub(super) process: Arc<WorkerdProcess>,
    pub(super) visit: Visit,
    pub(super) stream: UnixStream,
}

pub(super) async fn run(
    Begun {
        process,
        visit,
        stream,
    }: Begun,
    req: SerializedRequest,
    config: &WorkerConfig,
    streams: &WorkerdStreams,
    seat: Option<Seat>,
) -> Result<WorkerResponse, IsolationError> {
    let timeout = Duration::from_millis(config.timeout_ms.max(1));
    let seat = seat.filter(|_| asks_for_websocket(&req));
    let request = build_request(req, seat.is_some(), process.says_scheme())?;
    let exchange = exchange(&process, visit, stream, request);
    let (connection, response) = match tokio::time::timeout(timeout, exchange).await {
        Ok(result) => result?,
        // The connection is already closed: it was inside `exchange`.
        Err(_) => {
            return Err(process
                .memory_error()
                .unwrap_or_else(|| IsolationError::new(TIMEOUT_CODE, "response read timed out")))
        }
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return upgrade(&process, connection, response, seat, timeout).await;
    }
    let started = Instant::now();
    let max_bytes = config
        .env
        .get(MAX_BODY_ENV)
        .and_then(|value| value.trim().parse().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_MAX_BODY_BYTES);
    let (parts, body) = response.into_parts();
    let headers = response_headers(&parts.headers, max_bytes);

    let max_duration = Some(
        config
            .stream_max_duration_ms
            .unwrap_or(streams.max_duration_default_ms),
    )
    .filter(|limit| *limit > 0)
    .map(Duration::from_millis);
    let max_duration_elapsed_ms = max_duration.map(|_| Arc::new(AtomicU64::new(0)));
    let frame_timeout_elapsed_ms = Arc::new(AtomicU64::new(0));
    let production = Arc::new(StreamProductionState::default());

    // One byte at least: with `0` (no buffer) one chunk waits at a time.
    let per_response_cap = usize::try_from(streams.detach_max_bytes)
        .unwrap_or(usize::MAX)
        .clamp(1, Semaphore::MAX_PERMITS);
    let (cancel_tx, cancel) = watch::channel(false);
    let (queue, queued) = mpsc::unbounded_channel();
    let (body_tx, body_rx) = mpsc::channel(16);
    let (done_tx, done_rx) = oneshot::channel();
    let pump = Pump {
        connection,
        body,
        queue,
        pipeline: DetachPipeline {
            per_response: Arc::new(Semaphore::new(per_response_cap)),
            per_response_cap,
            budget: Arc::clone(&streams.budget),
            cancel,
            // For a socket that is reused: this one is closed.
            abandon_drain: AbandonDrain::default(),
            max_duration: None,
            stream_started: started,
            frame_timeout_elapsed_ms: Arc::clone(&frame_timeout_elapsed_ms),
        },
        production: Arc::clone(&production),
        done: done_tx,
        frame_timeout: timeout,
        max_duration: max_duration.zip(max_duration_elapsed_ms.clone()),
        max_bytes,
    };
    tokio::spawn(pump.run());
    tokio::spawn(forward(queued, body_tx, cancel_tx));

    Ok(WorkerResponse::Streamed(StreamedResponse {
        status: parts.status.as_u16(),
        headers,
        body: Box::pin(ReceiverBody(body_rx)),
        completed: Some(Box::pin(async move {
            done_rx.await.unwrap_or(StreamCompletion::Incomplete)
        })),
        production_complete: Some(production),
        max_duration_elapsed_ms,
        frame_timeout_elapsed_ms: Some(frame_timeout_elapsed_ms),
    }))
}

/// (EDG-216) The app accepted the WebSocket. From here on the connection is of
/// the client and not of a request: neither the slot nor the process wait for it.
async fn upgrade(
    process: &Arc<WorkerdProcess>,
    mut connection: Connection,
    response: Response<Incoming>,
    seat: Option<Seat>,
    timeout: Duration,
) -> Result<WorkerResponse, IsolationError> {
    let failed = |reason: &str| process.failure(&format!("WebSocket failed: {reason}"));
    let Some(seat) = seat else {
        return Err(failed("the request did not ask for it"));
    };
    let status = response.status().as_u16();
    let headers = response_headers(response.headers(), u64::MAX);
    let upgraded = tokio::time::timeout(timeout, hyper::upgrade::on(response))
        .await
        .map_err(|_| failed("the connection was not given over"))?
        .map_err(|err| failed(&err.to_string()))?;
    connection.finished = true;
    let socket = Socket {
        connection: upgraded,
        seat,
    };
    Ok(WorkerResponse::Upgraded(UpgradedResponse {
        status,
        headers,
        join: Box::new(|client| socket.join(client)),
    }))
}

fn build_request(
    req: SerializedRequest,
    websocket: bool,
    says_scheme: bool,
) -> Result<Request<Full<Bytes>>, IsolationError> {
    let refused = |what: &str| IsolationError::new(WORKERD_IO, format!("{what} cannot be sent"));
    let uri: Uri = req.uri.parse().map_err(|_| refused("the address"))?;
    // workerd builds `request.url` from these two.
    let scheme = match uri.scheme_str() {
        Some("https") => "https",
        _ => "http",
    };
    let host = uri
        .authority()
        .map_or(PLACEHOLDER_HOST, |host| host.as_str());
    let host = HeaderValue::from_str(host).map_err(|_| refused("the host"))?;
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let mut request = Request::new(Full::new(req.body.unwrap_or_default()));
    *request.method_mut() =
        Method::from_bytes(req.method.as_bytes()).map_err(|_| refused("the method"))?;
    *request.uri_mut() = path.parse().map_err(|_| refused("the address"))?;
    let headers = request.headers_mut();
    headers.insert(HOST, host);
    if says_scheme {
        headers.insert(SCHEME_HEADER, HeaderValue::from_static(scheme));
    }
    if websocket {
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    }
    for (name, value) in &req.headers {
        if is_about_the_connection(name) {
            continue;
        }
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| refused("a header"))?;
        let value = HeaderValue::from_str(value).map_err(|_| refused("a header"))?;
        headers.append(name, value);
    }
    Ok(request)
}

fn is_about_the_connection(name: &str) -> bool {
    CONNECTION_HEADERS
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

fn response_headers(headers: &HeaderMap, max_bytes: u64) -> Vec<(String, String)> {
    let kept = |name: &HeaderName, value: &HeaderValue| {
        if name == CONTENT_LENGTH {
            // A body that will be cut must not promise its whole length.
            return value
                .to_str()
                .ok()
                .and_then(|length| length.parse::<u64>().ok())
                .is_some_and(|length| length <= max_bytes);
        }
        !is_about_the_connection(name.as_str())
    };
    headers
        .iter()
        .filter(|(name, value)| kept(name, value))
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
            (name.as_str().to_owned(), value)
        })
        .collect()
}

async fn exchange(
    process: &Arc<WorkerdProcess>,
    visit: Visit,
    stream: UnixStream,
    request: Request<Full<Bytes>>,
) -> Result<(Connection, Response<Incoming>), IsolationError> {
    let failed = |err: hyper::Error| process.failure(&format!("request failed: {err}"));
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_headers(MAX_RESPONSE_HEADERS)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(failed)?;
    let connection = Connection {
        process: Arc::clone(process),
        // Its error also comes out of the request or of the body.
        task: tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        }),
        finished: false,
        _visit: visit,
    };
    let response = sender.send_request(request).await.map_err(failed)?;
    process.heard();
    Ok((connection, response))
}

/// Reads the body of the app into the queue of the response.
struct Pump {
    connection: Connection,
    body: Incoming,
    queue: mpsc::UnboundedSender<QueueItem>,
    pipeline: DetachPipeline,
    production: Arc<StreamProductionState>,
    done: oneshot::Sender<StreamCompletion>,
    frame_timeout: Duration,
    /// The limit, and where to write how long the response took.
    max_duration: Option<(Duration, Arc<AtomicU64>)>,
    max_bytes: u64,
}

enum Next {
    Chunk(Bytes),
    End,
    Failed(hyper::Error),
    Cut(DrainOrigin),
}

impl Pump {
    async fn run(mut self) {
        let mut sent = 0u64;
        loop {
            let mut chunk = match self.next().await {
                Next::Chunk(chunk) => {
                    self.connection.process.heard();
                    chunk
                }
                Next::End => return self.complete(),
                Next::Cut(origin) => return self.cut(origin),
                Next::Failed(err) => {
                    let err = self
                        .connection
                        .process
                        .failure(&format!("stream read failed: {err}"));
                    let _ = self.queue.send(QueueItem::End(Err(err)));
                    return;
                }
            };
            let room = self.max_bytes - sent;
            let truncated = chunk.len() as u64 > room;
            if truncated {
                chunk.truncate(room as usize);
            }
            sent += chunk.len() as u64;
            let Some(reservations) = reserve_chunk(&self.pipeline, chunk.len()).await else {
                return self.cut(DrainOrigin::ClientGone);
            };
            let item = QueueItem::Chunk {
                chunk,
                reservations,
            };
            if self.queue.send(item).is_err() {
                return self.cut(DrainOrigin::ClientGone);
            }
            if truncated {
                // Before the marks of the end, as in the Deno process.
                self.production.mark_truncated();
                return self.complete();
            }
        }
    }

    async fn next(&mut self) -> Next {
        let started = self.pipeline.stream_started;
        let limit = self.max_duration.as_ref().map(|(limit, _)| *limit);
        let out_of_time = async {
            match limit.and_then(|limit| started.checked_add(limit)) {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let mut cancel = self.pipeline.cancel.clone();
        let body = &mut self.body;
        let chunk = async {
            loop {
                match body.frame().await {
                    None => return Next::End,
                    Some(Err(err)) => return Next::Failed(err),
                    Some(Ok(frame)) => {
                        // Trailers are not passed on.
                        if let Ok(chunk) = frame.into_data() {
                            return Next::Chunk(chunk);
                        }
                    }
                }
            }
        };
        tokio::select! {
            biased;
            Ok(_) = cancel.wait_for(|gone| *gone) => Next::Cut(DrainOrigin::ClientGone),
            () = out_of_time => Next::Cut(DrainOrigin::MaxDuration),
            next = tokio::time::timeout(self.frame_timeout, chunk) => {
                next.unwrap_or(Next::Cut(DrainOrigin::FrameTimeout))
            }
        }
    }

    /// The whole response is in the queue: the slot is free.
    fn complete(mut self) {
        self.connection.finished = true;
        self.connection.process.heard();
        self.production.mark_complete();
        self.pipeline.budget.record_detached();
        let _ = self.queue.send(QueueItem::End(Ok(())));
        let _ = self.done.send(StreamCompletion::Completed);
    }

    /// End the response early. The client keeps what is already queued, and the
    /// drop of the connection tells the app.
    fn cut(self, origin: DrainOrigin) {
        const OUTCOME: AbandonedStream = AbandonedStream::Cancelled;
        let elapsed = self.pipeline.stream_started.elapsed().as_millis() as u64;
        match origin {
            DrainOrigin::ClientGone => self.production.mark_complete(),
            DrainOrigin::MaxDuration => {
                if let Some((_, recorder)) = &self.max_duration {
                    recorder.store(elapsed, Ordering::Release);
                }
                self.production.mark_max_duration_complete(OUTCOME);
            }
            DrainOrigin::FrameTimeout => {
                self.pipeline
                    .frame_timeout_elapsed_ms
                    .store(elapsed, Ordering::Release);
                self.production.mark_frame_timeout_complete(OUTCOME);
            }
        }
        // Before the report, which frees the slot: the next request of this
        // slot then waits for the answer of the process.
        drop(self.connection);
        DenoWorkerProcess::report_drain_outcome(&self.pipeline.budget, origin, OUTCOME, self.done);
    }
}

/// Delivers the queue to the client, in order. It notices that the client left
/// even while the app sends nothing, so that the app learns it at once.
async fn forward(
    mut queue: mpsc::UnboundedReceiver<QueueItem>,
    client: mpsc::Sender<Result<Bytes, IsolationError>>,
    gone: watch::Sender<bool>,
) {
    loop {
        let item = tokio::select! {
            biased;
            () = client.closed() => break,
            item = queue.recv() => item,
        };
        match item {
            Some(QueueItem::Chunk {
                chunk,
                reservations,
            }) => {
                if client.send(Ok(chunk)).await.is_err() {
                    break;
                }
                drop(reservations);
            }
            Some(QueueItem::End(Err(err))) => {
                let _ = client.send(Err(err)).await;
                return;
            }
            Some(QueueItem::End(Ok(()))) | None => return,
        }
    }
    // The rest of the queue is dropped with it, and gives its bytes back.
    gone.send_replace(true);
}
