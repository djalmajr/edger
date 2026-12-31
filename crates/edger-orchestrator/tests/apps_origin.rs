//! EDG-118: an address of its own for the apps without `hosts`
//! (`EDGER_APPS_URL`).
//!
//! The router is the production one over the production load. What an address
//! must refuse is compared with the answer of an EdgeR that has no user app,
//! and what must not change with an EdgeR without the option.

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ApiKeyService, ConsoleAuthService, ControlAuth,
    CronMetrics, CronScheduler, CronSchedulerConfig, ManifestIndex, OrchestratorState,
    ReservedHosts, ServerState,
};
use edger_port::{Boot, Port};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::Value;
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const CONSOLE: &str = "console.example.com";
const APPS: &str = "apps.example.com";
const APPS_URL: &str = "https://apps.example.com";
const PATIENCE: Duration = Duration::from_secs(30);

// --- fixture ---------------------------------------------------------------

/// `(worker, uri)` of every request that reached an app.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

struct Factory(Seen);

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Answers {
            label: format!("{}@{}", worker.name, worker.version),
            seen: self.0.clone(),
        })
    }
}

/// An app that answers with its name, and with headers of a whole origin.
struct Answers {
    label: String,
    seen: Seen,
}

#[async_trait::async_trait]
impl Isolate for Answers {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.seen
            .lock()
            .unwrap()
            .push((self.label.clone(), req.uri));
        Ok(SerializedResponse {
            status: 200,
            headers: vec![
                ("clear-site-data".into(), "\"storage\"".into()),
                ("service-worker-allowed".into(), "/".into()),
            ],
            body: Some(bytes::Bytes::from(format!("app:{}", self.label))),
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
        unreachable!("no static app here")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no wasm app here")
    }
}

struct Fixture {
    app: Router,
    index: ManifestIndex,
    seen: Seen,
    root: tempfile::TempDir,
}

fn write_app(root: &Path, name: &str, version: &str, extra: &str) -> PathBuf {
    let dir = root.join(format!("{}@{version}", name.replace('/', "-")));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
    fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
    dir
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}")
}

fn write_user_apps(root: &Path) {
    write_app(root, "demo", "1.0.0", "");
    write_app(root, "demo", "2.0.0", "");
    write_app(root, "@acme/tool", "1.0.0", "");
    write_app(root, "store", "1.0.0", "base: /loja\n");
    write_app(root, "home", "1.0.0", "base: /\n");
    write_app(root, "own", "1.0.0", "hosts: [own.example.com]\n");
}

fn reserved(console: &str, apps_url: &str) -> ReservedHosts {
    ReservedHosts::parse(console)
        .unwrap()
        .with_apps_url(apps_url)
        .unwrap()
}

/// `write` puts the user apps on the volume before the boot.
fn boot(hosts: ReservedHosts, write: impl FnOnce(&Path)) -> Fixture {
    boot_with(ControlAuth::with_static_key(ROOT_KEY), hosts, write)
}

fn boot_with(auth: ControlAuth, hosts: ReservedHosts, write: impl FnOnce(&Path)) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let (user, core) = (root.path().join("user"), root.path().join("core"));
    for name in ["cpanel", "webide"] {
        write_app(&core, name, "1.0.0", "");
    }
    fs::create_dir(&user).unwrap();
    write(&user);
    let index = load_manifests_at_boot(&[core], None, &[user], hosts).unwrap();
    let seen = Seen::default();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory(seen.clone())));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: index.clone(),
        auth: auth
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(Arc::new(ConsoleAuthService::in_memory().unwrap())),
    });
    Fixture {
        app,
        index,
        seen,
        root,
    }
}

/// The two addresses, with every user app.
fn separated() -> Fixture {
    boot(reserved(CONSOLE, APPS_URL), write_user_apps)
}

#[derive(Debug, PartialEq)]
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

