//! EDG-218: access statistics through the real pipeline and the real route.
//!
//! Static-SPA apps stand for the visits: no Deno, the bytes of the answer
//! are exact with compression off. What is proven here:
//! - a visit counted with exact numbers end to end (totals, status classes,
//!   the four lists, the visitor), and the control plane, the 404 of a name
//!   that is not an app and the internal (cron-shaped) visit not counted;
//! - the route contract: permission, `range` and `version` validation,
//!   `apps` only without a worker, an unvisited app as zeros, `no-store`;
//! - off (`AccessStats` never started): zeros without a file on the volume;
//! - the numbers survive a restart of the writer (the exit flush is real);
//! - a damaged store is moved aside on the first write, a store that cannot
//!   be opened answers 503 and not zeros;
//! - the visitor's address and User-Agent appear neither in the file nor in
//!   the log line of the visit;
//! - the start of the record (`recordedSince`) is a real timestamp on the
//!   daily range and follows the `namespace` filter without a worker.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Once};

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use edger_isolation::DenoProcessIsolate;
use edger_orchestrator::access_stats::{AccessStats, AccessStatsSettings};
use edger_orchestrator::compression::CompressionConfig;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ApiKeyService, ControlAuth, OrchestratorState,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

static LOG_INIT: Once = Once::new();
static LOGS: Mutex<Option<Arc<Mutex<Vec<u8>>>>> = Mutex::new(None);

/// One in-memory log for the whole binary: the privacy test searches it.
fn capture_logs() -> Arc<Mutex<Vec<u8>>> {
    LOG_INIT.call_once(|| {
        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        *LOGS.lock().unwrap() = Some(Arc::clone(&buffer));
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || BufferWriter(Arc::clone(&buffer)))
            .init();
    });
    Arc::clone(LOGS.lock().unwrap().as_ref().unwrap())
}

#[derive(Clone)]
struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct SpaFactory;

impl IsolateFactory for SpaFactory {
    fn create_isolate(&self, _worker: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        // The static app never asks for an isolate; the pool only needs a
        // factory to be built.
        Box::new(DenoProcessIsolate::new())
    }
}

/// One EdgeR state on its own worker root, with the statistics on unless
/// `stats` is `false`, and compression off so the bytes are exact.
fn state(root: &std::path::Path, stats: bool) -> OrchestratorState {
    state_with(
        root,
        stats,
        CompressionConfig {
            enabled: false,
            ..Default::default()
        },
    )
}

fn state_with(
    root: &std::path::Path,
    stats: bool,
    compression: CompressionConfig,
) -> OrchestratorState {
    let server = ServerState::new_unready();
    server.set_compression_config(compression);
    if stats {
        server.set_access_stats(AccessStats::start(root, AccessStatsSettings { days: 30 }));
    }
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(SpaFactory));
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_dirs(&[root.to_path_buf()]).unwrap(),
        auth: ControlAuth::with_static_key("test-root")
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
    }
}

/// A static SPA app with a known body.
fn spa_app(root: &std::path::Path) -> Vec<u8> {
    spa_named(root, "spa-app")
}

fn spa_named(root: &std::path::Path, name: &str) -> Vec<u8> {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.yaml"),
        format!(
            "name: {name}\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: spa\nmaxBodySize: 2kb\n"
        ),
    )
    .unwrap();
    let html = format!("<!doctype html><html><body>{}", "h".repeat(2048));
    std::fs::write(dir.join("index.html"), html.as_bytes()).unwrap();
    html.into_bytes()
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    peer: Option<&str>,
) -> (StatusCode, Vec<u8>, Vec<(String, String)>) {
    call_body(app, method, path, headers, peer, Body::empty()).await
}

#[allow(clippy::too_many_arguments)]
async fn call_body(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    peer: Option<&str>,
    body: Body,
) -> (StatusCode, Vec<u8>, Vec<(String, String)>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let mut req = builder.body(body).unwrap();
    if let Some(peer) = peer {
        req.extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    }
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let body = to_bytes(res.into_body(), 8 * 1024 * 1024).await.unwrap();
    (status, body.to_vec(), headers)
}

const AUTH: (&str, &str) = ("authorization", "Bearer test-root");

async fn report(app: &Router, query: &str) -> serde_json::Value {
    report_with(app, query, AUTH).await
}

