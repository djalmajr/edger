//! EDG-96: `logPath: redacted` keeps the request path out of the dispatch
//! telemetry (events API and log), through the real pipeline.
//!
//! Every test installs its own subscriber: `tracing` caches the interest of
//! a callsite process-wide, and a test without one could disable the
//! callsites another test is capturing.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::sse_broker::{SseBroker, SseLimits};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ControlAuth, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::Value;
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

const ROOT_KEY: &str = "test-root";
const TOKEN: &str = "s3gr3d0-visitante";
/// `TOKEN` with its first letter and its hyphen percent-encoded.
const ENCODED_TOKEN: &str = "%733gr3d0%2Dvisitante";
/// Present in both spellings of the token.
const TOKEN_CORE: &str = "3gr3d0";

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The `edger.dispatch` line of one request.
    fn dispatch_line(&self, request_id: &str) -> String {
        self.line(request_id, "edger.dispatch:")
    }

    /// The exported operational event line of one request.
    fn event_line(&self, request_id: &str) -> String {
        self.line(request_id, "edger_orchestrator::operational_event:")
    }

    fn line(&self, request_id: &str, target: &str) -> String {
        let text = self.text();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains(target) && line.contains(request_id))
            .collect();
        assert_eq!(lines.len(), 1, "{target} lines of {request_id}:\n{text}");
        lines[0].to_string()
    }
}

impl Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for CapturedLogs {
    type Writer = CapturedLogs;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// The guest: `x-status` chooses the answer, `x-fail` makes the isolate
/// fail, and an SSE subscription is authorized on every answer.
struct ScriptIsolate;

#[async_trait]
impl Isolate for ScriptIsolate {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let header = |name: &str| {
            req.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        if header("x-fail").is_some() {
            return Err(IsolationError::new("SCRIPTED", "scripted isolate failure"));
        }
        Ok(SerializedResponse {
            status: header("x-status").map_or(200, |value| value.parse().unwrap()),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("x-edger-sse-subscribe".into(), "room.1".into()),
            ],
            // The guest always gets the real path.
            body: Some(Bytes::from(req.uri)),
        })
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no static worker in this test")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no wasm worker in this test")
    }

    async fn notify_idle(&mut self) -> Result<(), IsolationError> {
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), IsolationError> {
        Ok(())
    }
}

struct ScriptFactory;

impl IsolateFactory for ScriptFactory {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(ScriptIsolate)
    }
}

struct Env {
    app: axum::Router,
    logs: CapturedLogs,
    server: ServerState,
    _root: tempfile::TempDir,
    _subscriber: tracing::subscriber::DefaultGuard,
}

struct Reply {
    status: StatusCode,
    content_type: String,
    body: String,
}

/// Workers on disk, each `(name, version, extra manifest lines)`.
fn start(workers: &[(&str, &str, &str)]) -> Env {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .with_writer(logs.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);

    let root = tempfile::tempdir().unwrap();
    for (name, version, extra) in workers {
        let dir = root.path().join(format!("{name}-{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.yaml"),
            format!(
                "name: {name}\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("index.ts"),
            "export default () => new Response();\n",
        )
        .unwrap();
    }

    let server = ServerState::new_unready();
    server.set_sse_broker(SseBroker::new(SseLimits {
        max_connections: 8,
        max_connections_per_app: 8,
        heartbeat: Duration::from_secs(3600),
    }));
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(ScriptFactory));
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server: server.clone(),
        pool,
        index: load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap(),
        auth: ControlAuth::with_static_key(ROOT_KEY),
    });
    Env {
        app,
        logs,
        server,
        _root: root,
        _subscriber: guard,
    }
}

