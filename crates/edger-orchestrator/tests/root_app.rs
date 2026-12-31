//! EDG-220: an app with `base: /` answers what answered "no such app".
//!
//! The router is the production one over the production load. Every path of
//! the table runs twice: with the app of the root installed, and without it,
//! where every answer is the one of today. What another app or EdgeR answers
//! does not change with the root app; what answered "no such app" goes to it
//! with the path exactly as it arrived.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, ManifestIndex, OrchestratorState,
    ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::Value;
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const SHARED: &str = "shared.example.com";
const CONSOLE: &str = "console.example.com";
const APPS: &str = "apps.example.com";
const APPS_URL: &str = "https://apps.example.com";
const OWN: &str = "own.example.com";

// --- fixture ---------------------------------------------------------------

/// `(worker, uri, method, body)` of every request that reached an app.
type Seen = Arc<Mutex<Vec<(String, String, String, String)>>>;

struct Factory(Seen);

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Answers {
            label: format!("{}@{}", worker.name, worker.version),
            seen: self.0.clone(),
        })
    }
}

/// An app that answers with its name and records what it received.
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
        let body = req
            .body
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .push((self.label.clone(), req.uri, req.method, body));
        Ok(SerializedResponse {
            status: 200,
            headers: Vec::new(),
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
        unreachable!("the pool serves the static app itself")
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
    seen: Seen,
    _root: tempfile::TempDir,
}

fn write_app(root: &Path, name: &str, version: &str, extra: &str) {
    let dir = root.join(format!("{}@{version}", name.replace('/', "-")));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
    fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
}

/// The static variant of the app of the root: a real page on disk.
fn write_spa(root: &Path, name: &str, version: &str, extra: &str) {
    let dir = root.join(format!("{name}@{version}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!(
            "name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.html\nkind: spa\n{extra}"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("index.html"),
        "<html><head></head><body>spa-home</body></html>",
    )
    .unwrap();
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}")
}

/// Every app of the table, the root app included.
fn write_user_apps(root: &Path) {
    write_app(root, "demo", "1.0.0", "");
    write_app(root, "demo", "2.0.0", "");
    write_app(root, "store", "1.0.0", "base: /loja\n");
    write_app(root, "own", "1.0.0", "hosts: [own.example.com]\n");
    write_app(root, "home", "1.0.0", "base: /\n");
}

/// The same volume without the app of the root.
fn write_user_apps_without_root(root: &Path) {
    write_app(root, "demo", "1.0.0", "");
    write_app(root, "demo", "2.0.0", "");
    write_app(root, "store", "1.0.0", "base: /loja\n");
    write_app(root, "own", "1.0.0", "hosts: [own.example.com]\n");
}

fn boot(hosts: ReservedHosts, write: impl FnOnce(&Path)) -> Fixture {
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
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    });
    Fixture {
        app,
        seen,
        _root: root,
    }
}

