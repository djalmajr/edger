//! EDG-135: away from its own host, an app registers a service worker only for
//! its own path.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, StreamedResponse, WorkerConfig,
    WorkerResponse,
};
use edger_orchestrator::sse_broker::{SseBroker, SseLimits};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

/// The code of an app: every answer asks for the widest scope, twice and in
/// two cases. `/stream` streams and `/events` opens an SSE subscription.
struct Guest;

fn answer(req: &SerializedRequest) -> SerializedResponse {
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "text/javascript".into()),
        ("etag".into(), "W/\"guest\"".into()),
        ("Service-Worker-Allowed".into(), "/".into()),
        ("x-guest".into(), "kept".into()),
        ("SERVICE-WORKER-ALLOWED".into(), "/".into()),
    ];
    if req.uri.ends_with("/events") {
        headers.push(("x-edger-sse-subscribe".into(), "room".into()));
    }
    SerializedResponse {
        status: match req.uri.rsplit('/').next() {
            Some("missing") => 404,
            Some("unchanged") => 304,
            _ => 200,
        },
        headers,
        body: Some("guest".into()),
    }
}

fn stream(req: &SerializedRequest) -> WorkerResponse {
    let head = answer(req);
    if !req.uri.ends_with("/stream") {
        return WorkerResponse::Buffered(head);
    }
    WorkerResponse::Streamed(StreamedResponse {
        status: head.status,
        headers: head.headers,
        body: Box::pin(futures_util::stream::iter([Ok("streamed".into())])),
        completed: None,
        production_complete: None,
        max_duration_elapsed_ms: None,
        frame_timeout_elapsed_ms: None,
    })
}

#[async_trait]
impl Isolate for Guest {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(answer(&req))
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(answer(&req))
    }

    async fn execute_fetch_stream(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        Ok(stream(&req))
    }

    async fn execute_routes_stream(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        Ok(stream(&req))
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Err(IsolationError::new("UNEXPECTED_SPA", "served by the host"))
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(answer(&req))
    }
}

struct Factory;

impl IsolateFactory for Factory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        Box::new(Guest)
    }
}

const CODE: &str = "entrypoint: server.ts\nkind: fetch\n";
const SPA: &str = "entrypoint: index.html\nkind: spa\n";

fn write_app(root: &Path, name: &str, extra: &str) {
    // The scan does not go into a scope directory.
    let dir = root.join(name.replace('/', "-"));
    fs::create_dir_all(dir.join("client/assets")).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!("name: \"{name}\"\nversion: \"1.0.0\"\n{extra}"),
    )
    .unwrap();
    for file in [
        "server.ts",
        "module.wasm",
        "sw.js",
        "client/sw.js",
        "client/assets/sw.js",
    ] {
        fs::write(dir.join(file), "export {};").unwrap();
    }
    for page in ["index.html", "client/index.html"] {
        fs::write(dir.join(page), "<!doctype html><p>page</p>").unwrap();
    }
}

struct Fixture {
    app: Router,
    _root: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let (apps, core) = (root.path().join("apps"), root.path().join("core"));
    let hosted = "hosts: [\"app.example\"]\nnameRoute: true\n";
    let fullstack = "entrypoint: server.ts\nkind: fullstack\nclientDir: client\n";
    for (name, extra) in [
        ("code", CODE.to_string()),
        ("codes", CODE.to_string()),
        ("@acme/code", CODE.to_string()),
        ("@acme/cpanel", CODE.to_string()),
        ("routes", "entrypoint: server.ts\nkind: routes\n".into()),
        ("wasm", "entrypoint: module.wasm\nkind: wasm\n".into()),
        ("hono", format!("{fullstack}adapter: hono\n")),
        ("tanstack", format!("{fullstack}adapter: tanstack\n")),
        (
            "wasm-full",
            "kind: fullstack\nadapter: wasm\nclientDir: client\nwasmBackend:\n  entrypoint: module.wasm\n  apiPrefix: /api\n".into(),
        ),
        ("site", SPA.into()),
        ("events", format!("{CODE}sse:\n  subscribe: [\"/events\"]\n")),
        ("based", format!("{CODE}base: /a\n")),
        ("slashed", format!("{CODE}base: /shop/\n")),
        ("root", format!("{CODE}base: /\n")),
        ("hosted", format!("{CODE}{hosted}")),
        ("hidden", format!("{CODE}hosts: [\"hidden.example\"]\n")),
        // Declares the reserved host, and so does not get it.
        ("claims", format!("{CODE}hosts: [\"console.example\"]\nnameRoute: true\n")),
        ("hosted-site", format!("{SPA}hosts: [\"site.example\"]\n")),
    ] {
        write_app(&apps, name, &extra);
    }
    write_app(&core, "cpanel", CODE);
    write_app(&core, "webide", SPA);