impl Env {
    async fn send(&self, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
        let mut request = Request::builder().uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let response = self.send(uri, headers).await;
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .map_or("", |value| value.to_str().unwrap())
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        Reply {
            status,
            content_type,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    /// The only `dispatch` event of one request, plus the raw API answer.
    async fn event(&self, request_id: &str) -> (Value, String) {
        let reply = self
            .get(
                &format!("/api/admin/observability/events?requestId={request_id}"),
                &[("authorization", &format!("Bearer {ROOT_KEY}"))],
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let page: Value = serde_json::from_str(&reply.body).unwrap();
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "{}", reply.body);
        assert_eq!(events[0]["kind"], "dispatch");
        (events[0].clone(), reply.body)
    }
}

fn assert_no_token(text: &str) {
    for needle in [TOKEN, ENCODED_TOKEN, TOKEN_CORE] {
        assert!(!text.contains(needle), "{needle} leaked:\n{text}");
    }
}

#[tokio::test]
async fn redacted_success_event_keeps_everything_but_the_path() {
    let env = start(&[("alpha", "1.0.0", "logPath: redacted\n")]);
    let uri = format!("/alpha/convite/{TOKEN}?k={TOKEN}");
    let reply = env.get(&uri, &[("x-request-id", "req-ok")]).await;
    assert_eq!(reply.status, StatusCode::OK);
    // The guest is not affected.
    assert_eq!(reply.body, format!("/convite/{TOKEN}?k={TOKEN}"));

    let (event, raw) = env.event("req-ok").await;
    assert_eq!(event["path"], "[redacted]");
    assert_no_token(&raw);
    assert_eq!(event["method"], "GET");
    assert_eq!(event["status"], 200);
    assert_eq!(event["level"], "info");
    assert_eq!(event["outcome"], "ok");
    assert_eq!(event["contentType"], "application/json");
    assert_eq!(event["worker"], "alpha");
    assert_eq!(event["version"], "1.0.0");
    assert!(event["durationMs"].is_u64());
}

#[tokio::test]
async fn redacted_5xx_event_keeps_everything_but_the_path() {
    let env = start(&[("alpha", "1.0.0", "logPath: redacted\n")]);
    let uri = format!("/alpha/convite/{TOKEN}");
    let reply = env
        .get(&uri, &[("x-request-id", "req-5xx"), ("x-status", "503")])
        .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);

    let (event, raw) = env.event("req-5xx").await;
    assert_eq!(event["path"], "[redacted]");
    assert_no_token(&raw);
    assert_eq!(event["method"], "GET");
    assert_eq!(event["status"], 503);
    assert_eq!(event["level"], "error");
    assert_eq!(event["outcome"], "http_5xx");
    assert_eq!(event["contentType"], "application/json");
}

#[tokio::test]
async fn redacted_isolate_error_event_keeps_code_and_message() {
    let env = start(&[("alpha", "1.0.0", "logPath: redacted\n")]);
    let uri = format!("/alpha/convite/{TOKEN}");
    let reply = env
        .get(&uri, &[("x-request-id", "req-err"), ("x-fail", "1")])
        .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);

    let (event, raw) = env.event("req-err").await;
    assert_eq!(event["path"], "[redacted]");
    assert_no_token(&raw);
    assert_eq!(event["method"], "GET");
    assert_eq!(event["status"], 500);
    assert_eq!(event["level"], "error");
    assert_eq!(event["outcome"], "WORKER_ERROR");
    assert_eq!(event["code"], "WORKER_ERROR");
    let message = event["message"].as_str().unwrap();
    assert!(message.contains("scripted isolate failure"), "{message}");
}

#[tokio::test]
async fn redacted_log_lines_of_every_outcome_hide_the_path() {
    let env = start(&[("alpha", "1.0.0", "logPath: redacted\n")]);
    let uri = format!("/alpha/convite/{TOKEN}?k={TOKEN}");
    env.get(&uri, &[("x-request-id", "log-ok")]).await;
    env.get(&uri, &[("x-request-id", "log-5xx"), ("x-status", "503")])
        .await;
    env.get(&uri, &[("x-request-id", "log-err"), ("x-fail", "1")])
        .await;

    for (request_id, status, outcome) in [
        ("log-ok", "status=200", "outcome=\"ok\""),
        ("log-5xx", "status=503", "outcome=\"ok\""),
        ("log-err", "status=500", "outcome=\"WORKER_ERROR\""),
    ] {
        let line = env.logs.dispatch_line(request_id);
        assert!(line.contains(" path=\"[redacted]\""), "{line}");
        assert!(line.contains("method=\"GET\""), "{line}");
        assert!(line.contains(status), "{line}");
        assert!(line.contains(outcome), "{line}");
        let line = env.logs.event_line(request_id);
        assert!(line.contains("http_path=\"[redacted]\""), "{line}");
    }
    let error = env.logs.event_line("log-err");
    assert!(error.contains("ERROR"), "{error}");
    assert!(error.contains("scripted isolate failure"), "{error}");
    assert_no_token(&env.logs.text());
}