async fn report_with(app: &Router, query: &str, auth: (&str, &str)) -> serde_json::Value {
    let (status, body, headers) = call(
        app,
        Method::GET,
        &format!("/api/admin/observability/access{query}"),
        &[auth],
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "report body: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(
        headers
            .iter()
            .find(|(k, _)| k == "cache-control")
            .map(|(_, v)| v.as_str()),
        Some("no-store"),
        "every report answer is no-store"
    );
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn a_visit_through_the_pipeline_counts_with_exact_numbers() {
    let root = tempfile::tempdir().unwrap();
    let html = spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));

    // One desktop visit with a country, a referrer and a proxy chain.
    let (status, body, _) = call(
        &app,
        Method::GET,
        "/spa-app/",
        &[
            ("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
            ("cf-ipcountry", "BR"),
            ("referer", "https://www.google.com/search?q=edger"),
            ("x-forwarded-for", "198.51.100.1, 198.51.100.2"),
        ],
        Some("203.0.113.9:5555"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The SPA answer carries the injected base in front of the file.
    let served = format!(
        "<base href=\"/spa-app/\" />{}",
        String::from_utf8_lossy(&html)
    );
    assert_eq!(body, served.as_bytes());

    // One bot POST: the SPA answers it with the page (200). It counts as a
    // request, it is not a visitor, and it enters no path list.
    let (status, post_body, _) = call(
        &app,
        Method::POST,
        "/spa-app/",
        &[("user-agent", "curl/8.0")],
        Some("203.0.113.9:5555"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the SPA answers every method");

    // A body over the app's own `maxBodySize`: a 4xx counted with the
    // status the client got, from the pool's validation.
    let (status, too_big_body, _) = call_body(
        &app,
        Method::POST,
        "/spa-app/",
        &[("user-agent", "curl/8.0")],
        Some("203.0.113.7:4000"),
        Body::from(vec![7u8; 4096]),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // A name that is not an app and a control-plane call do not count.
    let (status, _, _) = call(&app, Method::GET, "/nope/", &[], Some("203.0.113.9:5555")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The cron shape: the internal mark with the root key does not count.
    let (status, _, _) = call(
        &app,
        Method::GET,
        "/spa-app/",
        &[AUTH, ("x-edger-internal", "true")],
        Some("203.0.113.4:1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let json = report(&app, "?range=24h").await;
    assert_eq!(json["enabled"], serde_json::json!(true));
    assert_eq!(json["range"], "24h");
    assert_eq!(json["totals"]["requests"], 3, "the three visits of the app");
    assert_eq!(
        json["totals"]["bytes"],
        (served.len() + post_body.len() + too_big_body.len()) as u64
    );
    assert_eq!(json["totals"]["status"]["2xx"], 2);
    assert_eq!(json["totals"]["status"]["4xx"], 1);
    assert_eq!(json["totals"]["status"]["3xx"], 0);
    assert_eq!(json["totals"]["status"]["5xx"], 0);
    assert_eq!(json["totals"]["visitors"], 1, "the bot is not a visitor");
    assert!(json["totals"]["durationMs"]["p50"].is_number());
    assert_eq!(json["points"].as_array().unwrap().len(), 24);
    assert!(json["recordedSince"].is_string(), "one hour of history");

    // The lists: only the 2xx GET of the HTML page enters the path list.
    let paths = json["top"]["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 1, "the POSTs have no path entry: {paths:?}");
    assert_eq!(paths[0]["key"], "/");
    assert_eq!(paths[0]["requests"], 1);
    assert_eq!(json["top"]["countries"][0]["key"], "BR");
    assert_eq!(json["top"]["countries"][0]["requests"], 1);
    assert_eq!(json["top"]["referrers"][0]["key"], "www.google.com");
    let devices = json["top"]["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2, "desktop and bot: {devices:?}");
    assert_eq!(
        devices
            .iter()
            .map(|d| d["requests"].as_u64().unwrap())
            .sum::<u64>(),
        3
    );

    // The apps array: the one app, without a namespace.
    let apps = json["apps"].as_array().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["name"], "spa-app");
    assert!(apps[0]["namespace"].is_null());
    assert_eq!(apps[0]["requests"], 3);
    assert_eq!(apps[0]["visitors"], 1);
}

#[tokio::test]
async fn the_route_holds_the_contract() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[("user-agent", "Mozilla/5.0 (X11; Linux x86_64)")],
        Some("198.51.100.7:9"),
    )
    .await;

    // No credential: 401.
    let (status, _, _) = call(
        &app,
        Method::GET,
        "/api/admin/observability/access",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // `range` and the orphan `version` are 400 VALIDATION_ERROR.
    for (query, field) in [
        ("?range=9x", "range"),
        ("?range=", "range"),
        ("?version=1.0.0", "version"),
    ] {
        let (status, body, headers) = call(
            &app,
            Method::GET,
            &format!("/api/admin/observability/access{query}"),
            &[AUTH],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "VALIDATION_ERROR", "{query}: {json}");
        assert!(json["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{field}:")));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "cache-control" && v == "no-store"));
    }

    // A worker filter carries no apps array; the version narrows counters.
    let json = report(&app, "?worker=spa-app&version=1.0.0").await;
    assert!(json.get("apps").is_none(), "worker filter, no apps: {json}");
    assert_eq!(json["totals"]["requests"], 1);

    // An app that never answered: zeros, not 404.
    let json = report(&app, "?worker=never-installed").await;
    assert_eq!(json["enabled"], serde_json::json!(true));
    assert_eq!(json["totals"]["requests"], 0);
    assert!(json["totals"]["durationMs"]["p50"].is_null());
    assert!(json["recordedSince"].is_null());
    assert_eq!(json["points"].as_array().unwrap().len(), 24);

    // 30d: thirty daily points, each with a visitor number.
    let json = report(&app, "?range=30d").await;
    let points = json["points"].as_array().unwrap();
    assert_eq!(points.len(), 30);
    assert!(points[29]["visitors"].is_number());
    // 7d: 168 hourly points, hours carry no visitor number.
    let json = report(&app, "?range=7d").await;
    let points = json["points"].as_array().unwrap();
    assert_eq!(points.len(), 168);
    assert!(points[167]["visitors"].is_null());
}

#[tokio::test]
async fn off_answers_disabled_and_touches_nothing() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), false));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[],
        Some("203.0.113.9:5555"),
    )
    .await;

    let json = report(&app, "").await;
    assert_eq!(json["enabled"], serde_json::json!(false));
    assert_eq!(json["totals"]["requests"], 0);
    assert_eq!(json["points"].as_array().unwrap().len(), 24);
    assert!(json["top"]["paths"].as_array().unwrap().is_empty());
    assert!(
        !root.path().join(".edger/access-stats.db").exists(),
        "the module off must not create the store"
    );
}

