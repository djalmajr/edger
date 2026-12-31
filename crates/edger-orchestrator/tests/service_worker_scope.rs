//! EDG-135 and EDG-136: away from its own host, an app registers a service
//! worker only for its own path, and no header of its answers acts on the whole
//! origin.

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
use edger_orchestrator::observability::{
    OperationalEvent, OperationalEventQuery, OperationalStore,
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

/// Every other header that acts on the whole origin, written as in its
/// specification.
const WHOLE_ORIGIN: [&str; 10] = [
    "NEL",
    "Report-To",
    "Reporting-Endpoints",
    "Strict-Transport-Security",
    "Clear-Site-Data",
    "Alt-Svc",
    "Accept-CH",
    "Origin-Agent-Cluster",
    "Set-Login",
    "Use-As-Dictionary",
];

fn answer(req: &SerializedRequest) -> SerializedResponse {
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "text/javascript".into()),
        ("etag".into(), "W/\"guest\"".into()),
        ("Service-Worker-Allowed".into(), "/".into()),
        ("x-guest".into(), "kept".into()),
        ("SERVICE-WORKER-ALLOWED".into(), "/".into()),
        ("set-cookie".into(), "session=1; Path=/code".into()),
        ("Vary".into(), "Accept-Language".into()),
    ];
    for name in WHOLE_ORIGIN {
        headers.push((name.to_ascii_uppercase(), "first".into()));
        headers.push((name.to_ascii_lowercase(), "second, third".into()));
    }
    // What the app received.
    for name in ["if-none-match", "if-modified-since"] {
        let seen = req.headers.iter().any(|(key, _)| key == name);
        headers.push((format!("x-seen-{name}"), seen.to_string()));
    }
    if req.uri.ends_with("/listed") {
        headers.push(("Vary".into(), "Accept, SERVICE-WORKER".into()));
    }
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
    events: OperationalStore,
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
        ("private", format!("{CODE}logPath: redacted\n")),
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
    // An app with two versions.
    write_app(&apps, "twice", CODE);
    let second = apps.join("twice@2.0.0");
    fs::create_dir_all(&second).unwrap();
    fs::write(
        second.join("manifest.yaml"),
        format!("name: twice\nversion: \"2.0.0\"\n{CODE}"),
    )
    .unwrap();
    fs::write(second.join("server.ts"), "export {};").unwrap();
    write_app(&core, "cpanel", CODE);
    write_app(&core, "webide", SPA);

    let server = ServerState::new_unready();
    server.set_sse_broker(SseBroker::new(SseLimits {
        max_connections: 8,
        max_connections_per_app: 8,
        heartbeat: std::time::Duration::from_secs(60),
    }));
    let events = server.operational_events();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory));
    server.mark_ready(pool.clone());
    let reserved = ReservedHosts::parse("console.example").unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: load_manifests_at_boot(&[core], None, &[apps], reserved).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    });
    Fixture {
        app,
        events,
        _root: root,
    }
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

    /// The events of refused scripts, the oldest first.
    fn refusals(&self) -> Vec<OperationalEvent> {
        let mut events = self
            .events
            .query(OperationalEventQuery {
                kind: Some("worker.service_worker_scope".into()),
                limit: Some(500),
                ..Default::default()
            })
            .events;
        events.sort_by_key(|event| event.id);
        events
    }

    async fn get(&self, uri: &str, headers: &[(&str, &[u8])]) -> Answer {
        self.send(Method::GET, uri, headers).await
    }
}

const SCRIPT: (&str, &[u8]) = ("service-worker", b"script");
const INVOKE_KEY: (&str, &[u8]) = ("x-edger-control-authorization", b"Bearer test-root");

fn count(answer: &Answer, name: &str) -> usize {
    answer.headers.get_all(name).iter().count()
}

fn allowed(answer: &Answer) -> usize {
    count(answer, "service-worker-allowed")
}