impl Fixture {
    async fn send(&self, mut request: Request<Body>) -> Reply {
        let peer = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 54321));
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (mut parts, body) = response.into_parts();
        parts.headers.remove("x-request-id");
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    async fn call(&self, method: &str, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    async fn get(&self, host: &str, path: &str) -> Reply {
        self.call("GET", path, &[("host", host)]).await
    }

    /// Sends an app package as root: an install, or an upload over a version.
    async fn send_package(&self, uri: &str, name: &str, extra: &str) -> Reply {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (file, text) in [
            ("manifest.yaml", manifest(name, "1.0.0", extra)),
            ("index.ts", "export default () => new Response();".into()),
        ] {
            writer
                .start_file(file, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(text.as_bytes()).unwrap();
        }
        let zip = writer.finish().unwrap().into_inner();
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("host", CONSOLE)
            .header("authorization", format!("Bearer {ROOT_KEY}"))
            .header("content-type", "application/zip")
            .body(Body::from(zip))
            .unwrap();
        self.send(request).await
    }

    async fn install(&self, name: &str, extra: &str) -> Reply {
        self.send_package("/api/admin/workers/install", name, extra)
            .await
    }

    #[track_caller]
    fn assert_no_app_called(&self) {
        assert_eq!(*self.seen.lock().unwrap(), []);
    }
}

#[track_caller]
fn assert_app(reply: &Reply, label: &str, what: &str) {
    assert_eq!(reply.status, StatusCode::OK, "{what}: {reply:?}");
    assert_eq!(reply.body, format!("app:{label}"), "{what}");
}

#[track_caller]
fn assert_absent(reply: &Reply, message: &str, what: &str) {
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{what}: {reply:?}");
    assert_eq!(reply.json()["code"], "NOT_FOUND", "{what}: {reply:?}");
    assert!(reply.body.contains(message), "{what}: {reply:?}");
}

// --- E1: the option --------------------------------------------------------

/// `(value, reason)`.
const INVALID: [(&str, &str); 25] = [
    ("apps.example.com", "has to start with http"),
    ("//apps.example.com", "has to start with http"),
    ("https:apps.example.com", "has to start with http"),
    ("ftp://apps.example.com", "http or https"),
    ("wss://apps.example.com", "http or https"),
    ("https://user@apps.example.com", "a user"),
    ("https://user:s3cret@apps.example.com", "a user"),
    ("https://user:s3cret@apps.example.com/x?y#z", "a user"),
    ("https://@apps.example.com", "a user"),
    ("https://apps.example.com/x", "a path"),
    ("https://apps.example.com//", "a path"),
    ("https://apps.example.com\\x", "a path"),
    ("https://apps.example.com?x=1", "a query"),
    ("https://apps.example.com/?", "a query"),
    ("https://apps.example.com#x", "a fragment"),
    ("https://apps.example.com/#", "a fragment"),
    ("https://", "plain host name"),
    ("https:///", "plain host name"),
    ("https://*.example.com", "plain host name"),
    ("https://apps..example.com", "plain host name"),
    ("https://\u{e1}pps.example.com", "plain host name"),
    ("https://[::1]", "port is not valid"),
    ("https://apps.example.com:", "port is not valid"),
    ("https://apps.example.com:0", "port is not valid"),
    ("https://apps.example.com:+443", "port is not valid"),
];

#[test]
fn an_invalid_address_is_an_error_that_names_the_option_and_the_reason() {
    let console = || ReservedHosts::parse(CONSOLE).unwrap();
    for (value, reason) in INVALID {
        let error = console().with_apps_url(value).expect_err(value).to_string();
        assert!(error.contains("EDGER_APPS_URL"), "{value}: {error}");
        assert!(error.contains(reason), "{value}: {error}");
        assert!(!error.contains("s3cret"), "{error}");
    }
    for value in [
        "https://console.example.com",
        "http://CONSOLE.example.com.:8080/",
    ] {
        let error = console().with_apps_url(value).expect_err(value).to_string();
        assert!(error.contains("also in EDGER_RESERVED_HOSTS"), "{error}");
    }
    for list in ["", " , "] {
        let error = ReservedHosts::parse(list)
            .unwrap()
            .with_apps_url(APPS_URL)
            .expect_err("no console host")
            .to_string();
        assert!(error.contains("EDGER_APPS_URL"), "{error}");
        assert!(
            error.contains("EDGER_RESERVED_HOSTS has to list"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn the_session_has_the_origin_as_a_browser_writes_it() {
    let origin = |list: &str, value: &str| {
        let fixture = boot(reserved(list, value), |_| {});
        async move {
            let headers = [
                ("host", CONSOLE),
                ("authorization", &format!("Bearer {ROOT_KEY}")),
            ];
            let reply = fixture.call("GET", "/api/admin/session", &headers).await;
            assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
            let body = reply.json();
            assert!(body.as_object().unwrap().contains_key("appsUrl"), "{body}");
            body["appsUrl"].clone()
        }
    };
    for (value, expected) in [
        ("https://apps.example.com", "https://apps.example.com"),
        (" HTTPS://Apps.Example.com./ ", "https://apps.example.com"),
        ("https://apps.example.com:443", "https://apps.example.com"),
        ("http://apps.example.com:80/", "http://apps.example.com"),
        ("http://apps.example.com:443", "http://apps.example.com:443"),
        ("http://apps.localhost:08080", "http://apps.localhost:8080"),
        ("http://10.0.0.7:3000", "http://10.0.0.7:3000"),
    ] {
        assert_eq!(origin(CONSOLE, value).await, expected, "{value}");
    }
    for list in ["", CONSOLE] {
        for value in ["", "  "] {
            assert_eq!(origin(list, value).await, Value::Null, "{list} {value:?}");
        }
    }
}

// --- E2: no app owns the address -------------------------------------------

#[tokio::test]
async fn no_app_may_declare_the_host_of_the_apps() {
    let claim = "hosts: [Apps.Example.com, free.example.com]\n";
    let fixture = boot(reserved(CONSOLE, APPS_URL), |root| {
        write_user_apps(root);
        write_app(root, "taker", "1.0.0", claim);
    });
    // Already on disk: it loads without that host and keeps the other one.
    assert_eq!(fixture.index.host_owner(APPS), None);
    let free = fixture.get("free.example.com", "/x").await;
    assert_app(&free, "taker@1.0.0", "free host");
    assert_app(&fixture.get(APPS, "/demo/").await, "demo@2.0.0", "apps");

    let refused = fixture
        .install("other", "hosts: [apps.example.com]\n")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{refused:?}");
    assert_eq!(refused.json()["code"], "HOST_RESERVED", "{refused:?}");
    assert!(!fixture.root.path().join("user/other@1.0.0").exists());

    // A files upload over an installed version: the claim, then the control.
    let uri = "/api/admin/workers/demo/files?version=1.0.0";
    let claim = "hosts: [apps.example.com]\n";
    let refused = fixture.send_package(uri, "demo", claim).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{refused:?}");
    assert_eq!(refused.json()["code"], "HOST_RESERVED", "{refused:?}");
    let same = fixture.send_package(uri, "demo", "").await;
    assert_eq!(same.status, StatusCode::OK, "{same:?}");

    // A subdomain is another host, and without the option this one is free.
    let sub = fixture
        .install("other", "hosts: [x.apps.example.com]\n")
        .await;
    assert_eq!(sub.status, StatusCode::CREATED, "{sub:?}");
    let shared = boot(reserved(CONSOLE, ""), |_| {});
    let taken = shared.install("other", "hosts: [apps.example.com]\n").await;
    assert_eq!(taken.status, StatusCode::CREATED, "{taken:?}");
    assert_app(&shared.get(APPS, "/").await, "other@1.0.0", "no option");
}

// --- E3: the console host --------------------------------------------------

/// Every form of the address of a user app, and what the same path says with
/// no app installed.
const APP_PATHS: [(&str, &str, &str); 9] = [
    ("/demo/", "demo@2.0.0", "worker not found: demo"),
    ("/demo", "demo@2.0.0", "worker not found: demo"),
    ("//demo/x", "demo@2.0.0", "worker not found: demo"),
    ("/demo@1.0.0/x", "demo@1.0.0", "worker not found: demo"),
    ("/demo@^1.0.0/", "demo@1.0.0", "worker not found: demo"),
    (
        "/@acme/tool/",
        "@acme/tool@1.0.0",
        "worker not found: @acme/tool",
    ),
    ("/loja", "store@1.0.0", "worker not found: loja"),
    ("/loja/x", "store@1.0.0", "worker not found: loja"),
    ("//", "home@1.0.0", "no homepage configured"),
];

#[tokio::test]
async fn the_console_host_answers_no_user_app_and_does_not_tell_it_exists() {
    let fixture = separated();
    let empty = boot(reserved(CONSOLE, ""), |_| {});
    for (path, label, message) in APP_PATHS {
        let reply = fixture.get(CONSOLE, path).await;
        assert_absent(&reply, message, path);
        assert_eq!(reply, empty.get(CONSOLE, path).await, "{path}");
        // The control: the same path on a host outside of the two lists.
        assert_app(&fixture.get("10.0.0.9", path).await, label, path);
    }
    for path in ["/demo@9.9.9/", "/store/", "/own/", "/no-app/", "/@acme/"] {
        let reply = fixture.get(CONSOLE, path).await;
        assert_eq!(reply, empty.get(CONSOLE, path).await, "{path}");
    }
}

#[tokio::test]
async fn the_console_host_keeps_the_control_plane_and_the_core_apps() {
    let fixture = separated();
    let before = boot(reserved(CONSOLE, ""), write_user_apps);
    for path in ["/cpanel/", "/webide/", "//cpanel/", "/webide@1.0.0/x"] {
        let label = format!(
            "{}@1.0.0",
            if path.contains("cpanel") {
                "cpanel"
            } else {
                "webide"
            }
        );
        assert_app(&fixture.get(CONSOLE, path).await, &label, path);
    }
    let root = fixture.get(CONSOLE, "/").await;
    assert_eq!(root.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(root.headers["location"], "cpanel/");
    for path in [
        "/",
        "/health",
        "/healthz",
        "/livez",
        "/ready",
        "/readyz",
        "/metrics",
        "/api/admin/login-options",
        "/api/admin/session",
        "/api/none",
        "/.well-known/x",
    ] {
        let reply = fixture.get(CONSOLE, path).await;
        assert_eq!(reply, before.get(CONSOLE, path).await, "{path}");
    }
}

// --- E4: the host of the apps ----------------------------------------------

#[tokio::test]
async fn the_host_of_the_apps_answers_every_route_of_an_app() {
    let fixture = separated();
    for (path, label, _) in APP_PATHS {
        assert_app(&fixture.get(APPS, path).await, label, path);
    }
    assert_app(&fixture.get(APPS, "/").await, "home@1.0.0", "/");
    // EDG-220: an app with its own host still has no route by name; with a
    // root app the visitor sees the root app, never `own` (the app stays
    // hidden on this origin, EDG-27, EDG-31). Without the root app the
    // answer is the absence of today.
    assert_app(&fixture.get(APPS, "/own/").await, "home@1.0.0", "/own/");
    assert!(
        !fixture
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(label, _)| label.starts_with("own@")),
        "the app with its own host answered a name route: {:?}",
        fixture.seen
    );

    let without_home = boot(reserved(CONSOLE, APPS_URL), |root| {
        write_app(root, "demo", "1.0.0", "");
        write_app(root, "own", "1.0.0", "hosts: [own.example.com]\n");
    });
    let root = without_home.get(APPS, "/").await;
    assert_absent(&root, "no homepage configured", "/");
    assert_absent(
        &without_home.get(APPS, "/own/").await,
        "worker not found: own",
        "/own/",
    );
}

/// The path of every route the control plane declares.
fn control_plane_paths() -> Vec<String> {
    let mut paths = Vec::new();
    for (source, from) in [
        (include_str!("../src/pipeline.rs"), "pub fn build_pipeline("),
        (include_str!("../src/admin_api.rs"), "pub fn router("),
    ] {
        let body = source.split(from).nth(1).unwrap();
        let body = body.split("\n}\n").next().unwrap();
        for route in body.split(".route(").skip(1) {
            let path = route.split('"').nth(1).unwrap();
            assert!(path.starts_with('/'), "{path}");
            paths.push(path.replace("{name}", "demo").replace("{*path}", "x"));
        }
    }
    paths.retain(|path| path != "/");
    assert!(paths.len() > 40, "{paths:?}");
    paths
}

#[tokio::test]
async fn the_host_of_the_apps_has_no_control_plane_whatever_the_method_or_the_key() {
    // Names that would answer if the path went on to the apps.
    let fixture = boot(reserved(CONSOLE, APPS_URL), |root| {
        write_user_apps(root);
        for name in ["metrics", "health", "healthz", "livez", "ready", "readyz"] {
            write_app(root, name, "1.0.0", "");
        }
    });
    let bearer = format!("Bearer {ROOT_KEY}");
    for path in control_plane_paths() {
        for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            let headers = [
                ("host", APPS),
                ("authorization", bearer.as_str()),
                ("x-edger-internal", "true"),
            ];
            let reply = fixture.call(method, &path, &headers).await;
            let what = format!("{method} {path}");
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{what}: {reply:?}");
            if method != "HEAD" {
                assert_absent(&reply, "worker not found: ", &what);
            }
        }
    }
    fixture.assert_no_app_called();
}

#[tokio::test]
async fn the_host_of_the_apps_has_no_core_app_and_no_reserved_path_in_any_spelling() {
    let fixture = separated();
    let bearer = format!("Bearer {ROOT_KEY}");
    for path in [
        "/cpanel",
        "/cpanel/",
        "//cpanel/",
        "///cpanel//x",
        "/cpanel@1.0.0/",
        "/cpanel@latest/",
        "/webide",
        "/webide/",
        "//webide",
        "/webide@^1.0.0/x",
        "/./cpanel/",
        "/../cpanel/",
        "/%2fcpanel/",
        "/%63panel/",
        "/\\cpanel/",
        "/api",
        "/api/",
        "/api/none",
        "//api/admin/session",
        "/./api/admin/session",
        "/../api/admin/session",
        "/%2fapi/admin/session",
        "/%61pi/admin/session",
        "/api%2fadmin/session",
        "/\\api/admin/session",
        "/.well-known/x",
        "//metrics",
        "/metrics/",
        "/health/",
    ] {
        for internal in ["false", "true"] {
            let headers = [
                ("host", APPS),
                ("authorization", bearer.as_str()),
                ("x-edger-internal", internal),
            ];
            let reply = fixture.call("GET", path, &headers).await;
            assert_absent(&reply, "worker not found: ", path);
        }
    }
    fixture.assert_no_app_called();
}

// --- E5: every other host --------------------------------------------------

#[tokio::test]
async fn the_other_hosts_answer_as_without_the_option() {
    let fixture = separated();
    let before = boot(reserved(CONSOLE, ""), write_user_apps);
    let hosts = [
        "own.example.com",
        "10.0.0.9:3000",
        "edger.default.svc.cluster.local",
        "localhost:3000",
        "example.com",
        "x.apps.example.com",
        "apps.example.com.other.example",
        "x.console.example.com",
        "not a host",
        "",
    ];
    let paths = APP_PATHS.iter().map(|(path, ..)| *path).chain([
        "/",
        "/cpanel/",
        "/webide/",
        "/health",
        "/ready",
        "/metrics",
        "/api/admin/login-options",
        "/api/none",
        "/no-app/",
    ]);
    for path in paths {
        for host in hosts {
            let reply = fixture.get(host, path).await;
            assert_eq!(reply, before.get(host, path).await, "{host} {path}");
        }
        let reply = fixture.call("GET", path, &[]).await;
        assert_eq!(reply, before.call("GET", path, &[]).await, "no host {path}");
    }
    let own = fixture.get("own.example.com", "/api/admin/session").await;
    assert_app(&own, "own@1.0.0", "own host");
    assert_app(
        &fixture.call("GET", "/demo/", &[]).await,
        "demo@2.0.0",
        "none",
    );
}

#[tokio::test]
async fn invoke_and_the_health_check_work_from_the_console_host() {
    let fixture = boot(reserved(CONSOLE, APPS_URL), |root| {
        write_app(root, "demo", "1.0.0", "healthCheck:\n  path: /ok\n");
    });
    let bearer = format!("Bearer {ROOT_KEY}");
    // `invoke` leaves `Authorization` to the app.
    let headers = [
        ("host", CONSOLE),
        ("authorization", bearer.as_str()),
        ("x-edger-control-authorization", bearer.as_str()),
    ];
    let invoked = fixture
        .call("GET", "/api/admin/workers/demo/invoke/x", &headers)
        .await;
    assert_app(&invoked, "demo@1.0.0", "invoke");
    let checked = fixture
        .call(
            "POST",
            "/api/admin/workers/demo/health-check?version=1.0.0",
            &headers,
        )
        .await;
    assert_eq!(checked.status, StatusCode::OK, "{checked:?}");
    let seen = fixture.seen.lock().unwrap().clone();
    let demo = |uri: &str| ("demo@1.0.0".to_string(), uri.to_string());
    assert_eq!(seen, [demo("/x"), demo("/ok")]);
}

#[tokio::test(start_paused = true)]
async fn a_cron_job_runs_with_the_option() {
    let fixture = boot(reserved(CONSOLE, APPS_URL), |root| {
        let cron = "cron:\n  - schedule: \"@every 1s\"\n    path: /tick\n";
        write_app(root, "demo", "1.0.0", cron);
    });
    let mut scheduler = CronScheduler::start(
        CronSchedulerConfig::new(Some(ROOT_KEY.into())),
        fixture.index.clone(),
        fixture.app.clone(),
        CronMetrics::default(),
    )
    .await;
    for _ in 0..100 {
        if !fixture.seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    scheduler.shutdown().await;
    let first = fixture.seen.lock().unwrap().first().cloned();
    assert_eq!(first, Some(("demo@1.0.0".into(), "/tick".into())));
}

// --- the decision ----------------------------------------------------------

#[tokio::test]
async fn the_host_is_compared_without_case_port_or_final_dot() {
    let fixture = boot(
        reserved(
            "Console.Example.com.:8443",
            "https://APPS.example.com.:9443",
        ),
        write_user_apps,
    );
    let spellings = |host: &str| {
        [
            host.to_string(),
            host.to_uppercase(),
            format!("{host}."),
            format!("{host}:443"),
            format!("{host}:"),
            format!("{host}.:8443"),
        ]
    };
    for host in spellings(CONSOLE) {
        let app = fixture.get(&host, "/demo/").await;
        assert_absent(&app, "worker not found: demo", &host);
        assert_app(&fixture.get(&host, "/cpanel/").await, "cpanel@1.0.0", &host);
    }
    for host in spellings(APPS) {
        assert_app(&fixture.get(&host, "/demo/").await, "demo@2.0.0", &host);
        let core = fixture.get(&host, "/cpanel/").await;
        assert_absent(&core, "worker not found: cpanel", &host);
        let health = fixture.get(&host, "/health").await;
        assert_absent(&health, "worker not found: health", &host);
    }
}

/// HTTP/2 brings the host in `:authority`, which the server puts in the URI;
/// HTTP/1.1 may send the same form. It wins over a different `Host`.
#[tokio::test]
async fn the_authority_of_the_uri_wins_over_the_host_header() {
    let fixture = separated();
    for headers in [&[][..], &[("host", CONSOLE)]] {
        let uri = |path: &str| format!("https://{APPS}{path}");
        let demo = fixture.call("GET", &uri("/demo/"), headers).await;
        assert_app(&demo, "demo@2.0.0", "apps");
        for path in ["/health", "/api/admin/session", "/cpanel/"] {
            let reply = fixture.call("GET", &uri(path), headers).await;
            assert_absent(&reply, "worker not found: ", path);
        }
    }
    for headers in [&[][..], &[("host", APPS)]] {
        let uri = |path: &str| format!("https://{CONSOLE}{path}");
        let demo = fixture.call("GET", &uri("/demo/"), headers).await;
        assert_absent(&demo, "worker not found: demo", "console");
        let core = fixture.call("GET", &uri("/cpanel/"), headers).await;
        assert_app(&core, "cpanel@1.0.0", "console");
    }
}

#[tokio::test]
async fn no_header_and_no_key_changes_the_side_of_a_request() {
    let fixture = separated();
    let bearer = format!("Bearer {ROOT_KEY}");
    for (host, other, path, app) in [
        (CONSOLE, APPS, "/demo/", "demo"),
        (CONSOLE, APPS, "/loja/", "loja"),
        (APPS, CONSOLE, "/cpanel/", "cpanel"),
        (APPS, CONSOLE, "/api/admin/session", "api"),
        (APPS, CONSOLE, "/metrics", "metrics"),
    ] {
        let headers = [
            ("host", host),
            ("x-forwarded-host", other),
            ("forwarded", &format!("host={other}")),
            ("x-original-host", other),
            ("x-edger-internal", "true"),
            ("authorization", bearer.as_str()),
            ("x-api-key", ROOT_KEY),
        ];
        let reply = fixture.call("GET", path, &headers).await;
        assert_absent(&reply, &format!("worker not found: {app}"), path);
    }
    fixture.assert_no_app_called();
}

// --- the text of the host --------------------------------------------------

/// One value or more for each reason to refuse a host, `{}` being the host.
const UNREADABLE: [(&str, &[&str]); 9] = [
    ("port", &["{}:abc", "{}:+80", "{}:65536", "{}:80:80", ":80"]),
    ("user", &["user@{}", "user:80@{}"]),
    ("path", &["{}/x", "{}?x", "{}#x", "{}\\x"]),
    ("list", &["{},x", "{}, x"]),
    ("space", &["a {}", "a\t{}"]),
    ("percent", &["{}%2e", "%61.{}"]),
    ("label", &[".{}", "a..{}", "{}..", "."]),
    ("name", &["*.{}", "[{}]", "'{}'", "{};x"]),
    (
        "address",
        &["::1", "[::1", "[::1]x", "[::1]:abc", "[10.0.0.7]"],
    ),
];

const ROUTES: [&str; 8] = [
    "/",
    "/demo/",
    "/loja/",
    "/cpanel/",
    "/health",
    "/metrics",
    "/api/admin/session",
    "/no-app/",
];

#[track_caller]
fn assert_invalid(reply: &Reply, what: &str) {
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{what}: {reply:?}");
    assert_eq!(reply.json()["code"], "INVALID_HOST", "{what}: {reply:?}");
    assert!(!reply.body.contains("example"), "{what}: {reply:?}");
}

#[tokio::test]
async fn a_host_that_cannot_be_read_is_refused_on_every_route() {
    let bearer = format!("Bearer {ROOT_KEY}");
    for apps_url in [APPS_URL, ""] {
        let fixture = boot(reserved(CONSOLE, apps_url), write_user_apps);
        for host in [APPS, CONSOLE, "own.example.com"] {
            for (reason, forms) in UNREADABLE {
                for form in forms {
                    let value = form.replace("{}", host);
                    for path in ROUTES {
                        let headers = [
                            ("host", value.as_str()),
                            ("authorization", bearer.as_str()),
                            ("x-edger-internal", "true"),
                        ];
                        let reply = fixture.call("GET", path, &headers).await;
                        assert_invalid(&reply, &format!("{reason} {value:?} {path}"));
                    }
                }
            }
            let long = format!("{}.{host}", "a".repeat(8192));
            assert_invalid(&fixture.get(&long, "/demo/").await, "long");
            // Two fields, the same value included, whatever their order.
            for other in [host, CONSOLE, APPS, "other.example.com", ""] {
                for pair in [[host, other], [other, host]] {
                    let reply = fixture
                        .call("GET", "/demo/", &pair.map(|value| ("host", value)))
                        .await;
                    assert_invalid(&reply, &format!("{pair:?}"));
                }
            }
            let mut bytes = Request::builder()
                .uri("/demo/")
                .body(Body::empty())
                .unwrap();
            let value = [host.as_bytes(), b"\xff"].concat();
            bytes
                .headers_mut()
                .insert("host", HeaderValue::from_bytes(&value).unwrap());
            assert_invalid(&fixture.send(bytes).await, "not ASCII");
        }
        fixture.assert_no_app_called();
    }
}

/// The URI decides, but a `Host` that cannot be read next to it is refused too:
/// a proxy may have chosen by that one.
#[tokio::test]
async fn an_absolute_uri_does_not_excuse_an_unreadable_host() {
    let fixture = separated();
    let uri = format!("http://{APPS}/demo/");
    for host in ["console.example.com:abc", "a b", ".x"] {
        let reply = fixture.call("GET", &uri, &[("host", host)]).await;
        assert_invalid(&reply, host);
    }
    for authority in [format!("{APPS}:99999"), format!("a..{APPS}")] {
        let uri = format!("http://{authority}/demo/");
        assert_invalid(&fixture.call("GET", &uri, &[]).await, &uri);
    }
    let reply = fixture.call("GET", &uri, &[("host", "[::1]:80")]).await;
    assert_app(&reply, "demo@2.0.0", "readable");
}

#[tokio::test]
async fn an_ordinary_host_of_a_cluster_is_read() {
    for apps_url in [APPS_URL, ""] {
        let fixture = boot(reserved(CONSOLE, apps_url), write_user_apps);
        for host in [
            "",
            "localhost",
            "localhost:3000",
            "10.0.0.7",
            "10.0.0.7:3000",
            "10.0.0.7:",
            "[::1]",
            "[::1]:3000",
            "edger",
            "edger.edger.svc",
            "edger.edger.svc.cluster.local.",
            "my_edger.default.svc:80",
        ] {
            assert_app(&fixture.get(host, "/demo/").await, "demo@2.0.0", host);
            for path in ["/health", "/ready", "/api/admin/login-options"] {
                let reply = fixture.get(host, path).await;
                assert_eq!(reply.status, StatusCode::OK, "{host} {path}: {reply:?}");
            }
        }
    }
}

/// The app sees the host that chose it, and so does the check of the origin.
#[tokio::test]
async fn the_host_of_the_uri_is_the_one_every_reader_sees() {
    let fixture = separated();
    let own = fixture
        .call("GET", "http://own.example.com:8080/x", &[("host", APPS)])
        .await;
    assert_app(&own, "own@1.0.0", "own");
    let seen = fixture.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(seen.1, "http://own.example.com:8080/x");

    let bearer = format!("Bearer {ROOT_KEY}");
    for (origin, status) in [(CONSOLE, StatusCode::OK), (APPS, StatusCode::FORBIDDEN)] {
        let headers = [
            ("host", APPS),
            ("origin", &format!("https://{origin}")),
            ("authorization", bearer.as_str()),
        ];
        let uri = format!("https://{CONSOLE}/api/admin/workers/demo/disable?version=1.0.0");
        let reply = fixture.call("POST", &uri, &headers).await;
        assert_eq!(reply.status, status, "{origin}: {reply:?}");
    }
}

// --- what a browser kept from before ----------------------------------------

#[tokio::test]
async fn the_console_host_answers_a_script_that_removes_itself() {
    let fixture = separated();
    let script = |path: &'static str, host: &'static str| {
        let headers = [("host", host), ("service-worker", "script")];
        let fixture = &fixture;
        async move { fixture.call("GET", path, &headers).await }
    };
    let expected = script("/no-app/sw.js", CONSOLE).await;
    assert_eq!(expected.status, StatusCode::OK);
    assert_eq!(expected.headers["cache-control"], "no-store");
    assert_eq!(
        expected.headers["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(expected.headers["service-worker-allowed"], "/");
    assert!(!expected.headers.contains_key("clear-site-data"));
    for part in ["skipWaiting", "registration.unregister", "navigate"] {
        assert!(expected.body.contains(part), "{part}");
    }
    assert!(!expected.body.contains("claim"), "{}", expected.body);
    for path in [
        "/demo/sw.js",
        "/demo@1.0.0/sw.js",
        "/@acme/tool/sw.js",
        "/loja/sw.js",
        "/own/sw.js",
        "/sw.js",
        "/",
        "/api/none",
    ] {
        assert_eq!(script(path, CONSOLE).await, expected, "{path}");
    }
    fixture.assert_no_app_called();

    // The core apps, a request for anything else and the other hosts go on.
    for path in ["/cpanel/sw.js", "/webide/sw.js"] {
        let reply = script(path, CONSOLE).await;
        assert!(reply.body.starts_with("app:"), "{path}: {reply:?}");
    }
    let page = fixture.get(CONSOLE, "/demo/sw.js").await;
    assert_absent(&page, "worker not found: demo", "page");
    let headers = [("host", CONSOLE), ("service-worker", "script")];
    let post = fixture.call("POST", "/demo/sw.js", &headers).await;
    assert_absent(&post, "worker not found: demo", "POST");
    for host in [APPS, "10.0.0.9"] {
        assert_app(&script("/demo/sw.js", host).await, "demo@2.0.0", host);
    }

    let shared = boot(reserved(CONSOLE, ""), write_user_apps);
    let app = shared.call("GET", "/demo/sw.js", &headers).await;
    assert_app(&app, "demo@2.0.0", "without the option");
}

#[tokio::test]
async fn invoke_is_never_a_page_with_the_option() {
    let path = "/api/admin/workers/demo/invoke/x";
    let pages = [
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-dest", "iframe"),
        ("sec-fetch-dest", "frame"),
        ("sec-fetch-dest", "fencedframe"),
        ("sec-fetch-dest", "embed"),
        ("sec-fetch-dest", "object"),
    ];
    let bearer = format!("Bearer {ROOT_KEY}");
    let credential = ("x-edger-control-authorization", bearer.as_str());
    // Without any credential configured, and with one.
    for open in [true, false] {
        let auth = || match open {
            true => ControlAuth::new(Default::default()),
            false => ControlAuth::with_static_key(ROOT_KEY),
        };
        let fixture = boot_with(auth(), reserved(CONSOLE, APPS_URL), write_user_apps);
        for host in [CONSOLE, "10.0.0.9"] {
            for page in pages {
                let headers = [("host", host), credential, page];
                let reply = fixture.call("GET", path, &headers).await;
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{page:?}: {reply:?}");
                assert_eq!(reply.json()["code"], "FORBIDDEN", "{page:?}");
            }
        }
        fixture.assert_no_app_called();
        for call in [("sec-fetch-dest", "empty"), ("sec-fetch-mode", "cors")] {
            let headers = [("host", CONSOLE), credential, call];
            let reply = fixture.call("GET", path, &headers).await;
            assert_app(&reply, "demo@2.0.0", "call");
        }
        // Over plain HTTP the browser does not say that it opens a page.
        let headers = [("host", CONSOLE), credential];
        let reply = fixture.call("GET", path, &headers).await;
        assert_app(&reply, "demo@2.0.0", "unknown");
        assert_eq!(reply.headers["content-security-policy"], "sandbox");

        let shared = boot_with(auth(), reserved(CONSOLE, ""), write_user_apps);
        let headers = [("host", CONSOLE), credential, pages[0]];
        let reply = shared.call("GET", path, &headers).await;
        assert_app(&reply, "demo@2.0.0", "off");
        assert!(!reply.headers.contains_key("content-security-policy"));
    }
}

// --- E6: the apps still share an origin ------------------------------------

#[tokio::test]
async fn the_apps_follow_the_rules_of_a_shared_address_there() {
    let fixture = separated();
    let shared = fixture.get(APPS, "/demo/x?y=1").await;
    assert_app(&shared, "demo@2.0.0", "shared");
    let own = fixture.get("own.example.com", "/x").await;
    for header in ["clear-site-data", "service-worker-allowed"] {
        assert!(!shared.headers.contains_key(header), "{header}");
        assert!(own.headers.contains_key(header), "{header}");
    }
    // Relative, as on every route by name; on its own host it is absolute.
    assert_eq!(
        *fixture.seen.lock().unwrap(),
        [
            ("demo@2.0.0".to_string(), "/x?y=1".to_string()),
            (
                "own@1.0.0".to_string(),
                "http://own.example.com/x".to_string()
            ),
        ]
    );

    let script = [("host", APPS), ("service-worker", "script")];
    let inside = fixture.call("GET", "/demo/sw.js", &script).await;
    assert_app(&inside, "demo@2.0.0", "inside");
    for path in ["//demo/sw.js", "/"] {
        let wide = fixture.call("GET", path, &script).await;
        assert_eq!(wide.status, StatusCode::FORBIDDEN, "{path}: {wide:?}");
        assert_eq!(wide.json()["code"], "SERVICE_WORKER_SCOPE", "{path}");
    }
}

// --- the real binary -------------------------------------------------------

struct Edger {
    child: Child,
    port: u16,
    log: PathBuf,
    _held: Port,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    fn launch(dir: &Path, name: &str, env: &[(&str, &str)]) -> Self {
        let held = Port::free();
        let port = held.number();
        let log = dir.join(format!("{name}.log"));
        let output = fs::File::create(&log).unwrap();
        for name in ["workers", "core", "home"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("RUNTIME_WORKER_DIRS", dir.join("workers"))
            .env("EDGER_CORE_WORKER_DIR", dir.join("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.join("overlay"))
            .env("EDGER_API_KEYS_DB", dir.join("api-keys.db"))
            .env("ROOT_API_KEY", ROOT_KEY)
            .envs(env.iter().copied())
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            child,
            port,
            log,
            _held: held,
        }
    }

    fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.log).unwrap()).into_owned()
    }

    /// The whole answer to a request written as it is.
    fn raw(&self, request: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))?;
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.write_all(request.as_bytes())?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(String::from_utf8_lossy(&response).into_owned())
    }

    fn get(&self, host: &str, path: &str) -> std::io::Result<String> {
        self.raw(&format!(
            "GET {path} HTTP/1.1\r\nhost: {host}\r\nauthorization: Bearer {ROOT_KEY}\r\nconnection: close\r\n\r\n"
        ))
    }

    #[track_caller]
    fn wait(&mut self, what: &str, mut reached: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !reached(self) {
            assert!(Instant::now() < deadline, "{what}: {}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[track_caller]
    fn wait_ready(&mut self) {
        self.wait("not ready", |edger| {
            let ended = edger.child.try_wait().unwrap().map(|end| end.to_string());
            let listening = edger_port::boot(ended, &edger.log()) == Boot::Listening;
            listening
                && edger
                    .get("10.0.0.9", "/ready")
                    .is_ok_and(|text| text.starts_with("HTTP/1.1 200"))
        });
    }
}

#[test]
fn the_binary_does_not_boot_with_an_invalid_address() {
    let cases = [
        (CONSOLE, "https://apps.example.com/x", "a path"),
        (
            CONSOLE,
            "https://console.example.com",
            "EDGER_RESERVED_HOSTS",
        ),
        ("", "https://apps.example.com", "EDGER_RESERVED_HOSTS"),
    ];
    for (console, value, reason) in cases {
        let dir = tempfile::tempdir().unwrap();
        let env = [("EDGER_RESERVED_HOSTS", console), ("EDGER_APPS_URL", value)];
        let mut edger = Edger::launch(dir.path(), "edger", &env);
        let mut ended: Option<ExitStatus> = None;
        edger.wait("still up", |edger| {
            ended = edger.child.try_wait().unwrap();
            ended.is_some()
        });
        assert!(!ended.unwrap().success(), "{value}");
        let log = edger.log();
        let line = log.lines().find(|line| line.contains("EDGER_APPS_URL"));
        assert!(line.is_some_and(|line| line.contains(reason)), "{log}");
        assert!(line.is_some_and(|line| line.contains(value)), "{log}");
    }
}

/// The instance that takes over loads the whole index again: the addresses
/// stay, and an app that came meanwhile does not get the one of the apps.
#[test]
fn the_addresses_stay_when_a_standby_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let page = |name: &str, extra: &str| {
        let app = dir.path().join("workers").join(name);
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("index.html"), format!("<p>{name}-page</p>")).unwrap();
        let text = format!(
            "name: {name}\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: static-spa\n{extra}"
        );
        fs::write(app.join("manifest.yaml"), text).unwrap();
    };
    page("demo", "");
    let env = [
        ("EDGER_RESERVED_HOSTS", CONSOLE),
        ("EDGER_APPS_URL", APPS_URL),
    ];
    let check = |edger: &Edger| {
        let get = |host: &str, path: &str| edger.get(host, path).unwrap();
        assert!(get(APPS, "/demo/").contains("demo-page"));
        for (host, path) in [(CONSOLE, "/demo/"), (APPS, "/health"), (APPS, "/")] {
            let reply = get(host, path);
            assert!(reply.starts_with("HTTP/1.1 404"), "{host}{path}: {reply}");
        }
        assert!(get(CONSOLE, "/api/admin/session").contains(&format!("\"appsUrl\":\"{APPS_URL}\"")));
        // As a client writes it to a proxy, and HTTP/1.0 without a host.
        let absolute = edger
            .raw(&format!(
                "GET http://{APPS}/health HTTP/1.1\r\nhost: {CONSOLE}\r\nconnection: close\r\n\r\n"
            ))
            .unwrap();
        assert!(absolute.starts_with("HTTP/1.1 404"), "{absolute}");
        let no_host = edger.raw("GET /demo/ HTTP/1.0\r\n\r\n").unwrap();
        assert!(no_host.contains("demo-page"), "{no_host}");
    };
    let mut first = Edger::launch(dir.path(), "first", &env);
    first.wait_ready();
    check(&first);
    let mut second = Edger::launch(dir.path(), "second", &env);
    second.wait_ready();
    check(&second);

    page("taker", "hosts: [apps.example.com, free.example.com]\n");
    drop(first);
    second.wait("not the leader", |edger| {
        edger
            .get(CONSOLE, "/metrics")
            .is_ok_and(|text| text.contains("\nedger_leader 1\n"))
    });
    check(&second);
    let free = second.get("free.example.com", "/").unwrap();
    assert!(free.contains("taker-page"), "{free}");
}

/// The server reads the bytes of the network, so the values that only those
/// can bring are here. Many of them leave one line in the log.
#[test]
fn the_binary_refuses_unreadable_hosts_and_does_not_fill_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut edger = Edger::launch(dir.path(), "edger", &[]);
    edger.wait_ready();
    let request = |host: &str| format!("GET /health HTTP/1.1\r\n{host}connection: close\r\n\r\n");
    let long = format!("host: {}\r\n", "a".repeat(8192));
    for host in [
        "host: edger.example.com:abc\r\n",
        "host: edger.example.com%0d%0ax\r\n",
        "host: \u{e9}dger.example.com\r\n",
        "host: a.example.com\r\nhost: b.example.com\r\n",
        long.as_str(),
    ] {
        for _ in 0..40 {
            let reply = edger.raw(&request(host)).unwrap();
            assert!(reply.starts_with("HTTP/1.1 400"), "{host}: {reply}");
            assert!(reply.contains("INVALID_HOST"), "{host}: {reply}");
            assert!(reply.len() < 1024, "{host}: {reply}");
        }
    }
    for host in [
        "",
        "host:\r\n",
        "host: [::1]:3000\r\n",
        "host: 10.0.0.7:3000\r\n",
    ] {
        let version = if host.is_empty() { "1.0" } else { "1.1" };
        let reply = edger
            .raw(&request(host).replace("HTTP/1.1", &format!("HTTP/{version}")))
            .unwrap();
        assert!(reply.contains(" 200 OK"), "{host:?}: {reply}");
    }
    edger.wait("no line", |edger| edger.log().contains("INVALID_HOST"));
    let log = edger.log();
    let lines = log
        .lines()
        .filter(|line| line.contains("Host cannot be read"));
    assert_eq!(lines.count(), 1, "{log}");
    assert!(log.contains("edger.example.com:abc"), "{log}");
}