#[tokio::test]
async fn the_numbers_survive_a_restart_of_the_writer() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    {
        let app = build_pipeline(state(root.path(), true));
        for _ in 0..3 {
            call(
                &app,
                Method::GET,
                "/spa-app/",
                &[],
                Some("203.0.113.9:5555"),
            )
            .await;
        }
        // The report flushes; then the whole state leaves and the exit
        // write has nothing left to do — which is what proves the flush.
        let json = report(&app, "").await;
        assert_eq!(json["totals"]["requests"], 3);
    }
    let db = root.path().join(".edger/access-stats.db");
    assert!(db.exists(), "the exit write put the file in place");

    // A second instance over the same volume reads the same numbers back.
    let app = build_pipeline(state(root.path(), true));
    let json = report(&app, "").await;
    assert_eq!(json["totals"]["requests"], 3);
}

#[tokio::test]
async fn a_damaged_store_is_moved_aside_and_the_visit_survives() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let db = root.path().join(".edger/access-stats.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    std::fs::write(&db, b"not a database, not even close").unwrap();

    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[],
        Some("203.0.113.9:5555"),
    )
    .await;

    // The report asks for the write: the damaged file goes aside, the visit
    // that was in memory is written to the new store.
    let json = report(&app, "").await;
    assert_eq!(json["enabled"], serde_json::json!(true));
    assert_eq!(json["totals"]["requests"], 1);
    assert!(
        root.path().join(".edger/access-stats.db.damaged").exists(),
        "the damaged file is kept for the operator"
    );
}