/// The shared address: one host, no option, the whole table on it.
fn shared(write: impl FnOnce(&Path)) -> Fixture {
    boot(ReservedHosts::default(), write)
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
        let peer: SocketAddr = "10.0.0.1:54321".parse().unwrap();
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

    async fn call(&self, method: &str, host: &str, uri: &str, body: &str) -> Reply {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host)
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(request).await
    }

    async fn get(&self, host: &str, path: &str) -> Reply {
        self.call("GET", host, path, "").await
    }

    /// The last app that answered, and what it received.
    #[track_caller]
    fn take_seen(&self) -> (String, String, String, String) {
        self.seen
            .lock()
            .unwrap()
            .drain(..)
            .next()
            .expect("no app was called")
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

// --- the table -------------------------------------------------------------

/// What answers each path with the root app (`Some`) or with its absence.
struct Row {
    path: &'static str,
    /// `None` when the root app does not answer and the path stays absent.
    with_root: Option<(&'static str, &'static str)>,
    without_root: Option<(&'static str, &'static str)>,
    /// The message inside the absence that stands without the root app.
    absent: &'static str,
}

/// The path the app receives is the one that arrived. The `//` row enters the
/// homepage route and arrives as `/`, as it does today.
const TABLE: &[Row] = &[
    // What answers "no such app" today goes to the root app.
    Row {
        path: "/nope",
        with_root: Some(("home@1.0.0", "/nope")),
        without_root: None,
        absent: "worker not found: nope",
    },
    Row {
        path: "/own/",
        with_root: Some(("home@1.0.0", "/own/")),
        without_root: None,
        absent: "worker not found: own",
    },
    Row {
        path: "/demo@9.9.9/x",
        with_root: Some(("home@1.0.0", "/demo@9.9.9/x")),
        without_root: None,
        absent: "version 9.9.9 not available",
    },
    // A file of a page for a dense screen reads as a version of an app.
    Row {
        path: "/nope@2x.png",
        with_root: Some(("home@1.0.0", "/nope@2x.png")),
        without_root: None,
        absent: "worker not found: nope",
    },
    Row {
        path: "/./x",
        with_root: Some(("home@1.0.0", "/./x")),
        without_root: None,
        absent: "worker not found: .",
    },
    Row {
        path: "/a//b",
        with_root: Some(("home@1.0.0", "/a//b")),
        without_root: None,
        absent: "worker not found: a",
    },
    Row {
        path: "/nope/deep/x",
        with_root: Some(("home@1.0.0", "/nope/deep/x")),
        without_root: None,
        absent: "worker not found: nope",
    },
    Row {
        path: "//",
        with_root: Some(("home@1.0.0", "/")),
        without_root: None,
        absent: "no homepage configured",
    },
    // What another app answers does not change.
    Row {
        path: "/demo/",
        with_root: Some(("demo@2.0.0", "/")),
        without_root: Some(("demo@2.0.0", "/")),
        absent: "",
    },
    Row {
        path: "/demo/x",
        with_root: Some(("demo@2.0.0", "/x")),
        without_root: Some(("demo@2.0.0", "/x")),
        absent: "",
    },
    Row {
        path: "/demo@1.0.0/x",
        with_root: Some(("demo@1.0.0", "/x")),
        without_root: Some(("demo@1.0.0", "/x")),
        absent: "",
    },
    Row {
        path: "/store/",
        with_root: Some(("store@1.0.0", "/")),
        without_root: Some(("store@1.0.0", "/")),
        absent: "",
    },
    Row {
        path: "/loja/x",
        with_root: Some(("store@1.0.0", "/x")),
        without_root: Some(("store@1.0.0", "/x")),
        absent: "",
    },
    // What EdgeR answers does not change, in every spelling (EDG-103).
    Row {
        path: "/cpanel",
        with_root: Some(("cpanel@1.0.0", "/")),
        without_root: Some(("cpanel@1.0.0", "/")),
        absent: "",
    },
    Row {
        path: "/cpanel/x",
        with_root: Some(("cpanel@1.0.0", "/x")),
        without_root: Some(("cpanel@1.0.0", "/x")),
        absent: "",
    },
    Row {
        path: "//cpanel/",
        with_root: Some(("cpanel@1.0.0", "/")),
        without_root: Some(("cpanel@1.0.0", "/")),
        absent: "",
    },
    Row {
        path: "/cpanel/../x",
        with_root: Some(("cpanel@1.0.0", "/../x")),
        without_root: Some(("cpanel@1.0.0", "/../x")),
        absent: "",
    },
    Row {
        path: "/cpanel@1.0.0/",
        with_root: Some(("cpanel@1.0.0", "/")),
        without_root: Some(("cpanel@1.0.0", "/")),
        absent: "",
    },
    Row {
        path: "/webide/assets/app.js",
        with_root: Some(("webide@1.0.0", "/assets/app.js")),
        without_root: Some(("webide@1.0.0", "/assets/app.js")),
        absent: "",
    },
];

/// The EDG-103 spellings that answer "no such app" of a name that is not of
/// EdgeR only after a resolution nobody has agreed on: they never reach the
/// app of the root, so the answer is the absence on both volumes.
const REFUSED_WITHOUT_A_ROOT: &[&str] = &["/./cpanel/", "/%2e/cpanel/", "/foo/../cpanel/"];

#[tokio::test]
async fn every_path_of_the_table_answers_the_same_with_and_without_the_root_app() {
    let with_root = shared(write_user_apps);
    let without_root = shared(write_user_apps_without_root);
    for row in TABLE {
        let with = format!("{} with the root app", row.path);
        let reply = with_root.get(SHARED, row.path).await;
        match row.with_root {
            Some((app, uri)) => {
                assert_app(&reply, app, &with);
                let seen = with_root.take_seen();
                assert_eq!(seen.0, app, "{with}");
                assert_eq!(seen.1, uri, "the path {app} received for {}", row.path);
                assert_eq!(seen.2, "GET", "{with}");
            }
            None => assert_absent(&reply, row.absent, &with),
        }
        // Without the root app the answer is the one of today.
        let without = format!("{} without the root app", row.path);
        let reply = without_root.get(SHARED, row.path).await;
        match row.without_root {
            Some((app, uri)) => {
                assert_app(&reply, app, &without);
                let seen = without_root.take_seen();
                assert_eq!(seen.0, app, "{without}");
                assert_eq!(seen.1, uri, "the path {app} received for {}", row.path);
            }
            None => assert_absent(&reply, row.absent, &without),
        }
    }
    // The spellings of a core app that resolve differently on who reads them
    // are not taken by the root app: the absence of today stands, and no app
    // is called for them.
    for path in REFUSED_WITHOUT_A_ROOT {
        let reply = with_root.get(SHARED, path).await;
        assert_absent(&reply, "not found", path);
        with_root.assert_no_app_called();
        assert_eq!(reply, without_root.get(SHARED, path).await, "{path}");
    }
}

/// `/@alice` alone is a scope without a name, so it can name no app: the root
/// app takes it, and without one the error of today stands.
#[tokio::test]
async fn a_scope_without_a_name_goes_to_the_root_app() {
    let with_root = shared(write_user_apps);
    let without_root = shared(write_user_apps_without_root);
    for path in ["/@alice", "/@alice/"] {
        let reply = with_root.get(SHARED, path).await;
        assert_app(&reply, "home@1.0.0", path);
        assert_eq!(with_root.take_seen().1, path);
        let reply = without_root.get(SHARED, path).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        without_root.assert_no_app_called();
    }
}

/// The fixed routes of EdgeR and the control plane never reach the router, so
/// the root app changes nothing on them, whatever the spelling.
#[tokio::test]
async fn the_paths_of_edge_r_never_reach_the_root_app() {
    let with_root = shared(write_user_apps);
    let without_root = shared(write_user_apps_without_root);
    with_root.assert_no_app_called();
    for path in [
        "/",
        "/health",
        "/healthz",
        "/livez",
        "/ready",
        "/readyz",
        "/metrics",
        "/api/admin/workers",
        "/api/none",
        "/.well-known/x",
    ] {
        let reply = with_root.get(SHARED, path).await;
        assert_eq!(
            reply,
            without_root.get(SHARED, path).await,
            "{path}: the root app changed an answer of EdgeR"
        );
    }
    with_root.assert_no_app_called();
}

// --- the path as it arrived ------------------------------------------------

#[tokio::test]
async fn the_root_app_receives_the_query_and_the_body() {
    let fixture = shared(write_user_apps);
    let reply = fixture.get(SHARED, "/nope?q=1&r=2").await;
    assert_app(&reply, "home@1.0.0", "/nope?q=1&r=2");
    let seen = fixture.take_seen();
    assert_eq!(seen.1, "/nope?q=1&r=2", "the query was not kept");

    let reply = fixture.call("POST", SHARED, "/nope", "payload").await;
    assert_app(&reply, "home@1.0.0", "POST /nope");
    let seen = fixture.take_seen();
    assert_eq!(seen.1, "/nope", "the path POST received");
    assert_eq!(seen.2, "POST");
    assert_eq!(seen.3, "payload", "the body was not kept");
}

#[tokio::test]
async fn the_static_root_app_keeps_its_base_href() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    fs::create_dir(&user).unwrap();
    write_spa(&user, "home", "1.0.0", "base: /\n");
    let index: ManifestIndex = load_manifests_at_boot(
        &[],
        None,
        &[user],
        ReservedHosts::parse("console.example.com").unwrap(),
    )
    .unwrap();
    let seen = Seen::default();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory(seen)));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    });
    let request = Request::builder()
        .uri("/deep/path")
        .header("host", "edger.internal")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.into()).unwrap();
    // The page is the one of the root app, and a `<base href="/">` keeps the
    // relative addresses of a site at the root working.
    assert!(body.contains("spa-home"), "{body}");
    assert!(body.contains(r#"<base href="/" />"#), "{body}");
}

// --- indistinguishable, surfaces, owned hosts ------------------------------

#[tokio::test]
async fn a_hidden_app_and_a_name_of_no_app_answer_alike() {
    let fixture = shared(write_user_apps);
    // With the root app both are the root app, byte for byte.
    assert_eq!(
        fixture.get(SHARED, "/own/").await,
        fixture.get(SHARED, "/nope").await
    );
    // Without the root app both keep answering the absence, the same shape.
    let plain = shared(write_user_apps_without_root);
    for path in ["/own/", "/nope"] {
        assert_absent(&plain.get(SHARED, path).await, "not found", path);
    }
}

#[tokio::test]
async fn the_console_host_answers_the_root_app_away() {
    let hosts = ReservedHosts::parse(CONSOLE)
        .unwrap()
        .with_apps_url(APPS_URL)
        .unwrap();
    let with_root = boot(hosts.clone(), write_user_apps);
    let without_root = boot(hosts, write_user_apps_without_root);
    // The host of the console answers no user app: the path of a name of no
    // app stays the absence of today and no app is called for it. The app is
    // not even looked up there, so the pin says only "worker not found"
    // (EDG-118: the host does not tell the app exists).
    for (path, message) in [
        ("/nope", "worker not found: nope"),
        ("/own/", "worker not found: own"),
        ("/demo@9.9.9/x", "worker not found: demo"),
        ("//", "no homepage configured"),
    ] {
        let reply = with_root.get(CONSOLE, path).await;
        assert_absent(&reply, message, path);
        with_root.assert_no_app_called();
        assert_eq!(
            reply,
            without_root.get(CONSOLE, path).await,
            "{path}: the root app changed an answer of the console host"
        );
    }
    // The host of the apps takes them: the same paths go to the root app.
    for path in ["/nope", "/own/", "/demo@9.9.9/x", "//"] {
        let reply = with_root.get(APPS, path).await;
        assert_app(&reply, "home@1.0.0", path);
        with_root.take_seen();
    }
}

#[tokio::test]
async fn an_owned_host_is_whole_the_app_that_owns_it() {
    let fixture = shared(write_user_apps);
    // The whole domain of the owner answers the owner, even under paths a
    // root app would take on an owner-less host (EDG-33: the real origin
    // rides to the app).
    let reply = fixture.get(OWN, "/nope/deep").await;
    assert_app(&reply, "own@1.0.0", "own.example.com/nope/deep");
    let seen = fixture.take_seen();
    assert_eq!(seen.1, format!("http://{OWN}/nope/deep"), "{seen:?}");
    // `/` of the owner is the owner too, never the root app.
    let reply = fixture.get(OWN, "/").await;
    assert_app(&reply, "own@1.0.0", "own.example.com/");
    let seen = fixture.take_seen();
    assert_eq!(seen.0, "own@1.0.0", "the root app answered the owner");
}

#[tokio::test]
async fn a_root_app_of_another_namespace_or_visibility_answers_the_absence() {
    // An internal root app does not answer the data plane: the absence the
    // route carries is what the visitor sees, the same shape as no root app.
    let fixture = boot(ReservedHosts::default(), |root| {
        write_app(root, "demo", "1.0.0", "");
        write_app(root, "home", "1.0.0", "base: /\nvisibility: internal\n");
    });
    let reply = fixture.get(SHARED, "/nope").await;
    assert_absent(&reply, "worker not found: nope", "internal root app");
    fixture.assert_no_app_called();
}

/// The request of the cron: the path of the app, the internal mark and the
/// Bearer of the root. Of an app that was removed it fails, as without a root.
#[tokio::test]
async fn the_cron_of_a_removed_app_never_runs_in_the_root_app() {
    let fixture = boot(ReservedHosts::default(), |root| {
        write_app(root, "home", "1.0.0", "base: /\n");
    });
    for path in ["/demo/tick", "/demo@1.0.0/tick", "/@alice"] {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("x-edger-internal", "true")
            .header("authorization", "Bearer test-root")
            .body(Body::empty())
            .unwrap();
        let reply = fixture.send(request).await;
        assert!(reply.status.is_client_error(), "{path}: {reply:?}");
        fixture.assert_no_app_called();
    }
}

#[tokio::test]
async fn a_path_that_only_looks_like_one_of_edge_r_goes_to_the_root_app() {
    let fixture = boot(
        ReservedHosts::parse(CONSOLE)
            .unwrap()
            .with_apps_url(APPS_URL)
            .unwrap(),
        write_user_apps,
    );
    for host in [SHARED, APPS] {
        for path in [
            "/apis",
            "/healthy",
            "/docs/api",
            "/a/../b",
            "/style.css",
            "/scenes/x.webp",
        ] {
            let reply = fixture.get(host, path).await;
            assert_eq!(reply.status, StatusCode::OK, "{host}{path}: {reply:?}");
            assert_eq!(fixture.take_seen().0, "home@1.0.0", "{host}{path}");
        }
    }
}

#[tokio::test]
async fn no_edge_r_spelling_reaches_the_root_app_on_any_surface_or_method() {
    let hosts = ReservedHosts::parse(CONSOLE)
        .unwrap()
        .with_apps_url(APPS_URL)
        .unwrap();
    let fixture = boot(hosts, write_user_apps);
    let spellings = [
        "/cpanel",
        "/cpanel/",
        "//cpanel/",
        "/cpanel//x",
        "/cpanel/../x",
        "/cpanel@1.0.0/",
        "/./cpanel/",
        "/%2e/cpanel/",
        "/%63panel",
        "/%2563panel",
        "/x%2f..%2fcpanel",
        "/x/%2e%2e/cpanel",
        "/foo/../cpanel/",
        "/webide/assets/app.js",
        "/api",
        "/api/admin/workers",
        "/health",
        "/healthz",
        "/livez",
        "/ready",
        "/readyz",
        "/metrics",
        "/metrics/stats",
        "/.well-known/x",
        "/%2ewell-known/x",
    ];
    for host in [SHARED, CONSOLE, APPS] {
        for method in ["GET", "POST", "OPTIONS", "HEAD"] {
            for path in spellings {
                let reply = fixture.call(method, host, path, "").await;
                let seen = fixture.seen.lock().unwrap().drain(..).collect::<Vec<_>>();
                assert!(
                    !seen.iter().any(|(app, _, _, _)| app == "home@1.0.0"),
                    "{method} {host}{path}: root app answered {seen:?} ({})",
                    reply.status
                );
            }
        }
    }
}