#[tokio::test]
async fn without_the_field_and_with_full_the_path_is_recorded_without_the_query() {
    let env = start(&[
        ("absent", "1.0.0", ""),
        ("explicit", "1.0.0", "logPath: full\n"),
    ]);
    for worker in ["absent", "explicit"] {
        for (case, extra) in [
            ("ok", ("x-status", "200")),
            ("5xx", ("x-status", "503")),
            ("err", ("x-fail", "1")),
        ] {
            let request_id = format!("{worker}-{case}");
            env.get(
                &format!("/{worker}/itens/{TOKEN}?k=da-query"),
                &[("x-request-id", request_id.as_str()), extra],
            )
            .await;
            let path = format!("/itens/{TOKEN}");
            let (event, _) = env.event(&request_id).await;
            assert_eq!(event["path"], path, "{request_id}");
            let line = env.logs.dispatch_line(&request_id);
            assert!(line.contains(&format!(" path=\"{path}\"")), "{line}");
            let line = env.logs.event_line(&request_id);
            assert!(line.contains(&format!("http_path=\"{path}\"")), "{line}");
        }
    }
    assert!(!env.logs.text().contains("da-query"));
}

#[tokio::test]
async fn every_path_shape_becomes_the_same_marker() {
    let env = start(&[("alpha", "1.0.0", "logPath: redacted\n")]);
    let shapes = [
        "/alpha".to_string(),
        "/alpha/".to_string(),
        format!("/alpha?k={TOKEN}"),
        format!("/alpha/?k={TOKEN}"),
        format!("/alpha/{TOKEN}"),
        format!("/alpha/{TOKEN}/meio/fim"),
        format!("/alpha/inicio/{TOKEN}/fim"),
        format!("/alpha/{ENCODED_TOKEN}"),
        format!("/alpha/inicio/{ENCODED_TOKEN}?k={ENCODED_TOKEN}"),
        format!("/alpha//{TOKEN}//"),
        format!("/alpha/a%2F{TOKEN}%3Fx"),
        format!("/alpha@1.0.0/{TOKEN}"),
    ];
    for (index, uri) in shapes.iter().enumerate() {
        let request_id = format!("shape-{index:02}");
        let reply = env.get(uri, &[("x-request-id", &request_id)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
        let (event, raw) = env.event(&request_id).await;
        assert_eq!(event["path"], "[redacted]", "{uri}");
        assert_no_token(&raw);
    }
    assert_no_token(&env.logs.text());
}

#[tokio::test]
async fn the_mode_comes_from_the_version_that_served_the_request() {
    let env = start(&[
        ("up", "1.0.0", ""),
        ("up", "2.0.0", "logPath: redacted\n"),
        ("down", "1.0.0", "logPath: redacted\n"),
        ("down", "2.0.0", ""),
    ]);
    for (index, (route, version, expected)) in [
        ("up", "2.0.0", "[redacted]"),
        ("up@1.0.0", "1.0.0", "/item"),
        ("down", "2.0.0", "/item"),
        ("down@1.0.0", "1.0.0", "[redacted]"),
    ]
    .into_iter()
    .enumerate()
    {
        let request_id = format!("version-{index}");
        env.get(&format!("/{route}/item"), &[("x-request-id", &request_id)])
            .await;
        let (event, _) = env.event(&request_id).await;
        assert_eq!(event["version"], version, "{route}");
        assert_eq!(event["path"], expected, "{route}");
    }
}

#[tokio::test]
async fn a_redacted_app_still_subscribes_on_its_real_sse_route() {
    let env = start(&[(
        "live",
        "1.0.0",
        "logPath: redacted\nsse:\n  subscribe: [\"/sala/*\"]\n",
    )]);
    let response = env
        .send(
            &format!("/live/sala/{TOKEN}"),
            &[("x-request-id", "req-sse")],
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let broker = env.server.sse_broker().unwrap();
    assert_eq!(broker.snapshot().workers["live"].connections, 1);

    let (event, raw) = env.event("req-sse").await;
    assert_eq!(event["path"], "[redacted]");
    assert_eq!(event["contentType"], "text/event-stream");
    assert_no_token(&raw);
    assert_no_token(&env.logs.text());

    // Control: a route the app did not declare is an ordinary answer.
    let other = env.get("/live/outra", &[]).await;
    assert_eq!(other.content_type, "application/json");
    drop(response);
    broker.shutdown();
}
