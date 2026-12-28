//! EDG-103: hosts reserved by the operator (`EDGER_RESERVED_HOSTS`).
//!
//! No app may own a reserved host. The routes that can still refuse answer
//! `403 HOST_RESERVED` before writing anything; a manifest that is already on
//! disk is indexed without the host, so a request to it is served as on any
//! host without an owner (the control plane answers, the app sees nothing).

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ApiKeyService, ConsoleAuthService, ControlAuth,
    OrchestratorState, ReservedHosts, ServerState,
};
use edger_port::{Boot, Port};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const CONSOLE: &str = "console.example";

// --- fixture ---------------------------------------------------------------

type Seen = Arc<Mutex<Vec<String>>>;

/// Every worker answers its own name and records what it received.
struct RecordingFactory {
    seen: Seen,
}

impl IsolateFactory for RecordingFactory {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(RecordingIsolate {
            label: format!("{}@{}", worker_ref.name, worker_ref.version),
            unhealthy: worker_ref.dir.join("unhealthy.txt").exists(),
            seen: self.seen.clone(),
        })
    }
}

struct RecordingIsolate {
    label: String,
    unhealthy: bool,
    seen: Seen,
}

#[async_trait::async_trait]
impl Isolate for RecordingIsolate {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.seen.lock().unwrap().push(format!(
            "{} {} {} {:?} {:?}",
            self.label, req.method, req.uri, req.headers, req.body
        ));
        Ok(SerializedResponse {
            status: if self.unhealthy { 503 } else { 200 },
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
        path: &str,
        _base_href: Option<&str>,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let req = SerializedRequest {
            method: "GET".into(),
            uri: path.into(),
            headers: Vec::new(),
            body: None,
            request_id: "spa".into(),
            base_href: None,
        };
        self.execute_fetch(req, config).await
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

struct Fixture {
    app: Router,
    seen: Seen,
}

/// The production load (`load_manifests_at_boot`, as in
/// `bin/edger.rs`) over `root`, with a real console login.
fn boot(root: &Path, reserved: &str) -> Fixture {
    boot_with_core(&[], None, root, reserved)
}

fn boot_with_core(
    bundled: &[PathBuf],
    overlay: Option<&PathBuf>,
    root: &Path,
    reserved: &str,
) -> Fixture {
    let seen = Seen::default();
    let pool = WorkerPool::with_factory(
        PoolConfig::default(),
        Arc::new(RecordingFactory { seen: seen.clone() }),
    );
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(PASSWORD)).unwrap();
    let index = load_manifests_at_boot(
        bundled,
        overlay,
        &[root.to_path_buf()],
        ReservedHosts::parse(reserved).unwrap(),
    )
    .unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(console),
    });
    Fixture { app, seen }
}

fn manifest(name: &str, version: &str, hosts: &[&str], extra: &str) -> String {
    let mut text =
        format!("name: {name}\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}");
    if !hosts.is_empty() {
        text.push_str(&format!(
            "hosts: {}\n",
            serde_json::to_string(hosts).unwrap()
        ));
    }
    text
}

fn write_app(root: &Path, name: &str, version: &str, hosts: &[&str], extra: &str) -> PathBuf {
    let dir = root.join(format!("{name}@{version}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        manifest(name, version, hosts, extra),
    )
    .unwrap();
    fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
    dir
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    for (name, contents) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    cursor.into_inner()
}

fn app_zip(name: &str, version: &str, hosts: &[&str], extra: &str) -> Vec<u8> {
    zip_package(&[
        ("manifest.yaml", &manifest(name, version, hosts, extra)),
        ("index.ts", "export default () => new Response();"),
    ])
}

/// Every file and directory under `root`, with contents.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                pending.push(path);
            } else {
                found.insert(path.clone(), Some(fs::read(&path).unwrap()));
            }
        }
    }
    found
}