/// How many fields of `Vary` name the header, alone or in a list.
fn varies_by_script(answer: &Answer) -> usize {
    answer
        .headers
        .get_all("vary")
        .iter()
        .flat_map(|value| value.to_str().unwrap().split(','))
        .filter(|name| name.trim().eq_ignore_ascii_case("service-worker"))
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

/// The answer of the code of the app, with its own headers and none that acts
/// on the whole origin.
#[track_caller]
fn assert_guest_without_scope(answer: &Answer, case: &str) {
    assert_eq!(answer.headers["x-guest"], "kept", "{case}: not the guest");
    assert_eq!(allowed(answer), 0, "{case}: {:?}", answer.headers);
    for name in WHOLE_ORIGIN {
        assert_eq!(count(answer, name), 0, "{case}: {name}");
    }
    assert_eq!(answer.headers["set-cookie"], "session=1; Path=/code");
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
async fn a_304_without_the_request_header_keeps_the_rule_of_the_headers() {
    let edger = fixture();
    let known: (&str, &[u8]) = ("if-none-match", b"W/\"guest\"");
    for uri in ["/code/sw.js", "/wasm/sw.js", "/hono/data"] {
        let answer = edger.get(uri, &[known]).await;
        assert_eq!(answer.status, StatusCode::NOT_MODIFIED, "{uri}");
        assert_eq!(allowed(&answer), 0, "{uri}");
        assert_eq!(varies_by_script(&answer), 0, "{uri}");
    }
    // The 304 of the app itself.
    let answer = edger.get("/code/unchanged", &[]).await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
    assert_guest_without_scope(&answer, "/code/unchanged");
}

const KNOWN: [(&str, &[u8]); 3] = [
    ("If-None-Match", b"W/\"guest\""),
    ("if-none-match", b"*"),
    ("If-Modified-Since", b"Fri, 25 Dec 2026 00:00:00 GMT"),
];

fn seen(answer: &Answer) -> [&str; 2] {
    ["x-seen-if-none-match", "x-seen-if-modified-since"]
        .map(|name| answer.headers[name].to_str().unwrap())
}

#[tokio::test]
async fn a_script_is_answered_in_full_and_varies_by_the_request_header() {
    let edger = fixture();
    let [tag, any, date] = KNOWN;
    for uri in [
        "/code/sw.js",
        "/code/stream",
        "/code@1.0.0/sw.js",
        "/routes/sw.js",
        "/wasm/sw.js",
        "/hono/data",
        "/wasm-full/api/sw.js",
        "/a/sw.js",
        "/hosted/sw.js",
    ] {
        let answer = edger.get(uri, &[tag, any, date, SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert!(!answer.body.is_empty(), "{uri}");
        assert_eq!(seen(&answer), ["false", "false"], "{uri}");
        assert_eq!(varies_by_script(&answer), 1, "{uri}");
        // The `Vary` of the app stays.
        assert_eq!(answer.headers["vary"], "Accept-Language", "{uri}");
        assert_guest_without_scope(&answer, uri);
        // The control: without the header, the app decides.
        let answer = edger.get(uri, &[date]).await;
        assert_eq!(seen(&answer), ["false", "true"], "{uri}");
        assert_eq!(varies_by_script(&answer), 0, "{uri}");
    }
    // A file that EdgeR serves, with the validator of EdgeR.
    for uri in ["/site/sw.js", "/hono/assets/sw.js", "/wasm-full/sw.js"] {
        let first = edger.get(uri, &[]).await;
        assert_eq!(first.status, StatusCode::OK, "{uri}");
        assert_eq!(varies_by_script(&first), 0, "{uri}");
        let etag = first.headers["etag"].as_bytes();
        let again = edger.get(uri, &[("if-none-match", etag)]).await;
        assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{uri}");
        let script = edger.get(uri, &[("if-none-match", etag), SCRIPT]).await;
        assert_eq!(script.status, StatusCode::OK, "{uri}");
        assert_eq!(script.body, first.body, "{uri}");
        assert_eq!(varies_by_script(&script), 1, "{uri}");
    }
    // Already in the list of the app.
    let answer = edger.get("/code/listed", &[SCRIPT]).await;
    assert_eq!(varies_by_script(&answer), 1);
}

#[tokio::test]
async fn a_304_of_the_app_is_never_the_answer_to_a_script() {
    let edger = fixture();
    let invoke = "/api/admin/workers/code/invoke/unchanged";
    for uri in ["/code/unchanged", "/wasm/unchanged", "/a/unchanged"] {
        let answer = edger.get(uri, &[SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{uri}");
        assert!(answer.body.contains("SERVICE_WORKER_NOT_MODIFIED"), "{uri}");
        let answer = edger.get(uri, &[]).await;
        assert_eq!(answer.status, StatusCode::NOT_MODIFIED, "{uri}");
    }
    let answer = edger.get(invoke, &[INVOKE_KEY]).await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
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
    // EDG-220: with the app of the root in the fixture, `/ab/sw.js` is a
    // path that answers "no such app" and the root takes it — the app of
    // the base `/a` never does. The root app of a shared origin refuses a
    // script of the whole origin (EDG-135), the same answer a name of no
    // app gets; the visitor of no root app still sees the absence
    // (root_app.rs proves both cases).
    assert_refused(&edger.get("/ab/sw.js", &[SCRIPT]).await, "/ab/sw.js");
    let answer = edger.get("/ab/sw.js", &[]).await;
    assert_eq!(answer.status, StatusCode::OK, "/ab/sw.js: {}", answer.body);
    assert_eq!(answer.body, "guest");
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
            for name in WHOLE_ORIGIN {
                assert_eq!(count(&answer, name), 2, "{uri}: {name}");
            }
            assert_eq!(varies_by_script(&answer), 0, "{uri}");
        }
    }
    // On it the validators and the 304 are of the app too.
    let answer = edger
        .get("/sw.js", &[own, SCRIPT, KNOWN[0], KNOWN[2]])
        .await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
    let answer = edger
        .get("/stream", &[own, SCRIPT, KNOWN[0], KNOWN[2]])
        .await;
    assert_eq!(seen(&answer), ["true", "true"]);
    let answer = edger.get("/unchanged", &[own, SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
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
        // EDG-220: an app that does not answer here answers "no such app",
        // and the fixture has the app of the root: the path goes to the
        // root app, which refuses the script of a shared origin (EDG-135)
        // — the same answer a name of no app gets, so the hidden app stays
        // indistinguishable from the one that does not exist. The route
        // app answering without the script and the absence without a root
        // app are proven in the root_app.rs table.
        assert_refused(&edger.get("/hidden", &[host, SCRIPT]).await, "/hidden");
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
    for name in WHOLE_ORIGIN {
        assert_eq!(count(&answer, name), 2, "{name}");
    }
    assert_eq!(varies_by_script(&answer), 0);
    let answer = edger.get("/cpanel/unchanged", &[SCRIPT]).await;
    assert_eq!(answer.status, StatusCode::NOT_MODIFIED);
    for uri in ["/webide/sw.js", "/webide", "/health", "/ready"] {
        let answer = edger.get(uri, &[SCRIPT]).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refusal_is_recorded_once_a_minute_for_each_version() {
    let edger = fixture();
    let trace: (&str, &[u8]) = (
        "traceparent",
        b"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
    );
    let id: (&str, &[u8]) = ("x-request-id", b"first");
    let uri = "/code/../sw.js?token=hidden";
    assert_refused(&edger.get(uri, &[SCRIPT, trace, id]).await, uri);
    let events = edger.refusals();
    assert_eq!(events.len(), 1);
    let event = serde_json::to_value(&events[0]).unwrap();
    for (field, value) in [
        ("level", "warn"),
        ("worker", "code"),
        ("version", "1.0.0"),
        ("code", "SERVICE_WORKER_SCOPE"),
        ("outcome", "refused"),
        ("method", "GET"),
        ("path", "/../sw.js"),
        ("requestId", "first"),
        ("traceId", "0af7651916cd43dd8448eb211c80319c"),
    ] {
        assert_eq!(event[field], value, "{field}: {event}");
    }
    assert_eq!(event["status"], 403);
    assert!(!event.to_string().contains("hidden"));

    // Inside the minute nothing more, from any route of the version.
    tokio::time::advance(std::time::Duration::from_secs(59)).await;
    for uri in ["/code", "/code@1.0.0", "/code@latest"] {
        assert_refused(&edger.get(uri, &[SCRIPT]).await, uri);
    }
    let invoke = "/api/admin/workers/code/invoke/sw.js";
    assert_refused(&edger.get(invoke, &[INVOKE_KEY, SCRIPT]).await, invoke);
    assert_eq!(edger.refusals().len(), 1);
    // Another app has its own minute.
    assert_refused(&edger.get("/@acme/code", &[SCRIPT]).await, "/@acme/code");
    let events = edger.refusals();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].worker.as_deref(), Some("@acme/code"));
    // And so does another version of an app.
    for uri in ["/twice@1.0.0", "/twice@2.0.0", "/twice@1.0.0"] {
        assert_refused(&edger.get(uri, &[SCRIPT]).await, uri);
    }
    let versions: Vec<_> = edger.refusals()[2..]
        .iter()
        .map(|event| event.version.clone().unwrap())
        .collect();
    assert_eq!(versions, ["1.0.0", "2.0.0"]);
    // And after the minute the version is recorded again.
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert_refused(&edger.get("/code", &[SCRIPT]).await, "/code");
    assert_eq!(edger.refusals().len(), 5);
}

#[tokio::test]
async fn an_accepted_script_records_no_refusal() {
    let edger = fixture();
    for uri in ["/code/sw.js", "/cpanel"] {
        assert_eq!(edger.get(uri, &[SCRIPT]).await.status, StatusCode::OK);
    }
    assert_eq!(edger.get("/code", &[]).await.status, StatusCode::OK);
    assert!(edger.refusals().is_empty());
}

#[tokio::test]
async fn the_event_of_a_refusal_hides_the_path_when_the_manifest_asks() {
    let edger = fixture();
    let uri = "/private/..%2fpatient-42";
    assert_refused(&edger.get(uri, &[SCRIPT]).await, uri);
    let events = edger.refusals();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].path.as_deref(), Some("[redacted]"));
    let text = serde_json::to_string(&events[0]).unwrap();
    assert!(!text.contains("patient-42"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusals_at_the_same_time_are_recorded_once() {
    let edger = Arc::new(fixture());
    let start = Arc::new(tokio::sync::Barrier::new(32));
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let (edger, start) = (Arc::clone(&edger), Arc::clone(&start));
        requests.spawn(async move {
            start.wait().await;
            edger.get("/code", &[SCRIPT]).await.status
        });
    }
    while let Some(status) = requests.join_next().await {
        assert_eq!(status.unwrap(), StatusCode::FORBIDDEN);
    }
    assert_eq!(edger.refusals().len(), 1);
}