    let server = ServerState::new_unready();
    server.set_sse_broker(SseBroker::new(SseLimits {
        max_connections: 8,
        max_connections_per_app: 8,
        heartbeat: std::time::Duration::from_secs(60),
    }));
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory));
    server.mark_ready(pool.clone());
    let reserved = ReservedHosts::parse("console.example").unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: load_manifests_at_boot(&[core], None, &[apps], reserved).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    });
    Fixture { app, _root: root }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    /// Empty for a stream that does not end.
    body: String,
}

impl Fixture {
    async fn send(&self, method: Method, uri: &str, headers: &[(&str, &[u8])]) -> Answer {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, HeaderValue::from_bytes(value).unwrap());
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (head, body) = response.into_parts();
        let endless = head
            .headers
            .get("content-type")
            .is_some_and(|value| value == "text/event-stream");
        let body = if endless {
            String::new()
        } else {
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        Answer {
            status: head.status,
            headers: head.headers,
            body,
        }
    }

    async fn get(&self, uri: &str, headers: &[(&str, &[u8])]) -> Answer {
        self.send(Method::GET, uri, headers).await
    }
}

const SCRIPT: (&str, &[u8]) = ("service-worker", b"script");
const INVOKE_KEY: (&str, &[u8]) = ("x-edger-control-authorization", b"Bearer test-root");

fn allowed(answer: &Answer) -> usize {
    answer
        .headers
        .get_all("service-worker-allowed")
        .iter()
        .count()
}