async fn send(app: &Router, mut request: Request<Body>) -> (StatusCode, String) {
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((
            Ipv4Addr::new(10, 0, 0, 1),
            54321,
        ))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn get(app: &Router, host: &str, path: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .uri(path)
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    send(app, request).await
}

async fn admin_post(
    app: &Router,
    key: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {key}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let (status, text) = send(app, request.body(Body::from(body)).unwrap()).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn install(app: &Router, key: &str, query: &str, zip: Vec<u8>) -> (StatusCode, Value) {
    admin_post(
        app,
        key,
        &format!("/api/admin/workers/install{query}"),
        &[("content-type", "application/zip")],
        zip,
    )
    .await
}

async fn upload(app: &Router, key: &str, target: &str, zip: Vec<u8>) -> (StatusCode, Value) {
    admin_post(
        app,
        key,
        &format!("/api/admin/workers/{target}"),
        &[("content-type", "application/zip")],
        zip,
    )
    .await
}

async fn scoped_key(app: &Router, permissions: &[&str]) -> String {
    let (status, created) = admin_post(
        app,
        ROOT_KEY,
        "/api/admin/keys",
        &[("content-type", "application/json")],
        json!({ "name": "scoped", "permissions": permissions })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["rawKey"].as_str().unwrap().to_string()
}

async fn worker_versions(app: &Router) -> Vec<String> {
    let request = Request::builder()
        .uri("/api/admin/workers")
        .header("authorization", format!("Bearer {ROOT_KEY}"))
        .body(Body::empty())
        .unwrap();
    let (status, text) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    let mut versions = body["workers"]
        .as_array()
        .unwrap_or_else(|| body.as_array().expect("worker list"))
        .iter()
        .map(|worker| {
            format!(
                "{}@{}",
                worker["name"].as_str().unwrap(),
                worker["version"].as_str().unwrap()
            )
        })
        .collect::<Vec<_>>();
    versions.sort();
    versions
}

/// The control plane, and not an app, answers on `host`.
async fn assert_control_plane(fixture: &Fixture, host: &str) {
    let before = fixture.seen.lock().unwrap().len();
    let (status, text) = get(&fixture.app, host, "/api/admin/login-options").await;
    assert_eq!(status, StatusCode::OK, "{host}: {text}");
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    assert_eq!(body["passwordEnabled"], true, "{host}: {text}");
    assert_eq!(fixture.seen.lock().unwrap().len(), before, "{host}");
}

async fn assert_app(fixture: &Fixture, host: &str, label: &str) {
    let (status, text) = get(&fixture.app, host, "/api/admin/login-options").await;
    assert_eq!(status, StatusCode::OK, "{host}: {text}");
    assert_eq!(text, format!("app:{label}"), "{host}");
}

fn assert_reserved(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "HOST_RESERVED", "{body}");
    assert!(body.to_string().contains(CONSOLE), "{body}");
}

// --- E1, E2: the variable --------------------------------------------------

#[tokio::test]
async fn an_empty_list_keeps_the_previous_behavior() {
    for reserved in ["", " , ,"] {
        let root = tempfile::tempdir().unwrap();
        write_app(root.path(), "site", "1.0.0", &[CONSOLE], "");
        let fixture = boot(root.path(), reserved);
        assert_app(&fixture, CONSOLE, "site@1.0.0").await;
        let zip = app_zip("site", "2.0.0", &[CONSOLE], "");
        let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

#[test]
fn an_invalid_item_is_an_error_that_names_the_variable_and_the_item() {
    for item in [
        "https://console.example",
        "console.example/path",
        "*.example",
        "con sole.example",
        "user@console.example",
        "console.example:443:443",
        "[::1]",
        "b\u{fc}cher.example",
        "console.example;admin.example",
        "'console.example'",
        "console.example?x",
        ".console.example",
        "console..example",
        ".",
        "%63onsole.example",
    ] {
        let error = ReservedHosts::parse(&format!("ok.example,{item}"))
            .expect_err(item)
            .to_string();
        assert!(error.contains("EDGER_RESERVED_HOSTS"), "{error}");
        assert!(error.contains(item), "{error}");
        assert!(!error.contains("ok.example"), "{error}");
    }
}

/// Port, trailing dot, case, digits, `-` and `_` stay accepted.
#[tokio::test]
async fn every_plain_host_form_is_accepted() {
    let root = tempfile::tempdir().unwrap();
    let hosts = ["a-1.example", "b_2.example", "localhost", "10.0.0.7"];
    for (index, host) in hosts.iter().enumerate() {
        write_app(root.path(), &format!("app{index}"), "1.0.0", &[host], "");
    }
    let fixture = boot(
        root.path(),
        " A-1.Example.:443 ,b_2.example.,LOCALHOST:80,10.0.0.7",
    );
    for host in hosts {
        assert_control_plane(&fixture, host).await;
    }
}

// --- E3: install -----------------------------------------------------------

async fn assert_install_refused(key_is_root: bool, staged: bool) {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "other", "1.0.0", &[], "");
    let fixture = boot(root.path(), CONSOLE);
    let key = if key_is_root {
        ROOT_KEY.to_string()
    } else {
        scoped_key(&fixture.app, &["workers:install", "workers:promote"]).await
    };
    let query = if staged { "?staged=true" } else { "" };
    let before = tree(root.path());

    let zip = app_zip("site", "1.0.0", &["free.example", CONSOLE], "");
    let (status, body) = install(&fixture.app, &key, query, zip).await;
    assert_reserved(status, &body);
    assert_eq!(tree(root.path()), before, "nothing may reach the root");
    assert_eq!(worker_versions(&fixture.app).await, ["other@1.0.0"]);
    let (status, _) = get(&fixture.app, "free.example", "/site/").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Control: the same version without the reserved host goes in, so the
    // refusal left no slot behind either.
    let zip = app_zip("site", "1.0.0", &["free.example"], "");
    let (status, body) = install(&fixture.app, &key, query, zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn install_with_a_scoped_key_is_refused_before_any_write() {
    assert_install_refused(false, false).await;
}

#[tokio::test]
async fn install_with_the_root_key_is_refused_before_any_write() {
    assert_install_refused(true, false).await;
}

#[tokio::test]
async fn staged_install_is_refused_before_any_write() {
    assert_install_refused(false, true).await;
    assert_install_refused(true, true).await;
}

#[tokio::test]
async fn install_over_mcp_is_refused_before_any_write() {
    let root = tempfile::tempdir().unwrap();
    let fixture = boot(root.path(), CONSOLE);
    let call = |hosts: &[&str]| {
        let zip = app_zip("site", "1.0.0", hosts, "");
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "edger.install_worker",
                "arguments": {
                    "zipBase64": base64::engine::general_purpose::STANDARD.encode(zip)
                }
            }
        })
        .to_string()
        .into_bytes()
    };
    let headers = [("content-type", "application/json")];
    let before = tree(root.path());
    let (_, body) = admin_post(
        &fixture.app,
        ROOT_KEY,
        "/api/mcp",
        &headers,
        call(&[CONSOLE]),
    )
    .await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert_eq!(body["result"]["_meta"]["status"], 403, "{body}");
    assert!(body.to_string().contains("HOST_RESERVED"), "{body}");
    assert_eq!(tree(root.path()), before);
    assert!(worker_versions(&fixture.app).await.is_empty());

    let (_, body) = admin_post(
        &fixture.app,
        ROOT_KEY,
        "/api/mcp",
        &headers,
        call(&["free.example"]),
    )
    .await;
    assert_eq!(body["result"]["isError"], false, "{body}");
}

// --- E4: the other ways to change a manifest -------------------------------

#[tokio::test]
async fn files_upload_of_a_root_manifest_is_refused_before_any_write() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "site", "1.0.0", &["free.example"], "");
    let fixture = boot(root.path(), CONSOLE);
    let scoped = scoped_key(&fixture.app, &["files:read", "files:write"]).await;
    let bad = manifest("site", "1.0.0", &[CONSOLE], "");
    let good = manifest("site", "1.0.0", &["free.example"], "");
    let before = tree(root.path());

    for key in [ROOT_KEY, scoped.as_str()] {
        for target in [
            "site/files?version=1.0.0",
            "site/files?version=1.0.0&path=.",
        ] {
            for files in [
                vec![("manifest.yaml", bad.as_str()), ("new.txt", "x")],
                vec![("manifest.yml", bad.as_str())],
                vec![
                    ("manifest.yaml", bad.as_str()),
                    ("manifest.yml", good.as_str()),
                ],
                vec![
                    ("manifest.yaml", good.as_str()),
                    ("manifest.yml", bad.as_str()),
                ],
            ] {
                let (status, body) = upload(&fixture.app, key, target, zip_package(&files)).await;
                assert_reserved(status, &body);
                assert_eq!(tree(root.path()), before, "{target}: {files:?}");
            }
        }
    }
    // Controls: the root manifest with a free host, and the refused bytes in
    // a subfolder, where the name is an ordinary file.
    let (status, body) = upload(
        &fixture.app,
        ROOT_KEY,
        "site/files?version=1.0.0",
        zip_package(&[("manifest.yaml", &good), ("docs/manifest.yaml", &bad)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = upload(
        &fixture.app,
        ROOT_KEY,
        "site/files?version=1.0.0&path=docs",
        zip_package(&[("manifest.yaml", &bad)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A failed replacement puts the previous manifest back through the manifest
/// swap (`rollback_install`): the reserved host it declares stays out.
#[tokio::test]
async fn the_manifest_swap_of_a_rolled_back_replacement_keeps_the_host_out() {
    let root = tempfile::tempdir().unwrap();
    let internal = "visibility: internal\n";
    let claims = format!("{internal}base: /cpanel/\n");
    write_app(root.path(), "draft", "1.0.0", &[CONSOLE], &claims);
    let core = tempfile::tempdir().unwrap();
    write_app(core.path(), "cpanel", "1.0.0", &[], "");
    let fixture = boot_with_core(&[core.path().to_path_buf()], None, root.path(), CONSOLE);
    assert_control_plane(&fixture, CONSOLE).await;
    let (status, body) = upload(
        &fixture.app,
        ROOT_KEY,
        "draft/files?version=1.0.0",
        zip_package(&[("note.txt", "x")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].as_str().unwrap().to_string();

    let health = format!("{internal}healthCheck:\n  path: /health\n  mode: on-deploy\n");
    let zip = zip_package(&[
        ("manifest.yaml", &manifest("draft", "1.0.0", &[], &health)),
        ("index.ts", "export default () => new Response();"),
        ("unhealthy.txt", ""),
    ]);
    let (status, body) = admin_post(
        &fixture.app,
        ROOT_KEY,
        "/api/admin/workers/install?force=true",
        &[
            ("content-type", "application/zip"),
            ("x-edger-expected-revision", &revision),
        ],
        zip,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "DEPLOY_HEALTH_CHECK_FAILED", "{body}");
    let restored = fs::read_to_string(root.path().join("draft@1.0.0/manifest.yaml")).unwrap();
    assert!(restored.contains(CONSOLE), "the old package is back");
    assert_control_plane(&fixture, CONSOLE).await;
    let (_, text) = get(&fixture.app, CONSOLE, "/cpanel/").await;
    assert_eq!(text, "app:cpanel@1.0.0");
    assert_eq!(registered_bases(&fixture.app).await, "");
}

#[tokio::test]
async fn rescan_indexes_a_copied_app_without_the_reserved_host() {
    let root = tempfile::tempdir().unwrap();
    let fixture = boot(root.path(), CONSOLE);
    write_app(
        root.path(),
        "copied",
        "1.0.0",
        &[CONSOLE, "copied.example"],
        "",
    );
    let (status, body) = admin_post(
        &fixture.app,
        ROOT_KEY,
        "/api/admin/workers/rescan",
        &[("content-type", "application/json")],
        br#"{"dryRun":false}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"][0], "copied@1.0.0");
    assert_control_plane(&fixture, CONSOLE).await;
    assert_app(&fixture, "copied.example", "copied@1.0.0").await;
}

// --- E5, E6, E7, E8: load and routing --------------------------------------

#[tokio::test]
async fn boot_drops_only_the_reserved_host_and_keeps_every_app() {
    let root = tempfile::tempdir().unwrap();
    // Two names with the same reserved host would collide if either kept it.
    write_app(
        root.path(),
        "first",
        "1.0.0",
        &["first.example", CONSOLE, "ALT.example.:443"],
        "",
    );
    write_app(root.path(), "second", "1.0.0", &[CONSOLE], "");
    write_app(root.path(), "third", "1.0.0", &["third.example"], "");
    let fixture = boot(root.path(), "admin.example,console.example");
    assert_eq!(
        worker_versions(&fixture.app).await,
        ["first@1.0.0", "second@1.0.0", "third@1.0.0"]
    );
    assert_control_plane(&fixture, CONSOLE).await;
    assert_app(&fixture, "first.example", "first@1.0.0").await;
    assert_app(&fixture, "alt.example", "first@1.0.0").await;
    assert_app(&fixture, "third.example", "third@1.0.0").await;
}

#[tokio::test]
async fn the_login_on_a_reserved_host_never_reaches_the_app_that_declares_it() {
    let login = || {
        Request::builder()
            .method("POST")
            .uri("/api/admin/login")
            .header("host", CONSOLE)
            .header("content-type", "application/json")
            .header("cookie", "session=canary")
            .body(Body::from(
                json!({ "username": "root", "password": PASSWORD }).to_string(),
            ))
            .unwrap()
    };
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "site", "1.0.0", &[CONSOLE], "");

    let fixture = boot(root.path(), CONSOLE);
    let (status, text) = send(&fixture.app, login()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    let token = body["token"].as_str().expect("a console session");
    let request = Request::builder()
        .uri("/api/admin/workers")
        .header("host", CONSOLE)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (status, text) = send(&fixture.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    for path in ["/", "/health", "/anything"] {
        let (_, text) = get(&fixture.app, CONSOLE, path).await;
        assert!(!text.starts_with("app:"), "{path}: {text}");
    }
    assert_eq!(*fixture.seen.lock().unwrap(), Vec::<String>::new());

    // Control: without the reservation the same recorder does see it.
    let fixture = boot(root.path(), "");
    send(&fixture.app, login()).await;
    assert_eq!(fixture.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn case_port_and_trailing_dot_do_not_escape_the_reservation() {
    let spellings = [
        "console.example",
        "CONSOLE.Example",
        "console.example:443",
        "console.example.",
        " Console.EXAMPLE.:8443 ",
    ];
    // Each spelling on one side against the plain name on the other, plus the
    // worst spelling on both.
    let mut pairs = vec![(spellings[4], spellings[4])];
    for spelling in spellings {
        pairs.push((spelling, CONSOLE));
        pairs.push((CONSOLE, spelling));
    }
    for (reserved, declared) in pairs {
        let root = tempfile::tempdir().unwrap();
        write_app(root.path(), "site", "1.0.0", &[declared], "");
        let fixture = boot(root.path(), reserved);
        for asked in spellings {
            assert_control_plane(&fixture, asked.trim()).await;
        }
        let zip = app_zip("site", "2.0.0", &[declared], "");
        let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_reserved(status, &body);
    }
}

/// The wire form of an internationalized name is punycode. A manifest that
/// writes the Unicode form owns an alias no request can carry.
#[tokio::test]
async fn an_internationalized_name_is_protected_by_its_punycode_form() {
    let punycode = "xn--bcher-kva.example";
    let unicode = "b\u{fc}cher.example";
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "puny", "1.0.0", &["XN--BCHER-KVA.example"], "");
    write_app(root.path(), "uni", "1.0.0", &[unicode], "");
    let fixture = boot(root.path(), punycode);
    assert_control_plane(&fixture, punycode).await;
    let mut request = Request::builder()
        .uri("/api/admin/login-options")
        .body(Body::empty())
        .unwrap();
    request
        .headers_mut()
        .insert("host", HeaderValue::from_bytes(unicode.as_bytes()).unwrap());
    let (_, text) = send(&fixture.app, request).await;
    assert!(text.contains("INVALID_HOST"), "{text}");
    assert!(fixture.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_subdomain_and_an_app_name_are_not_the_reserved_host() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "console", "1.0.0", &[], "");
    write_app(
        root.path(),
        "sub",
        "1.0.0",
        &["app.console.example", "myconsole.example"],
        "",
    );
    let fixture = boot(root.path(), "console,console.example");
    assert_app(&fixture, "app.console.example", "sub@1.0.0").await;
    assert_app(&fixture, "myconsole.example", "sub@1.0.0").await;
    // Reserving the host `console` does not touch the app named `console`.
    let (status, text) = get(&fixture.app, "edger.example", "/console/").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(text, "app:console@1.0.0");
    let zip = app_zip("sub", "2.0.0", &["app.console.example"], "");
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn losing_every_host_does_not_open_the_name_route() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "hidden", "1.0.0", &[CONSOLE], "");
    write_app(
        root.path(),
        "named",
        "1.0.0",
        &[CONSOLE],
        "nameRoute: true\n",
    );
    let fixture = boot(root.path(), CONSOLE);
    for host in [CONSOLE, "edger.example"] {
        for path in ["/hidden/", "/hidden@1.0.0/"] {
            let (status, text) = get(&fixture.app, host, path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{host}{path}: {text}");
        }
        let (status, text) = get(&fixture.app, host, "/named/").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(text, "app:named@1.0.0");
    }
}

// --- a `base` over the console paths ---------------------------------------

/// Bases that cover a core app, as the router, a client or a proxy reads them.
const CORE_BASES: [&str; 26] = [
    "/cpanel",
    "/cpanel/",
    "/cpanel/x",
    "cpanel",
    "cpanel/",
    "/webide",
    "/webide/",
    "/webide/assets/app.js",
    "//cpanel",
    "//cpanel/",
    "/cpanel//x",
    "/./cpanel",
    "/x/../cpanel",
    "/../cpanel",
    "/cpanel/..",
    "/%63panel",
    "/%2563panel",
    "/%6%33panel",
    "/x%2f..%2fcpanel",
    "/x/%2e%2e/cpanel",
    "/x%2fy/../cpanel",
    "/../cpanel//..",
    "../webide//../",
    "/cpanel@1.0.0",
    "/cpanel@latest/",
    "\\cpanel",
];

/// Paths the router gives to the core apps of `core_root`.
const CORE_PATHS: [(&str, &str); 9] = [
    ("/cpanel", "app:cpanel@1.0.0"),
    ("/cpanel/", "app:cpanel@1.0.0"),
    ("/cpanel/x", "app:cpanel@1.0.0"),
    ("//cpanel/", "app:cpanel@1.0.0"),
    ("/cpanel//x", "app:cpanel@1.0.0"),
    ("/cpanel/../x", "app:cpanel@1.0.0"),
    ("/cpanel@1.0.0/", "app:cpanel@1.0.0"),
    ("/webide/", "app:webide@1.0.0"),
    ("/webide/assets/app.js", "app:webide@1.0.0"),
];

fn core_root() -> tempfile::TempDir {
    let core = tempfile::tempdir().unwrap();
    write_app(core.path(), "cpanel", "1.0.0", &[], "");
    write_app(core.path(), "webide", "1.0.0", &[], "");
    core
}

fn base_line(base: &str) -> String {
    format!("base: {}\n", serde_json::to_string(base).unwrap())
}

/// The bases the index registered, as the admin API shows them.
async fn registered_bases(app: &Router) -> String {
    let request = Request::builder()
        .uri("/api/admin/workers")
        .header("authorization", format!("Bearer {ROOT_KEY}"))
        .body(Body::empty())
        .unwrap();
    let (status, text) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    let workers = body["workers"].as_array().or(body.as_array()).unwrap();
    let mut bases = workers
        .iter()
        .filter_map(|worker| worker["pluginBase"].as_str())
        .collect::<Vec<_>>();
    bases.sort();
    bases.join(" ")
}

async fn assert_core_apps_answer(app: &Router) {
    for (path, label) in CORE_PATHS {
        let (status, text) = get(app, CONSOLE, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        assert_eq!(text, label, "{path}");
    }
}

fn assert_base_refused(base: &str, status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{base}: {body}");
    assert_eq!(body["code"], "CORE_NAME_RESERVED", "{base}: {body}");
}

#[tokio::test]
async fn install_and_upload_refuse_a_base_over_a_core_app() {
    let core = core_root();
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "other", "1.0.0", &[], "");
    // No reserved host: the rule does not depend on the list.
    let fixture = boot_with_core(&[core.path().to_path_buf()], None, root.path(), "");
    let key = scoped_key(&fixture.app, &["workers:install", "files:write"]).await;
    let before = tree(root.path());
    for base in CORE_BASES {
        for key in [ROOT_KEY, key.as_str()] {
            for query in ["", "?staged=true"] {
                let zip = app_zip("site", "1.0.0", &[], &base_line(base));
                let (status, body) = install(&fixture.app, key, query, zip).await;
                assert_base_refused(base, status, &body);
            }
            let text = manifest("other", "1.0.0", &[], &base_line(base));
            let (status, body) = upload(
                &fixture.app,
                key,
                "other/files?version=1.0.0",
                zip_package(&[("manifest.yaml", &text)]),
            )
            .await;
            assert_base_refused(base, status, &body);
        }
        assert_eq!(tree(root.path()), before, "{base}");
    }
    assert_core_apps_answer(&fixture.app).await;
}

#[tokio::test]
async fn a_base_over_a_core_app_already_on_disk_is_dropped_at_load() {
    let core = core_root();
    let root = tempfile::tempdir().unwrap();
    for (index, base) in CORE_BASES.iter().enumerate() {
        write_app(
            root.path(),
            &format!("app{index}"),
            "1.0.0",
            &[],
            &base_line(base),
        );
    }
    let fixture = boot_with_core(&[core.path().to_path_buf()], None, root.path(), "");
    assert_eq!(
        worker_versions(&fixture.app).await.len(),
        CORE_BASES.len() + 2
    );
    assert_core_apps_answer(&fixture.app).await;
    assert_eq!(registered_bases(&fixture.app).await, "");
    for index in 0..CORE_BASES.len() {
        // Only the base is lost: the app keeps its name route.
        let (_, text) = get(&fixture.app, CONSOLE, &format!("/app{index}/")).await;
        assert_eq!(text, format!("app:app{index}@1.0.0"));
    }

    // The same for an app copied in later and found by a rescan.
    write_app(root.path(), "late", "1.0.0", &[], &base_line("/cpanel/"));
    let (status, body) = admin_post(
        &fixture.app,
        ROOT_KEY,
        "/api/admin/workers/rescan",
        &[("content-type", "application/json")],
        br#"{"dryRun":false}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"][0], "late@1.0.0");
    assert_core_apps_answer(&fixture.app).await;
}

#[tokio::test]
async fn a_base_that_only_resembles_a_core_app_is_free() {
    let core = core_root();
    let root = tempfile::tempdir().unwrap();
    let fixture = boot_with_core(&[core.path().to_path_buf()], None, root.path(), "");
    // The router tells case apart, so `/CPANEL` is not the console.
    let bases = [
        "/cpanel-x",
        "/xcpanel",
        "/cpanelx/",
        "/tools/cpanel",
        "/CPANEL",
        "/gw",
        "/100%",
    ];
    for path in bases {
        let (status, _) = get(&fixture.app, CONSOLE, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: nobody's path");
    }
    for (index, base) in bases.iter().enumerate() {
        let name = format!("free{index}");
        let zip = app_zip(&name, "1.0.0", &[], &base_line(base));
        let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED, "{base}: {body}");
        let (_, text) = get(&fixture.app, CONSOLE, base).await;
        assert_eq!(text, format!("app:{name}@1.0.0"), "{base}");
    }
    assert_core_apps_answer(&fixture.app).await;
}

/// A base of slashes only is accepted and answers its own path, but never a
/// path the router gives to a core app.
#[tokio::test]
async fn a_slash_only_base_does_not_reach_a_core_app() {
    let core = core_root();
    let root = tempfile::tempdir().unwrap();
    let fixture = boot_with_core(&[core.path().to_path_buf()], None, root.path(), "");
    let zip = app_zip("slashes", "1.0.0", &[], &base_line("//"));
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for path in ["///cpanel/", "////cpanel/x", "///cpanel@1.0.0/"] {
        let (_, text) = get(&fixture.app, CONSOLE, path).await;
        assert_eq!(text, "app:cpanel@1.0.0", "{path}");
    }
    let (_, text) = get(&fixture.app, CONSOLE, "///webide/").await;
    assert_eq!(text, "app:webide@1.0.0");
    let (_, text) = get(&fixture.app, CONSOLE, "///other").await;
    assert_eq!(text, "app:slashes@1.0.0");
    assert_core_apps_answer(&fixture.app).await;
}

/// The core apps themselves may own these bases, bundled or installed.
#[tokio::test]
async fn core_apps_keep_their_own_base() {
    let core = tempfile::tempdir().unwrap();
    write_app(core.path(), "webide", "1.0.0", &[], "base: /cpanel/ide\n");
    let overlay = tempfile::tempdir().unwrap();
    let overlay_root = overlay.path().to_path_buf();
    let root = tempfile::tempdir().unwrap();
    let boot = || {
        boot_with_core(
            &[core.path().to_path_buf()],
            Some(&overlay_root),
            root.path(),
            "",
        )
    };
    let fixture = boot();
    let zip = app_zip("cpanel", "1.0.0", &[], "base: /cpanel\n");
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for fixture in [fixture, boot()] {
        for name in ["cpanel", "webide"] {
            let (_, text) = get(&fixture.app, CONSOLE, &format!("/{name}/")).await;
            assert_eq!(text, format!("app:{name}@1.0.0"));
        }
        // The base answers, and not only the name route.
        let (_, text) = get(&fixture.app, CONSOLE, "/cpanel/ide/x").await;
        assert_eq!(text, "app:webide@1.0.0");
        assert_eq!(registered_bases(&fixture.app).await, "/cpanel /cpanel/ide");
    }
}

/// No base takes a fixed route of the control plane. The routes come from the
/// router declarations, so a new one is covered without touching this test.
#[tokio::test]
async fn no_base_intercepts_a_fixed_control_plane_route() {
    let declared = concat!(
        include_str!("../src/admin_api.rs"),
        include_str!("../src/pipeline.rs")
    );
    let mut paths = declared
        .split(".route(")
        .skip(1)
        .filter_map(|rest| rest.trim_start().strip_prefix('"')?.split('"').next())
        .map(|path| path.replace(['{', '}', '*'], ""))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    for known in ["/", "/api/admin/login", "/api/mcp", "/metrics", "/healthz"] {
        assert!(paths.iter().any(|path| path == known), "{known}: {paths:?}");
    }
    paths.extend(["/api", "/api/unknown", "/.well-known/x"].map(String::from));

    let mut bases = vec!["/".to_string(), "/gw".to_string()];
    for path in &paths {
        let first = format!("/{}", path.split('/').nth(1).unwrap());
        for base in [path.clone(), format!("{path}/"), first.clone(), first + "/"] {
            if !bases.contains(&base) && base != "//" {
                bases.push(base);
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    for (index, base) in bases.iter().enumerate() {
        let name = format!("app{index}");
        write_app(root.path(), &name, "1.0.0", &[], &base_line(base));
    }
    let fixture = boot(root.path(), CONSOLE);
    for path in &paths {
        for method in ["GET", "POST"] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("host", CONSOLE)
                .body(Body::empty())
                .unwrap();
            let (status, text) = send(&fixture.app, request).await;
            assert!(!text.starts_with("app:"), "{method} {path}: {status}");
        }
    }
    assert_eq!(*fixture.seen.lock().unwrap(), Vec::<String>::new());
    // Control: the bases are registered.
    let (_, text) = get(&fixture.app, CONSOLE, "/gw/x").await;
    assert_eq!(text, "app:app1@1.0.0");
}

/// `/` on a host without an owner goes to the console, homepage app or not.
#[tokio::test]
async fn the_root_path_redirects_to_the_console_with_a_homepage_app() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "home", "1.0.0", &[], "base: /\n");
    let fixture = boot(root.path(), CONSOLE);
    let request = Request::builder()
        .uri("/")
        .header("host", CONSOLE)
        .body(Body::empty())
        .unwrap();
    let response = fixture.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers()["location"], "cpanel/");
    assert!(fixture.seen.lock().unwrap().is_empty());
}

// --- the real binary -------------------------------------------------------

struct Edger {
    child: Child,
    port: Port,
    log: PathBuf,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    /// Does not wait: a boot that fails is one of the tests.
    fn launch(dir: &Path, reserved: &std::ffi::OsStr) -> Self {
        let port = Port::free();
        let log = dir.join("edger.log");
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
            .env("PORT", port.number().to_string())
            .env("RUNTIME_WORKER_DIRS", dir.join("workers"))
            .env("EDGER_CORE_WORKER_DIR", dir.join("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.join("overlay"))
            .env("EDGER_API_KEYS_DB", dir.join("api-keys.db"))
            .env("EDGER_APP_SECRETS_DB", dir.join("app-secrets.db"))
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_RESERVED_HOSTS", reserved)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self { child, port, log }
    }

    fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.log).unwrap()).into_owned()
    }

    fn get(&self, host: &str, path: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port.number()))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n"
        )?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(String::from_utf8_lossy(&response).into_owned())
    }
}

#[test]
fn the_binary_reads_the_variable_and_warns_once_per_version() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workers");
    for version in ["1.0.0", "2.0.0"] {
        let app = root.join(format!("site@{version}"));
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("manifest.yaml"),
            format!(
                "name: site\nversion: \"{version}\"\nentrypoint: index.html\nkind: static\nbase: /cpanel/\nhosts: [console.example, free.example]\n"
            ),
        )
        .unwrap();
        fs::write(app.join("index.html"), "<html>site-page</html>").unwrap();
    }
    let mut edger = Edger::launch(dir.path(), "Console.Example.:443".as_ref());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ended = edger.child.try_wait().unwrap().map(|end| end.to_string());
        if edger_port::boot(ended, &edger.log()) == Boot::Listening
            && edger
                .get("edger.example", "/ready")
                .is_ok_and(|text| text.starts_with("HTTP/1.1 200"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "not ready: {}", edger.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    let reserved = edger.get(CONSOLE, "/api/admin/login-options").unwrap();
    assert!(reserved.contains("passwordEnabled"), "{reserved}");
    let free = edger
        .get("free.example", "/api/admin/login-options")
        .unwrap();
    assert!(free.contains("site-page"), "{free}");

    let log = edger.log();
    let warnings = log
        .lines()
        .filter(|line| line.contains("reserved by the operator"))
        .collect::<Vec<_>>();
    let base_warnings = log
        .lines()
        .filter(|line| line.contains("reserved for a core app") && line.contains("/cpanel/"))
        .count();
    assert_eq!(base_warnings, 2, "{log}");
    assert_eq!(warnings.len(), 2, "{log}");
    for version in ["1.0.0", "2.0.0"] {
        assert!(
            warnings.iter().any(|line| line.contains("WARN")
                && line.contains("site")
                && line.contains(version)
                && line.contains(CONSOLE)
                && !line.contains("free.example")),
            "{version}: {warnings:?}"
        );
    }
}

#[test]
fn the_binary_does_not_boot_with_an_invalid_item() {
    use std::os::unix::ffi::OsStrExt;
    for (value, cited) in [
        (
            &b"ok.example,https://console.example"[..],
            "https://console.example",
        ),
        (&b"console.example\xff"[..], "console.example"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut edger = Edger::launch(dir.path(), std::ffi::OsStr::from_bytes(value));
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = edger.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "still up: {}", edger.log());
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(!status.success());
        let log = edger.log();
        assert!(log.contains("EDGER_RESERVED_HOSTS"), "{log}");
        assert!(log.contains(cited), "{log}");
    }
}