#[tokio::test]
async fn a_store_that_cannot_be_opened_answers_503() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    // A directory where the store should be: no open succeeds.
    std::fs::create_dir_all(root.path().join(".edger/access-stats.db")).unwrap();
    let app = build_pipeline(state(root.path(), true));
    let (status, body, headers) = call(
        &app,
        Method::GET,
        "/api/admin/observability/access",
        &[AUTH],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["code"], "ACCESS_STATS_UNAVAILABLE");
    assert!(headers
        .iter()
        .any(|(k, v)| k == "cache-control" && v == "no-store"));
}

#[tokio::test]
async fn the_address_and_the_user_agent_never_reach_the_volume_or_the_log() {
    let logs = capture_logs();
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[
            ("user-agent", "PrivacyProbe/9.9 (someone)"),
            ("x-forwarded-for", "198.51.100.222"),
        ],
        Some("203.0.113.9:5555"),
    )
    .await;
    let json = report(&app, "").await;
    assert_eq!(json["totals"]["requests"], 1);

    let mut file = Vec::new();
    std::fs::File::open(root.path().join(".edger/access-stats.db"))
        .unwrap()
        .read_to_end(&mut file)
        .unwrap();
    let buffer = logs.lock().unwrap();
    for needle in ["198.51.100.222", "203.0.113.9", "PrivacyProbe"] {
        assert!(
            !file.windows(needle.len()).any(|w| w == needle.as_bytes()),
            "the address or the UA is on the volume: {needle}"
        );
        assert!(
            !buffer.windows(needle.len()).any(|w| w == needle.as_bytes()),
            "the address or the UA is in the log: {needle}"
        );
    }
}

#[tokio::test]
async fn the_counted_bytes_are_the_ones_the_client_received_after_compression() {
    let root = tempfile::tempdir().unwrap();
    let html = spa_app(root.path());
    let app = build_pipeline(state_with(
        root.path(),
        true,
        CompressionConfig {
            enabled: true,
            min_bytes: 64,
            ..Default::default()
        },
    ));
    let (status, body, _) = call(
        &app,
        Method::GET,
        "/spa-app/",
        &[("accept-encoding", "gzip")],
        Some("203.0.113.9:5555"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The oracle: the counted bytes are the bytes that left, not the file.
    assert!(
        body.len() < html.len(),
        "the answer should have arrived compressed: {} vs {}",
        body.len(),
        html.len()
    );
    let json = report(&app, "").await;
    assert_eq!(json["totals"]["requests"], 1);
    assert_eq!(json["totals"]["bytes"], body.len() as u64);
}

#[tokio::test]
async fn a_key_only_reports_the_apps_of_its_scope() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    spa_named(root.path(), "other-app");
    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[],
        Some("203.0.113.9:5555"),
    )
    .await;
    call(
        &app,
        Method::GET,
        "/other-app/",
        &[],
        Some("203.0.113.9:5556"),
    )
    .await;

    // One key that may read the access statistics of `spa-app` only.
    let body = serde_json::json!({
        "name": "spa-reader",
        "permissions": ["observability:read"],
        "workers": ["spa-app"],
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/keys")
        .header(header::HOST, "localhost")
        .header(AUTH.0, AUTH.1)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(request).await.unwrap();
    let created_status = res.status();
    let created_body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    assert!(
        created_status.is_success(),
        "key create: {created_status} {}",
        String::from_utf8_lossy(&created_body)
    );
    let created: serde_json::Value = serde_json::from_slice(&created_body).unwrap();
    let reader = created["rawKey"].as_str().unwrap().to_string();

    // In scope: the one request of its app. A scoped key reads its own app
    // through the ordinary routes too.
    let bearer = format!("Bearer {reader}");
    let auth = ("authorization", bearer.as_str());
    let (probe, _, _) = call(
        &app,
        Method::GET,
        "/api/admin/workers",
        &[auth],
        Some("203.0.113.9:5555"),
    )
    .await;
    assert_eq!(
        probe,
        StatusCode::FORBIDDEN,
        "the scoped key authenticates (it just holds no workers:read)"
    );
    let json = report_with(&app, "?worker=spa-app", auth).await;
    assert_eq!(json["totals"]["requests"], 1);

    // Out of scope: zeros and no 404, as any app without visits.
    let json = report_with(&app, "?worker=other-app", auth).await;
    assert_eq!(json["enabled"], serde_json::json!(true));
    assert_eq!(json["totals"]["requests"], 0);

    // Without a filter: the totals and the apps array cover the scope only.
    let json = report_with(&app, "", auth).await;
    assert_eq!(json["totals"]["requests"], 1, "other-app leaked: {json}");
    let apps = json["apps"].as_array().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["name"], "spa-app");

    // Root still sees both.
    let json = report(&app, "").await;
    assert_eq!(json["totals"]["requests"], 2);
}

#[tokio::test]
async fn a_body_dropped_without_being_read_counts_once() {
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));
    let request = Request::builder()
        .method(Method::GET)
        .uri("/spa-app/")
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    // The answer arrives and the client leaves: the body is dropped unread.
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);

    let json = report(&app, "").await;
    assert_eq!(
        json["totals"]["requests"], 1,
        "the dropped body must record the visit exactly once: {json}"
    );
}