#[track_caller]
fn assert_refused(answer: &Answer, case: &str) {
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{case}");
    let body: serde_json::Value = serde_json::from_str(&answer.body).expect(case);
    let error = body.get("error").unwrap_or(&body);
    assert_eq!(error["code"], "SERVICE_WORKER_SCOPE", "{case}: {body}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("its own host"), "{case}: {message}");
    assert_eq!(allowed(answer), 0, "{case}");
}

/// The answer of the code of the app, without the header.
#[track_caller]
fn assert_guest_without_scope(answer: &Answer, case: &str) {
    assert_eq!(answer.headers["x-guest"], "kept", "{case}: not the guest");
    assert_eq!(allowed(answer), 0, "{case}: {:?}", answer.headers);
}

#[tokio::test]
async fn the_code_of_an_app_never_widens_the_scope() {
    let edger = fixture();
    for uri in [
        "/code/sw.js",
        "/code",
        "/code@1.0.0/sw.js",
        "/code@latest/sw.js",
        "/@acme/code/sw.js",
        "/routes/sw.js",
        "/wasm/sw.js",
        "/hono/data",
        "/tanstack/data",
        "/wasm-full/api/sw.js",
        "/a/sw.js",
        // A base written with a final slash.
        "/shop//sw.js",
        "//",
        "/hosted/sw.js",
    ] {
        for method in [Method::GET, Method::HEAD, Method::POST] {
            let case = format!("{method} {uri}");
            let answer = edger.send(method, uri, &[]).await;
            assert_eq!(answer.status, StatusCode::OK, "{case}");
            assert_guest_without_scope(&answer, &case);
        }
    }
    let missing = edger.get("/code/missing", &[]).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_guest_without_scope(&missing, "an error of the app");
}

#[tokio::test]
async fn a_stream_never_widens_the_scope() {
    let edger = fixture();
    for uri in ["/code/stream", "/routes/stream", "/a/stream"] {
        let answer = edger.get(uri, &[]).await;
        assert_eq!(answer.body, "streamed", "{uri}");
        assert_guest_without_scope(&answer, uri);
    }
}

#[tokio::test]
async fn an_sse_subscription_never_widens_the_scope() {
    let edger = fixture();
    let answer = edger.get("/events/events", &[]).await;
    assert_eq!(answer.headers["content-type"], "text/event-stream");
    assert_guest_without_scope(&answer, "subscription");
}

#[tokio::test]
async fn a_304_never_widens_the_scope() {
    let edger = fixture();
    let known: (&str, &[u8]) = ("if-none-match", b"W/\"guest\"");
    for uri in ["/code/sw.js", "/wasm/sw.js", "/hono/data"] {
        let answer = edger.get(uri, &[known, SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::NOT_MODIFIED, "{uri}");
        assert_eq!(allowed(&answer), 0, "{uri}");
    }
    // The 304 of the app itself.
    let answer = edger.get("/code/unchanged", &[SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
    assert_guest_without_scope(&answer, "/code/unchanged");
}

#[tokio::test]
async fn invoke_never_widens_the_scope() {
    let edger = fixture();
    let uri = "/api/admin/workers/code/invoke/sw.js";
    let answer = edger.get(uri, &[INVOKE_KEY]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_guest_without_scope(&answer, uri);
    // The browser sees the path of the Admin API, which is not of the app.
    assert_refused(&edger.get(uri, &[INVOKE_KEY, SCRIPT]).await, uri);
}

#[tokio::test]
async fn a_script_outside_the_path_of_the_app_is_refused() {
    let edger = fixture();
    for uri in [
        "/code",
        "/code?x=/code/",
        "/code@1.0.0",
        "/code@latest",
        "/@acme/code",
        "/@acme/code@1.0.0",
        "/routes",
        "/wasm",
        "/hono",
        "/tanstack",
        "/wasm-full",
        "/site",
        "/events",
        "/a",
        "/hosted",
        // The base `/`, with nothing before the script.
        "//",
        "///",
    ] {
        for method in [Method::GET, Method::HEAD] {
            let answer = edger.send(method.clone(), uri, &[SCRIPT]).await;
            if method == Method::HEAD {
                assert_eq!(answer.status, StatusCode::FORBIDDEN, "HEAD {uri}");
            } else {
                assert_refused(&answer, uri);
            }
            // The control: without the header, the same path answers.
            let answer = edger.send(method, uri, &[]).await;
            assert_eq!(answer.status, StatusCode::OK, "{uri}");
        }
    }
}

#[tokio::test]
async fn a_script_inside_the_path_of_the_app_is_served() {
    let edger = fixture();
    for uri in [
        "/code/",
        "/code/sw.js",
        "/code/a/b/sw.js?v=1",
        "/code//sw.js",
        "/code/..sw.js",
        "/code/%252f.js",
        "/code@1.0.0/sw.js",
        "/code@latest/sw.js",
        "/@acme/code/sw.js",
        "/@acme/code@1.0.0/sw.js",
        "/routes/sw.js",
        "/wasm/sw.js",
        "/hono/assets/sw.js",
        "/tanstack/sw.js",
        "/wasm-full/sw.js",
        "/wasm-full/api/sw.js",
        "/site/sw.js",
        "/site@1.0.0/sw.js",
        "/a/sw.js",
        // A base written with a final slash.
        "/shop//sw.js",
        "/based/sw.js",
        "/hosted/sw.js",
    ] {
        let answer = edger.get(uri, &[SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}: {}", answer.body);
        assert_eq!(allowed(&answer), 0, "{uri}");
    }
}

#[tokio::test]
async fn an_ambiguous_path_is_refused() {
    let edger = fixture();
    for uri in [
        "//code/sw.js",
        "///code/sw.js",
        "//code",
        "/@acme//code/sw.js",
        "/code/../sw.js",
        "/code/./sw.js",
        "/code/..",
        "/code/%2e%2e/sw.js",
        "/code/.%2E/sw.js",
        "/code/%2e/sw.js",
        "/code/..%2fsw.js",
        "/code/..%2Fsw.js",
        "/code/a%5c..%5Csw.js",
        "/code/..\\sw.js",
        "/a/../sw.js",
    ] {
        assert_refused(&edger.get(uri, &[SCRIPT]).await, uri);
        let answer = edger.get(uri, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "control {uri}");
    }
}

#[tokio::test]
async fn an_app_whose_name_or_base_starts_another_path_does_not_own_it() {
    let edger = fixture();
    // `/codes` is another app, and `/ab` is not below the base `/a`.
    assert_refused(&edger.get("/codes", &[SCRIPT]).await, "/codes");
    let answer = edger.get("/codes/sw.js", &[SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = edger.get("/ab/sw.js", &[SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn any_form_of_the_request_header_counts() {
    let edger = fixture();
    let cases: &[&[(&str, &[u8])]] = &[
        &[("Service-Worker", b"script")],
        &[("SERVICE-WORKER", b"SCRIPT")],
        &[("service-worker", b" script ")],
        &[("service-worker", b"script, script")],
        &[("service-worker", b"other")],
        &[("service-worker", b"")],
        &[("service-worker", b"\xff")],
        &[SCRIPT, SCRIPT],
        &[("service-worker", b"other"), SCRIPT],
    ];
    for headers in cases {
        assert_refused(&edger.get("/code", headers).await, &format!("{headers:?}"));
        // A value that is not text is refused for any app, by another rule.
        let answer = edger.get("/code/sw.js", headers).await;
        assert_ne!(answer.status, StatusCode::FORBIDDEN, "{headers:?}");
    }
    // Other names are not the header.
    for name in ["x-service-worker", "service-worker-allowed"] {
        let answer = edger.get("/code", &[(name, b"script")]).await;
        assert_eq!(answer.status, StatusCode::OK, "{name}");
    }
}

#[tokio::test]
async fn on_its_own_host_an_app_keeps_every_scope() {
    let edger = fixture();
    let own: (&str, &[u8]) = ("host", b"app.example");
    for uri in [
        "/",
        "/sw.js",
        "/hosted",
        "/a/../sw.js",
        "//sw.js",
        "/stream",
    ] {
        for headers in [&[own, SCRIPT][..], &[own][..]] {
            let answer = edger.get(uri, headers).await;
            assert_eq!(answer.status, StatusCode::OK, "{uri}");
            assert_eq!(allowed(&answer), 2, "{uri}");
        }
    }
    let site: (&str, &[u8]) = ("host", b"site.example");
    let answer = edger.get("/sw.js", &[site, SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn the_own_host_counts_only_for_a_request_that_arrives_on_it() {
    let edger = fixture();
    // `console.example` is reserved: it has no owner.
    for host in ["console.example", "other.example"] {
        let host = ("host", host.as_bytes());
        assert_refused(&edger.get("/hosted", &[host, SCRIPT]).await, "/hosted");
        let answer = edger.get("/hosted/sw.js", &[host, SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_guest_without_scope(&answer, "/hosted/sw.js");
        // An app that does not answer here is still absent, not refused.
        let answer = edger.get("/hidden", &[host, SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn neither_a_core_name_in_a_scope_nor_a_declared_reserved_host_is_out_of_the_rule() {
    let edger = fixture();
    let console: (&str, &[u8]) = ("host", b"console.example");
    for uri in ["/@acme/cpanel", "/@acme/cpanel@1.0.0", "/claims"] {
        assert_refused(&edger.get(uri, &[console, SCRIPT]).await, uri);
        let answer = edger.get(uri, &[console]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert_guest_without_scope(&answer, uri);
    }
}

#[tokio::test]
async fn the_console_and_the_control_plane_are_out_of_the_rule() {
    let edger = fixture();
    let answer = edger.get("/cpanel", &[SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(allowed(&answer), 2);
    for uri in ["/webide/sw.js", "/webide", "/health", "/ready"] {
        let answer = edger.get(uri, &[SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
    }
}