// ------------------------------------------------------- the record's start

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The exact RFC 3339 answer for the start of a UTC day number: Howard
/// Hinnant's `civil_from_days`, so the test never repeats the code's own
/// formatting and agrees with it only by luck.
fn utc_day_stamp(day: i64) -> String {
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T00:00:00Z")
}

#[tokio::test]
async fn the_start_of_the_record_for_a_daily_range_is_the_utc_day_start() {
    // (EDG-218 F2) On the daily table the buckets are day numbers: the
    // start of the record is the UTC start of that day, not the day count
    // read as seconds, which answered a 1970 timestamp.
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[("user-agent", "Mozilla/5.0 (X11; Linux x86_64)")],
        Some("198.51.100.7:9"),
    )
    .await;

    let json = report(&app, "?range=30d").await;
    let points = json["points"].as_array().unwrap();
    let last = points[29]["start"].as_str().unwrap();
    assert!(
        last.ends_with("T00:00:00Z"),
        "a daily point starts a UTC day: {last}"
    );
    assert_eq!(
        json["recordedSince"], last,
        "one day of history: the record starts today, not in 1970: {json}"
    );

    // The hourly ranges keep their seconds: the record starts in the hour
    // the visit happened in.
    let json = report(&app, "?range=24h").await;
    let hour = json["points"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|p| p["requests"].as_u64() == Some(1))
        .expect("the hour of the visit");
    assert_eq!(json["recordedSince"], hour["start"], "{json}");
}

#[tokio::test]
async fn the_start_of_the_record_follows_the_namespace_filter() {
    // (EDG-218 F3) Without a worker filter an app outside the requested
    // namespace never answers for the start of the record.
    let root = tempfile::tempdir().unwrap();
    spa_app(root.path());
    let app = build_pipeline(state(root.path(), true));
    call(
        &app,
        Method::GET,
        "/spa-app/",
        &[("user-agent", "Mozilla/5.0 (X11; Linux x86_64)")],
        Some("198.51.100.7:9"),
    )
    .await;
    // The read flushes the writer: the file exists with its schema.
    report(&app, "?range=30d").await;

    // Two other apps in the same store, recorded on different days and in
    // different namespaces, as a leader and a standby would leave them.
    let now = now_secs();
    let day = now.div_euclid(86_400);
    let conn = rusqlite::Connection::open(root.path().join(".edger/access-stats.db")).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    conn.execute(
        "INSERT INTO access_day(worker, namespace, version, day, requests, bytes, s2, s3, s4, s5, hist)
         VALUES('a-new','@new','1.0.0',?1,1,10,1,0,0,0,X''),
               ('a-old','@old','1.0.0',?2,5,50,5,0,0,0,X'')",
        rusqlite::params![day, day - 3],
    )
    .unwrap();
    drop(conn);

    let json = report(&app, "?range=30d&namespace=@new").await;
    assert_eq!(
        json["recordedSince"],
        utc_day_stamp(day),
        "the three days of @old are outside this filter: {json}"
    );
    assert_eq!(
        json["totals"]["requests"], 1,
        "only @new is added up: {json}"
    );

    let json = report(&app, "?range=30d&namespace=@old").await;
    assert_eq!(json["recordedSince"], utc_day_stamp(day - 3), "{json}");

    let json = report(&app, "?range=30d").await;
    assert_eq!(
        json["recordedSince"],
        utc_day_stamp(day - 3),
        "without a filter the oldest namespace starts the record: {json}"
    );
}
