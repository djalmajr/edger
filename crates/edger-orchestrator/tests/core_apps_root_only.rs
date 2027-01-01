//! EDG-107: only root changes a core app (`cpanel`, `webide`), and a files
//! upload keeps the name, the version and the hosts of the app it writes to.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, load_master_key_file, ApiKeyService, AppSecretVault,
    ConsoleAuthService, ControlAuth, ManifestIndex, OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const CORE_APPS: [&str; 2] = ["cpanel", "webide"];

// --- fixture ---------------------------------------------------------------

struct NamedFactory;

impl IsolateFactory for NamedFactory {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(NamedIsolate {
            label: format!("app:{}@{}", worker_ref.name, worker_ref.version),
            unhealthy: worker_ref.dir.join("unhealthy.txt").exists(),
        })
    }
}

struct NamedIsolate {
    label: String,
    unhealthy: bool,
}

#[async_trait::async_trait]
impl Isolate for NamedIsolate {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: if self.unhealthy { 503 } else { 200 },
            headers: Vec::new(),
            body: Some(bytes::Bytes::from(self.label.clone())),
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
        unreachable!("the fixture has no static app")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("the fixture has no wasm app")
    }
}

struct Fixture {
    app: Router,
    /// Holds `bundled/`, `overlay/` and `user/`.
    root: tempfile::TempDir,
    _vault: tempfile::TempDir,
}

impl Fixture {
    fn user(&self) -> PathBuf {
        self.root.path().join("user")
    }

    fn tree(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        tree(self.root.path())
    }

    /// `tree` without following a link, for the fixtures that have one.
    #[cfg(unix)]
    fn tree_without_links(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![self.root.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
                found.push(entry.path());
            }
        }
        found.sort();
        found
    }

    /// `name@version` of every app the next boot would load.
    fn next_boot(&self) -> Vec<String> {
        let mut found = load(self.root.path())
            .worker_refs()
            .into_iter()
            .map(|worker| format!("{}@{}", worker.name, worker.version))
            .collect::<Vec<_>>();
        found.sort();
        found
    }
}

/// The production load, as in `bin/edger.rs`.
fn load(root: &Path) -> ManifestIndex {
    load_manifests_at_boot(
        &[root.join("bundled")],
        Some(&root.join("overlay")),
        &[root.join("user")],
        ReservedHosts::parse("console.example").unwrap(),
    )
    .unwrap()
}

/// `cpanel` with a bundled and an overlay version, a bundled `webide`, and the
/// user apps `site`, `other` (owner of `other.example`) and `cpanel-x`.
fn boot() -> Fixture {
    boot_with(|_| {})
}

fn boot_with(prepare: impl FnOnce(&Path)) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    for dir in ["bundled", "overlay", "user"] {
        fs::create_dir(root.path().join(dir)).unwrap();
    }
    let health = "healthCheck:\n  path: /health\n  timeout: 2s\n";
    write_app(root.path(), "bundled/cpanel", "cpanel", "1.0.0", health);
    write_app(root.path(), "bundled/webide", "webide", "1.0.0", "");
    write_app(root.path(), "overlay/cpanel@2.0.0", "cpanel", "2.0.0", "");
    write_app(root.path(), "user/site", "site", "1.0.0", "");
    let host = "hosts: [\"other.example\"]\n";
    write_app(root.path(), "user/other", "other", "1.0.0", host);
    write_app(root.path(), "user/cpanel-x", "cpanel-x", "1.0.0", "");
    prepare(&root.path().join("user"));

    let vault_dir = tempfile::tempdir().unwrap();
    let key_file = vault_dir.path().join("key");
    fs::write(&key_file, [42u8; 32]).unwrap();
    let vault = AppSecretVault::open(
        vault_dir.path().join("app-secrets.db"),
        load_master_key_file(&key_file).unwrap(),
    )
    .unwrap();

    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(NamedFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    server.set_app_secrets(Arc::new(vault));
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(PASSWORD)).unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: load(root.path()),
        auth: ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(console),
    });
    Fixture {
        app,
        root,
        _vault: vault_dir,
    }
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: {name}\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}")
}

fn write_app(root: &Path, dir: &str, name: &str, version: &str, extra: &str) {
    write_files(
        &root.join(dir),
        &[("manifest.yaml", &manifest(name, version, extra))],
    );
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("old.txt"), "x").unwrap();
    fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
    for (name, contents) in files {
        fs::write(dir.join(name), contents).unwrap();
    }
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let files: Vec<_> = files
        .iter()
        .map(|(name, text)| (*name, text.as_bytes()))
        .collect();
    zip_bytes(&files)
}

fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    for (name, contents) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents).unwrap();
    }
    writer.finish().unwrap();
    cursor.into_inner()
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

async fn call(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "edger.local");
    if !token.is_empty() {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::from(body)).unwrap();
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
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

async fn call_json(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let headers = [("content-type", "application/json")];
    call(app, token, method, uri, &headers, body.to_string().into()).await
}

async fn install(app: &Router, token: &str, query: &str, zip: Vec<u8>) -> (StatusCode, Value) {
    let uri = format!("/api/admin/workers/install{query}");
    call(app, token, "POST", &uri, &[], zip).await
}

async fn upload(
    app: &Router,
    token: &str,
    target: &str,
    files: &[(&str, &str)],
) -> (StatusCode, Value) {
    let uri = format!("/api/admin/workers/{target}");
    call(app, token, "POST", &uri, &[], zip_package(files)).await
}

/// An `egk_` key with every permission.
async fn key(app: &Router, workers: &[&str]) -> String {
    let body = json!({
        "name": "key",
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "workers": workers,
    });
    let (status, created) = call_json(app, ROOT_KEY, "POST", "/api/admin/keys", body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["rawKey"].as_str().unwrap().to_string()
}

/// A console session with every permission, past the password change.
async fn session(app: &Router, role: &str) -> String {
    let user = json!({
        "username": role,
        "password": PASSWORD,
        "role": role,
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "namespaces": ["*"],
        "workers": ["*"],
    });
    let (status, created) = call_json(app, ROOT_KEY, "POST", "/api/admin/users", user).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let login = json!({ "username": role, "password": PASSWORD });
    let (status, opened) = call_json(app, "", "POST", "/api/admin/login", login).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let token = opened["token"].as_str().unwrap();
    let change = json!({ "current": PASSWORD, "new": format!("{PASSWORD}2") });
    let (status, changed) = call_json(app, token, "POST", "/api/admin/me/password", change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    changed["token"].as_str().unwrap().to_string()
}

/// Every caller that is not root, with every permission it can hold.
async fn callers(app: &Router) -> Vec<(&'static str, String)> {
    vec![
        ("key *", key(app, &["*"]).await),
        ("key of the core apps", key(app, &CORE_APPS).await),
        ("key of site", key(app, &["site"]).await),
        ("admin session", session(app, "admin").await),
        ("operator session", session(app, "operator").await),
    ]
}

fn is_core_refusal(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::FORBIDDEN && body["code"] == "CORE_REQUIRES_ROOT"
}

// --- B1, B2: the routes ----------------------------------------------------

const METHOD_CALLS: [(&str, Option<&str>); 6] = [
    ("get", None),
    ("post", Some("POST")),
    ("put", Some("PUT")),
    ("patch", Some("PATCH")),
    ("delete", Some("DELETE")),
    ("any", Some("POST")),
];

/// The other calls the router makes. None of them declares a route.
const OTHER_CALLS: [&str; 8] = [
    "new",
    "layer",
    "route_layer",
    "max",
    "map_response",
    "from_fn",
    "from_fn_with_state",
    "clone",
];

/// `(method, path)` of every write route the Admin API router declares.
fn declared_write_routes() -> Vec<(&'static str, String)> {
    write_routes_of(include_str!("../src/admin_api.rs")).unwrap()
}

/// Reads the body of `router()`. Every call in it has to be known here, so a
/// route declared in another way is an error and not a route left out.
fn write_routes_of(source: &str) -> Result<Vec<(&'static str, String)>, String> {
    let router = source.split("pub fn router(").nth(1).unwrap();
    let router = router.split("\n}\n").next().unwrap();
    let router = router.split_once('{').unwrap().1;
    let router = router
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut declarations = router.split(".route(");
    let mut routes = Vec::new();
    if let Some(call) = calls_in(declarations.next().unwrap())
        .iter()
        .find(|call| !OTHER_CALLS.contains(call))
    {
        return Err(format!("unknown call before the routes: {call}"));
    }
    for declaration in declarations {
        let mut quoted = declaration.splitn(3, '"');
        let (Some(""), Some(path), Some(rest)) =
            (quoted.next().map(str::trim), quoted.next(), quoted.next())
        else {
            return Err(format!("route without a literal path: {declaration}"));
        };
        let mut methods = 0;
        for call in calls_in(rest) {
            if let Some((_, method)) = METHOD_CALLS.iter().find(|(name, _)| *name == call) {
                methods += 1;
                routes.extend(method.map(|method| (method, path.to_string())));
            } else if !OTHER_CALLS.contains(&call) {
                return Err(format!("{path}: unknown call {call}"));
            }
        }
        if methods == 0 {
            return Err(format!("{path}: no method"));
        }
    }
    Ok(routes)
}

/// The identifiers followed by `(`.
fn calls_in(code: &str) -> Vec<&str> {
    let parts: Vec<_> = code.split('(').collect();
    parts[..parts.len() - 1]
        .iter()
        .map(|part| {
            let part = part.trim_end();
            let start = part
                .rfind(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .map_or(0, |index| index + 1);
            &part[start..]
        })
        .filter(|call| !call.is_empty())
        .collect()
}

#[test]
fn a_route_declared_in_an_unknown_way_is_an_error() {
    let source = |route: &str| {
        format!("pub fn router(state: S) -> R {{\n    Router::new()\n        {route}\n}}\n")
    };
    let known = r#".route("/a/{name}", get(read).put(write).layer(DefaultBodyLimit::max(1)))"#;
    assert_eq!(
        write_routes_of(&source(known)).unwrap(),
        [("PUT", "/a/{name}".to_string())]
    );
    for route in [
        r#".route("/a/{name}", on(MethodFilter::POST, write))"#,
        r#".route("/a/{name}", get(read).on(MethodFilter::POST, write))"#,
        r#".route("/a/{name}", post_service(write))"#,
        r#".route("/a/{name}", write_methods)"#,
        r#".route(PATH, post(write))"#,
        r#".route_service("/a/{name}", write)"#,
        r#".merge(other())"#,
        r#".route("/a", get(read)).nest("/b", other)"#,
    ] {
        assert!(write_routes_of(&source(route)).is_err(), "{route}");
    }
}

/// Write routes that do not change one app named in the path: the ones that
/// take the name elsewhere have their own test here, the others change no app
/// or only call it. A new route has to be added here or carry `{name}`.
const ROUTES_WITHOUT_AN_APP_CHANGE: [&str; 20] = [
    // Own tests: `package_install_*` and `routing_policy_*`.
    "/api/admin/workers/install",
    "/api/admin/workers/inspect",
    "/api/admin/routing-policy",
    // Re-reads what is already on disk.
    "/api/admin/workers/rescan",
    // Never a version of a core app: `old_versions.rs` has the test.
    "/api/admin/workers/cleanup",
    // Call the app.
    "/api/admin/workers/{name}/invoke",
    "/api/admin/workers/{name}/invoke/{*path}",
    "/api/admin/workers/{name}/health-check",
    // Keys, users and sessions.
    "/api/admin/keys",
    "/api/admin/keys/{id}",
    "/api/admin/keys/{id}/revoke",
    "/api/admin/keys/{id}/rotate",
    "/api/admin/login",
    "/api/admin/logout",
    "/api/admin/me/password",
    "/api/admin/users",
    "/api/admin/users/{id}",
    "/api/admin/users/{id}/reset-password",
    "/api/admin/sessions/{id}",
    "/api/admin/settings",
];

fn app_write_routes() -> Vec<(&'static str, String)> {
    declared_write_routes()
        .into_iter()
        .filter(|(_, path)| !ROUTES_WITHOUT_AN_APP_CHANGE.contains(&path.as_str()))
        .collect()
}

fn uri_for(path: &str, name: &str) -> String {
    let path = path
        .replace("{name}", name)
        .replace("{secret}", "API_TOKEN")
        .replace("{variable}", "FLAG");
    assert!(!path.contains('{'), "unknown parameter in {path}");
    if path.ends_with("/data") {
        return format!("{path}?confirm={name}");
    }
    if path.ends_with("/restore") && path.contains("/secrets/") {
        return format!("{path}?version=1");
    }
    let versioned = !path.contains("/data") && !path.contains("/secrets");
    format!("{path}{}", if versioned { "?version=1.0.0" } else { "" })
}

/// A body the route accepts, so that only the rule can refuse the call.
fn body_for(path: &str) -> Vec<u8> {
    if path.ends_with("/files") {
        return zip_package(&[("new.txt", "x")]);
    }
    let body = if path.ends_with("/files/delete") {
        json!({ "paths": ["index.ts"] })
    } else if path.ends_with("/reference") {
        json!({ "key": "db", "field": "password" })
    } else if path.contains("/secrets/") || path.contains("/env/") {
        json!({ "value": "v" })
    } else if path.contains("/data") && !path.contains("/database") {
        return Vec::new();
    } else if path.ends_with("/database") {
        json!({ "quotaBytes": 16 * 1024 * 1024 })
    } else {
        json!({})
    };
    body.to_string().into_bytes()
}

#[test]
fn every_declared_write_route_is_classified() {
    let routes = declared_write_routes();
    for (method, path) in &routes {
        assert!(
            ROUTES_WITHOUT_AN_APP_CHANGE.contains(&path.as_str()) || path.contains("/{name}"),
            "{method} {path}: give the app name as {{name}} or classify the route here"
        );
    }
    let mut found = app_write_routes()
        .into_iter()
        .map(|(method, path)| format!("{method} {}", path.replace("/api/admin/workers/", "")))
        .collect::<Vec<_>>();
    found.sort();
    let known = [
        "DELETE {name}",
        "DELETE {name}/data",
        "DELETE {name}/env/{variable}",
        "DELETE {name}/secrets/{secret}",
        "POST {name}/data/backup",
        "POST {name}/data/restore",
        "POST {name}/database/backup",
        "POST {name}/disable",
        "POST {name}/enable",
        "POST {name}/env/{variable}/restore",
        "POST {name}/files",
        "POST {name}/files/delete",
        "POST {name}/promote",
        "POST {name}/recycle",
        "POST {name}/secrets/{secret}/restore",
        "POST {name}/secrets/{secret}/rotate",
        "PUT {name}/database",
        "PUT {name}/env/{variable}",
        "PUT {name}/secrets/{secret}",
        "PUT {name}/secrets/{secret}/reference",
    ];
    for route in known {
        assert!(
            found.iter().any(|found| found == route),
            "{route}: {found:?}"
        );
    }
}

#[tokio::test]
async fn every_app_write_route_refuses_a_core_app_to_everyone_but_root() {
    let fixture = boot();
    let callers = callers(&fixture.app).await;
    let before = fixture.tree();
    let mut allowed = Vec::new();
    for (method, path) in app_write_routes() {
        // The last two are other spellings of `cpanel` in a path.
        for name in ["cpanel", "webide", "%63panel", "c%70%61nel"] {
            let uri = uri_for(&path, name);
            for (caller, token) in &callers {
                let (status, body) =
                    call(&fixture.app, token, method, &uri, &[], body_for(&path)).await;
                if !is_core_refusal(status, &body) {
                    allowed.push(format!("{caller}: {method} {uri}: {status} {body}"));
                }
            }
        }
    }
    assert!(allowed.is_empty(), "{}", allowed.join("\n"));
    assert_eq!(fixture.tree(), before);
    for name in CORE_APPS {
        let uri = format!("/api/admin/workers/{name}/secrets");
        let (status, body) = call(&fixture.app, ROOT_KEY, "GET", &uri, &[], vec![]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.to_string().contains("API_TOKEN"), "{body}");
    }
}

/// The other direction: the rule answers neither root nor another app.
#[tokio::test]
async fn the_rule_leaves_root_and_the_other_apps_alone() {
    for (method, path) in app_write_routes() {
        let fixture = boot();
        let star = key(&fixture.app, &["*"]).await;
        for (token, name) in [
            (ROOT_KEY, "cpanel"),
            (ROOT_KEY, "webide"),
            (&star, "cpanel-x"),
            (&star, "site"),
        ] {
            let uri = uri_for(&path, name);
            let (status, body) =
                call(&fixture.app, token, method, &uri, &[], body_for(&path)).await;
            assert_ne!(body["code"], "CORE_REQUIRES_ROOT", "{method} {uri}: {body}");
            // Not wired in this fixture (sqld, workerd, the external vault), or refused for a core app
            // whoever asks (files, delete); the others succeed.
            let core = CORE_APPS.contains(&name);
            let not_wired =
                path.contains("/data") || path.ends_with("/reference") || path.ends_with("/rotate");
            let read_only = core
                && (path.contains("/files") || path.contains("/env") || path.ends_with("{name}"));
            let last_version = core && path.ends_with("/disable");
            // The secret or the variable was never written.
            let named = path.contains("/secrets/") || path.contains("/env/");
            let nothing_to_delete = named && (method == "DELETE" || path.ends_with("/restore"));
            if !not_wired && !read_only && !last_version && !nothing_to_delete {
                assert_eq!(status, StatusCode::OK, "{method} {uri}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn an_unauthenticated_write_is_still_unauthorized() {
    let fixture = boot();
    for (method, path) in app_write_routes() {
        let uri = uri_for(&path, "cpanel");
        for token in ["", "egk_unknown"] {
            let (status, body) =
                call(&fixture.app, token, method, &uri, &[], body_for(&path)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        }
    }
}

#[tokio::test]
async fn a_refused_database_write_is_not_cacheable() {
    let fixture = boot();
    let star = key(&fixture.app, &["*"]).await;
    let request = Request::builder()
        .method("PUT")
        .uri("/api/admin/workers/cpanel/database")
        .header("authorization", format!("Bearer {star}"))
        .body(Body::empty())
        .unwrap();
    let response = fixture.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["cache-control"], "no-store");
}

// --- B1: the name arrives in the package or in the query --------------------

#[tokio::test]
async fn package_install_of_a_core_app_is_refused_to_everyone_but_root() {
    let fixture = boot();
    let callers = callers(&fixture.app).await;
    let before = fixture.tree();
    for name in CORE_APPS {
        let public = manifest(name, "3.0.0", "");
        let draft = manifest(name, "3.0.0", "visibility: internal\n");
        let nameless = "version: \"3.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
        let package = json!({ "name": name, "version": "3.0.0" }).to_string();
        let wrapped = format!("{name}/index.ts");
        let hint = format!("{name}.zip");
        let code = ("index.ts", "export default () => new Response();");
        for (query, headers, files) in [
            ("", vec![], vec![("manifest.yaml", public.as_str()), code]),
            (
                "?staged=true",
                vec![],
                vec![("manifest.yaml", public.as_str()), code],
            ),
            (
                "?force=true",
                vec![],
                vec![("manifest.yaml", draft.as_str()), code],
            ),
            ("", vec![], vec![("manifest.yml", draft.as_str()), code]),
            ("", vec![], vec![("package.json", package.as_str()), code]),
            ("", vec![], vec![(wrapped.as_str(), code.1)]),
            (
                "",
                vec![("x-edger-package-name", hint.as_str())],
                vec![("manifest.yaml", nameless), code],
            ),
        ] {
            for (caller, token) in &callers {
                let uri = format!("/api/admin/workers/install{query}");
                let zip = zip_package(&files);
                let (status, body) = call(&fixture.app, token, "POST", &uri, &headers, zip).await;
                assert!(
                    is_core_refusal(status, &body),
                    "{caller}: {name} {query} {files:?}: {status} {body}"
                );
            }
        }
    }
    assert_eq!(fixture.tree(), before);

    // Controls: root installs the console, and a similar name is free.
    let zip = zip_package(&[
        ("manifest.yaml", &manifest("cpanel", "3.0.0", "")),
        ("index.ts", ""),
    ]);
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let zip = zip_package(&[
        ("manifest.yaml", &manifest("cpanel-x", "2.0.0", "")),
        ("index.ts", ""),
    ]);
    let (status, body) = install(&fixture.app, &callers[0].1, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn routing_policy_of_a_core_app_is_refused_to_everyone_but_root() {
    let fixture = boot();
    let policy = |name: &str| {
        json!({
            "name": name,
            "tenantAccess": { "mode": "public" },
            "traffic": { "versions": [{ "version": "1.0.0", "weight": 100 }] },
        })
    };
    for (caller, token) in callers(&fixture.app).await {
        for method in ["PUT", "DELETE"] {
            for name in ["cpanel", "webide", "%63panel"] {
                let uri = format!("/api/admin/routing-policy?name={name}");
                let (status, body) =
                    call_json(&fixture.app, &token, method, &uri, policy("cpanel")).await;
                assert!(
                    is_core_refusal(status, &body),
                    "{caller}: {method} {name}: {status} {body}"
                );
            }
            // Any other app keeps the root-only answer it had.
            let uri = "/api/admin/routing-policy?name=site";
            let (status, body) = call_json(&fixture.app, &token, method, uri, policy("site")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["code"], "FORBIDDEN", "{body}");
        }
    }
    let uri = "/api/admin/routing-policy?name=site";
    let (status, body) = call_json(&fixture.app, ROOT_KEY, "PUT", uri, policy("site")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// --- B1: MCP ----------------------------------------------------------------

/// MCP tools that change no app.
const TOOLS_WITHOUT_AN_APP_CHANGE: [&str; 9] = [
    "edger.list_capabilities",
    "edger.list_deployed_workers",
    "edger.invoke_worker",
    "edger.list_observability_events",
    "edger.list_secrets",
    "edger.list_api_keys",
    "edger.create_api_key",
    "edger.revoke_api_key",
    "edger.rotate_api_key",
];

#[tokio::test]
async fn every_mcp_write_tool_refuses_a_core_app_to_everyone_but_root() {
    let fixture = boot();
    let callers = callers(&fixture.app).await;
    let before = fixture.tree();
    let zip = zip_package(&[
        ("manifest.yaml", &manifest("cpanel", "3.0.0", "")),
        ("index.ts", ""),
    ]);
    let arguments = json!({
        "name": "cpanel",
        "version": "1.0.0",
        "zipBase64": base64::engine::general_purpose::STANDARD.encode(zip),
    });
    let mut tools = edger_core::mcp::http_tool_descriptors()
        .into_iter()
        .map(|tool| tool.name)
        .filter(|name| !TOOLS_WITHOUT_AN_APP_CHANGE.contains(name))
        .collect::<Vec<_>>();
    tools.sort();
    assert_eq!(
        tools,
        [
            "edger.bind_secret",
            "edger.delete_worker",
            "edger.disable_worker",
            "edger.enable_worker",
            "edger.install_worker",
            "edger.promote_worker",
            "edger.rotate_secret",
        ],
        "classify the new tool"
    );
    let request = |tool: &str| {
        // The tools of the secrets refuse an argument that is not theirs.
        let arguments = match tool {
            "edger.bind_secret" => {
                json!({"name": "cpanel", "secret": "KEY", "key": "db", "field": "password"})
            }
            "edger.rotate_secret" => json!({"name": "cpanel", "secret": "KEY"}),
            _ => arguments.clone(),
        };
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        })
    };
    for tool in &tools {
        for (caller, token) in &callers {
            let (_, body) = call_json(&fixture.app, token, "POST", "/api/mcp", request(tool)).await;
            assert_eq!(body["result"]["isError"], true, "{caller}: {tool}: {body}");
            assert_eq!(
                body["result"]["_meta"]["status"], 403,
                "{caller}: {tool}: {body}"
            );
            assert!(
                body.to_string().contains("CORE_REQUIRES_ROOT"),
                "{caller}: {tool}: {body}"
            );
        }
    }
    assert_eq!(fixture.tree(), before);
    for tool in &tools {
        let (_, body) = call_json(&fixture.app, ROOT_KEY, "POST", "/api/mcp", request(tool)).await;
        assert!(
            !body.to_string().contains("CORE_REQUIRES_ROOT"),
            "{tool}: {body}"
        );
    }
}

// --- B3: reading and calling -------------------------------------------------

#[tokio::test]
async fn reading_and_calling_a_core_app_do_not_require_root() {
    let fixture = boot();
    let mut callers = callers(&fixture.app).await;
    callers.retain(|(caller, _)| *caller != "key of site");
    for (caller, token) in &callers {
        for uri in [
            "/api/admin/workers/cpanel/files?version=1.0.0",
            "/api/admin/workers/cpanel/files/download?version=1.0.0",
            "/api/admin/workers/cpanel/errors",
            "/api/admin/workers/cpanel/secrets",
            "/api/admin/routing-policy?name=cpanel",
            "/api/admin/observability/events?worker=cpanel",
            "/api/admin/observability/series?worker=cpanel",
            "/metrics",
            "/metrics/stats",
        ] {
            let (status, body) = call(&fixture.app, token, "GET", uri, &[], vec![]).await;
            assert_eq!(status, StatusCode::OK, "{caller}: {uri}: {body}");
        }
        let uri = "/api/admin/workers";
        let (status, body) = call(&fixture.app, token, "GET", uri, &[], vec![]).await;
        assert_eq!(status, StatusCode::OK, "{caller}: {body}");
        assert!(body.to_string().contains("\"cpanel\""), "{caller}: {body}");

        let control = format!("Bearer {token}");
        let headers = [("x-edger-control-authorization", control.as_str())];
        for uri in [
            "/api/admin/workers/webide/invoke",
            "/api/admin/workers/webide/invoke/x",
        ] {
            let (status, body) = call(&fixture.app, "", "POST", uri, &headers, vec![]).await;
            assert_eq!(status, StatusCode::OK, "{caller}: {uri}: {body}");
            assert_eq!(body, "app:webide@1.0.0", "{caller}: {uri}");
        }
    }
    // The health check asks for `workers:invoke`, not for root.
    let admin = &callers
        .iter()
        .find(|(caller, _)| *caller == "admin session");
    let uri = "/api/admin/workers/cpanel/health-check?version=1.0.0";
    let (status, body) = call(&fixture.app, &admin.unwrap().1, "POST", uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// --- B4: the identity of the app --------------------------------------------

/// root, `*` and a key of `workers`.
async fn upload_callers(app: &Router, workers: &[&str]) -> Vec<String> {
    vec![
        ROOT_KEY.to_string(),
        key(app, &["*"]).await,
        key(app, workers).await,
    ]
}

fn assert_identity_refused(status: StatusCode, body: &Value, case: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {body}");
    assert_eq!(body["code"], "MANIFEST_IDENTITY_CHANGED", "{case}: {body}");
}

#[tokio::test]
async fn an_upload_that_changes_the_name_or_the_version_is_refused_before_any_write() {
    let fixture = boot();
    let callers = upload_callers(&fixture.app, &["site"]).await;
    let good = manifest("site", "1.0.0", "");
    let other = manifest("other", "1.0.0", "");
    let newer = manifest("site", "2.0.0", "");
    let core = manifest("cpanel", "1.0.0", "");
    let upper = manifest("Site", "1.0.0", "");
    let spaced = manifest("\" site \"", "1.0.0", "");
    let blank = manifest("\"  \"", "1.0.0", "");
    let spaced_version = manifest("site", " 1.0.0", "");
    let scoped = manifest("\"@acme/site\"", "1.0.0", "");
    let versionless = "name: site\nentrypoint: index.ts\nkind: fetch\n";
    let nameless = "version: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    // Another field the load refuses does not hide the name.
    let invalid = manifest("other", "1.0.0", "healthCheck:\n  path: nope\n");
    let package_name = r#"{"name":"other","version":"1.0.0"}"#;
    let package_version = r#"{"name":"site","version":"2.0.0"}"#;

    let before = fixture.tree();
    for (case, files) in [
        ("other name", vec![("manifest.yaml", other.as_str())]),
        ("other version", vec![("manifest.yaml", &newer)]),
        ("core name", vec![("manifest.yaml", &core)]),
        ("upper case", vec![("manifest.yaml", &upper)]),
        ("spaces", vec![("manifest.yaml", &spaced)]),
        ("blank name", vec![("manifest.yaml", &blank)]),
        (
            "spaces in the version",
            vec![("manifest.yaml", &spaced_version)],
        ),
        ("namespace", vec![("manifest.yaml", &scoped)]),
        ("no version", vec![("manifest.yaml", versionless)]),
        ("invalid field", vec![("manifest.yaml", &invalid)]),
        ("only yml", vec![("manifest.yml", &other)]),
        ("only yml, core name", vec![("manifest.yml", &core)]),
        (
            "yml after yaml",
            vec![("manifest.yaml", &good), ("manifest.yml", &other)],
        ),
        (
            "yml before yaml",
            vec![("manifest.yml", &core), ("manifest.yaml", &good)],
        ),
        (
            "yaml before yml",
            vec![("manifest.yaml", &newer), ("manifest.yml", &good)],
        ),
        (
            "name from package.json",
            vec![("manifest.yaml", nameless), ("package.json", package_name)],
        ),
        (
            "version from package.json",
            vec![
                ("manifest.yaml", versionless),
                ("package.json", package_version),
            ],
        ),
    ] {
        let mut files = files;
        files.push(("new.txt", "x"));
        for token in &callers {
            for target in [
                "site/files?version=1.0.0",
                "site/files",
                "site/files?version=1.0.0&path=.",
            ] {
                let (status, body) = upload(&fixture.app, token, target, &files).await;
                assert_identity_refused(status, &body, case);
                assert_eq!(fixture.tree(), before, "{case}: {target}");
            }
        }
    }

    // Another spelling of the file name, which only root may send at all.
    let files = [("MANIFEST.YAML", other.as_str())];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "site/files", &files).await;
    assert_identity_refused(status, &body, "upper case file");
    assert_eq!(fixture.tree(), before);

    // A refusal holds nothing: the next upload goes through.
    let (status, body) = upload(
        &fixture.app,
        &callers[2],
        "site/files?version=1.0.0",
        &[("manifest.yaml", &good)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A higher version under the name of another app would be its default at the
/// next boot.
#[tokio::test]
async fn an_upload_with_a_newer_version_of_another_app_is_refused() {
    let fixture = boot();
    let newer = manifest("other", "9.0.0", "");
    let before = fixture.tree();
    for token in upload_callers(&fixture.app, &["site"]).await {
        for name in ["manifest.yaml", "manifest.yml"] {
            let files = [(name, newer.as_str())];
            let (status, body) = upload(&fixture.app, &token, "site/files", &files).await;
            assert_identity_refused(status, &body, name);
        }
    }
    assert_eq!(fixture.tree(), before);
    let next = load(fixture.root.path());
    assert_eq!(next.resolve_worker("other", None).unwrap().version, "1.0.0");
    assert_eq!(next.resolve_worker("site", None).unwrap().version, "1.0.0");
}

/// `@acme/api` and `acme-api` are two apps whose names give one directory.
#[tokio::test]
async fn an_upload_does_not_swap_names_that_share_a_directory() {
    for (first, second) in [("@acme/api", "acme-api"), ("acme-api", "@acme/api")] {
        let fixture = boot();
        let quoted = |name: &str| manifest(&format!("\"{name}\""), "1.0.0", "");
        let zip = zip_package(&[("manifest.yaml", &quoted(first)), ("index.ts", "")]);
        let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(fixture.user().join("acme-api").is_dir());

        // With the other app absent, and then installed next to it.
        for both in [false, true] {
            if both {
                let zip = zip_package(&[("manifest.yaml", &quoted(second)), ("index.ts", "")]);
                let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
                assert_eq!(status, StatusCode::CREATED, "{body}");
                assert!(fixture.user().join("acme-api@1.0.0").is_dir());
            }
            let before = fixture.tree();
            let next_boot = fixture.next_boot();
            let path = first.replace('/', "%2F");
            let target = format!("{path}/files?version=1.0.0");
            let swapped = quoted(second);
            let kept = quoted(first);
            let callers = upload_callers(&fixture.app, &[first]).await;
            for token in &callers {
                let files = [("manifest.yaml", swapped.as_str())];
                let (status, body) = upload(&fixture.app, token, &target, &files).await;
                assert_identity_refused(status, &body, first);
            }
            assert_eq!(fixture.tree(), before);
            // Control: its own name.
            for token in &callers {
                let files = [("manifest.yaml", kept.as_str())];
                let (status, body) = upload(&fixture.app, token, &target, &files).await;
                assert_eq!(status, StatusCode::OK, "{first}: {body}");
            }
            assert_eq!(fixture.next_boot(), next_boot);
        }
    }
    // Without a name, the load would use the one of the directory.
    let fixture = boot_with(|user| {
        let own = manifest("\"@acme/api\"", "1.0.0", "");
        write_files(&user.join("acme-api"), &[("manifest.yaml", &own)]);
    });
    let nameless = "version: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    let files = [("manifest.yaml", nameless)];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "@acme%2Fapi/files", &files).await;
    assert_identity_refused(status, &body, "directory name");
}

#[tokio::test]
async fn an_upload_that_keeps_the_name_and_the_version_is_accepted() {
    let good = manifest("site", "1.0.0", "env:\n  A: b\n");
    let other = manifest("other", "9.0.0", "");
    let nameless = "version: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    let bare = "entrypoint: index.ts\nkind: fetch\n";
    let same_package = r#"{"name":"site","version":"1.0.0"}"#;
    let other_package = r#"{"name":"other","version":"9.0.0"}"#;
    for (case, target, files) in [
        ("same manifest", "", vec![("manifest.yaml", good.as_str())]),
        // The directory is named `site`.
        ("no name", "", vec![("manifest.yaml", nameless)]),
        (
            "name and version from package.json",
            "",
            vec![("manifest.yaml", bare), ("package.json", same_package)],
        ),
        // The manifest declares both, so the load does not use package.json.
        (
            "unused package.json",
            "",
            vec![("package.json", other_package)],
        ),
        ("no manifest", "", vec![("new.txt", "x")]),
        ("subfolder", "", vec![("docs/manifest.yaml", &other)]),
        ("path=docs", "&path=docs", vec![("manifest.yaml", &other)]),
    ] {
        let fixture = boot();
        let before = fixture.next_boot();
        for token in upload_callers(&fixture.app, &["site"]).await {
            let target = format!("site/files?version=1.0.0{target}");
            let (status, body) = upload(&fixture.app, &token, &target, &files).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
        }
        assert_eq!(fixture.next_boot(), before, "{case}");
    }
}

#[tokio::test]
async fn a_manifest_that_does_not_parse_is_accepted_as_before() {
    let good = manifest("site", "1.0.0", "");
    for files in [
        vec![("manifest.yaml", "name: [")],
        vec![("package.json", "{")],
        vec![("manifest.yaml", good.as_str()), ("package.json", "{")],
    ] {
        let fixture = boot();
        for token in upload_callers(&fixture.app, &["site"]).await {
            let (status, body) =
                upload(&fixture.app, &token, "site/files?version=1.0.0", &files).await;
            assert_eq!(status, StatusCode::OK, "{files:?}: {body}");
        }
    }
    // What the manifest itself declares still counts.
    let fixture = boot();
    let other = manifest("other", "1.0.0", "");
    let files = [("manifest.yaml", other.as_str()), ("package.json", "{")];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "site/files?version=1.0.0", &files).await;
    assert_identity_refused(status, &body, "invalid package.json");
}

/// `package.json` names the app when the manifest in effect does not.
#[tokio::test]
async fn package_json_is_the_identity_where_the_load_uses_it() {
    let package =
        |name: &str, version: &str| json!({ "name": name, "version": version }).to_string();
    let bare = "entrypoint: index.ts\nkind: fetch\n";
    let fixture = boot_with(|user| {
        let own = package("bare", "1.0.0");
        write_files(
            &user.join("bare"),
            &[("manifest.yaml", bare), ("package.json", &own)],
        );
        let own = package("only", "1.0.0");
        write_files(&user.join("only"), &[("package.json", &own)]);
        // Neither file names this one: the directory does.
        write_files(&user.join("plain"), &[]);
        // Named by the manifest, in a directory with another name.
        write_files(
            &user.join("named@1.0.0"),
            &[("manifest.yaml", &manifest("named", "1.0.0", ""))],
        );
    });
    let boot_before = fixture.next_boot();
    for app in ["bare@1.0.0", "only@1.0.0", "plain@latest", "named@1.0.0"] {
        assert!(
            boot_before.iter().any(|found| found == app),
            "{boot_before:?}"
        );
    }
    let callers = upload_callers(&fixture.app, &["bare", "only", "plain", "named"]).await;
    let nameless = "version: \"1.0.0\"\nentrypoint: index.ts\n";
    let before = fixture.tree();
    for (app, files) in [
        ("bare", vec![("package.json", package("other", "1.0.0"))]),
        ("bare", vec![("package.json", package("bare", "2.0.0"))]),
        ("bare", vec![("package.json", "{}".to_string())]),
        ("only", vec![("package.json", package("other", "1.0.0"))]),
        ("only", vec![("package.json", package("only", "2.0.0"))]),
        ("plain", vec![("package.json", package("other", "latest"))]),
        ("plain", vec![("manifest.yml", nameless.to_string())]),
        ("named", vec![("manifest.yaml", nameless.to_string())]),
    ] {
        let files = files
            .iter()
            .map(|(name, text)| (*name, text.as_str()))
            .collect::<Vec<_>>();
        for token in &callers {
            let (status, body) = upload(&fixture.app, token, &format!("{app}/files"), &files).await;
            assert_identity_refused(status, &body, &format!("{app}: {files:?}"));
        }
    }
    assert_eq!(fixture.tree(), before);

    for (app, files) in [
        ("bare", vec![("package.json", package("bare", "1.0.0"))]),
        ("bare", vec![("manifest.yaml", bare.to_string())]),
        ("only", vec![("package.json", package("only", "1.0.0"))]),
        ("plain", vec![("package.json", "{}".to_string())]),
        ("plain", vec![("manifest.yaml", bare.to_string())]),
    ] {
        let files = files
            .iter()
            .map(|(name, text)| (*name, text.as_str()))
            .collect::<Vec<_>>();
        for token in &callers {
            let (status, body) = upload(&fixture.app, token, &format!("{app}/files"), &files).await;
            assert_eq!(status, StatusCode::OK, "{app}: {files:?}: {body}");
        }
    }
    assert_eq!(fixture.next_boot(), boot_before);
}

// --- B5: the hosts of the app -----------------------------------------------

#[tokio::test]
async fn an_upload_that_declares_the_host_of_another_app_is_refused_before_any_write() {
    let fixture = boot();
    // A key scoped to the app claims a free host only through its list.
    let scoped = json!({
        "name": "scoped",
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "workers": ["site"],
        "hosts": ["site.example"],
    });
    let (status, scoped) =
        call_json(&fixture.app, ROOT_KEY, "POST", "/api/admin/keys", scoped).await;
    assert_eq!(status, StatusCode::CREATED, "{scoped}");
    let callers = [
        ROOT_KEY.to_string(),
        key(&fixture.app, &["*"]).await,
        scoped["rawKey"].as_str().unwrap().to_string(),
    ];
    let with_hosts = |hosts: &str| manifest("site", "1.0.0", &format!("hosts: {hosts}\n"));
    let good = with_hosts(r#"["site.example"]"#);
    let before = fixture.tree();
    for hosts in [
        r#"["other.example"]"#,
        r#"["site.example", "OTHER.example.:443"]"#,
        // An alias the index refuses does not hide the next one.
        r#"["*.example", "other.example"]"#,
    ] {
        let bad = with_hosts(hosts);
        for files in [
            vec![("manifest.yaml", bad.as_str()), ("new.txt", "x")],
            vec![("manifest.yml", &bad)],
            vec![("manifest.yaml", &good), ("manifest.yml", &bad)],
        ] {
            for token in &callers {
                let (status, body) =
                    upload(&fixture.app, token, "site/files?version=1.0.0", &files).await;
                assert_eq!(status, StatusCode::CONFLICT, "{hosts}: {body}");
                assert_eq!(body["code"], "COLLISION", "{hosts}: {body}");
            }
        }
    }
    // The install gives the same answer.
    let newer = manifest("site", "2.0.0", "hosts: [\"other.example\"]\n");
    let zip = zip_package(&[("manifest.yaml", &newer), ("index.ts", "")]);
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "COLLISION", "{body}");
    assert_eq!(fixture.tree(), before);
    assert!(fixture.user().join("other/manifest.yaml").exists());

    // Controls: a free host, and the owner repeating its own.
    for token in &callers {
        let files = [("manifest.yaml", good.as_str())];
        let (status, body) = upload(&fixture.app, token, "site/files?version=1.0.0", &files).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let own = manifest("other", "1.0.0", "hosts: [\"other.example\"]\n");
    let files = [("manifest.yaml", own.as_str())];
    let (status, body) = upload(&fixture.app, &callers[1], "other/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// --- B7: deleting files and replacing a package ------------------------------

/// `{"deleted", "errors": [(path, code)]}` of a files delete, which always
/// answers 200.
async fn delete_files(
    app: &Router,
    token: &str,
    target: &str,
    paths: &[&str],
) -> (Vec<String>, Vec<(String, String)>) {
    let uri = format!("/api/admin/workers/{target}/files/delete");
    let (status, body) = call_json(app, token, "POST", &uri, json!({ "paths": paths })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = |value: &Value| value.as_str().unwrap().to_string();
    (
        body["deleted"]
            .as_array()
            .unwrap()
            .iter()
            .map(text)
            .collect(),
        body["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| (text(&error["path"]), text(&error["code"])))
            .collect(),
    )
}

/// Apps whose files give the identity in different ways, all in directories
/// that keep the name except `named@1.0.0`.
fn boot_for_delete() -> Fixture {
    boot_with(|user| {
        let full = |name: &str| manifest(name, "1.0.0", "");
        let package =
            |name: &str, version: &str| json!({ "name": name, "version": version }).to_string();
        for (app, files) in [
            // The other files name another app, another version, or none.
            (
                "drift",
                vec![
                    ("manifest.yaml", full("drift")),
                    ("package.json", package("free", "9.0.0")),
                ],
            ),
            (
                "newer",
                vec![
                    ("manifest.yaml", full("newer")),
                    ("package.json", package("newer", "2.0.0")),
                ],
            ),
            (
                "versionless",
                vec![
                    ("manifest.yaml", full("versionless")),
                    ("package.json", "{\"name\":\"versionless\"}".into()),
                ],
            ),
            ("alone", vec![("manifest.yaml", full("alone"))]),
            (
                "pair",
                vec![
                    ("manifest.yaml", full("pair")),
                    ("manifest.yml", full("free")),
                ],
            ),
            // `package.json` completes the manifest.
            (
                "completed",
                vec![
                    (
                        "manifest.yaml",
                        "entrypoint: index.ts\nkind: fetch\n".into(),
                    ),
                    ("package.json", package("completed", "1.0.0")),
                ],
            ),
            // Every other file gives the same identity.
            (
                "same",
                vec![
                    ("manifest.yaml", full("same")),
                    ("manifest.yml", full("same")),
                    ("package.json", package("same", "1.0.0")),
                ],
            ),
            // The directory name and `latest` are what is left without files.
            (
                "bare",
                vec![
                    ("manifest.yaml", manifest("bare", "latest", "")),
                    ("package.json", package("free", "latest")),
                ],
            ),
        ] {
            let files: Vec<_> = files
                .iter()
                .map(|(name, text)| (*name, text.as_str()))
                .collect();
            write_files(&user.join(app), &files);
            fs::create_dir(user.join(app).join("docs")).unwrap();
            fs::write(user.join(app).join("docs/manifest.yaml"), "x").unwrap();
        }
    })
}

#[tokio::test]
async fn a_delete_that_changes_the_identity_is_refused_and_keeps_the_file() {
    let fixture = boot_for_delete();
    let apps = [
        "drift",
        "newer",
        "versionless",
        "alone",
        "pair",
        "completed",
        "bare",
    ];
    let mut callers = upload_callers(&fixture.app, &apps).await;
    callers.push(session(&fixture.app, "admin").await);
    let before = fixture.tree();
    let next_boot = fixture.next_boot();
    for (app, paths) in [
        ("drift", vec!["manifest.yaml"]),
        ("newer", vec!["manifest.yaml"]),
        ("versionless", vec!["manifest.yaml"]),
        ("alone", vec!["manifest.yaml"]),
        ("pair", vec!["manifest.yaml"]),
        ("completed", vec!["package.json"]),
        ("bare", vec!["manifest.yaml"]),
        // Together, in both orders.
        ("drift", vec!["manifest.yaml", "package.json"]),
        ("drift", vec!["package.json", "manifest.yaml"]),
        ("pair", vec!["manifest.yml", "manifest.yaml"]),
        ("completed", vec!["manifest.yaml", "package.json"]),
        // Other spellings of the same file.
        ("drift", vec!["./manifest.yaml"]),
        ("drift", vec!["/manifest.yaml"]),
        ("drift", vec!["docs/.././manifest.yaml", ".//manifest.yaml"]),
        ("drift", vec!["manifest.yaml/"]),
    ] {
        for token in &callers {
            let (deleted, errors) = delete_files(&fixture.app, token, app, &paths).await;
            assert!(deleted.is_empty(), "{app}: {paths:?}: {deleted:?}");
            for (path, code) in errors {
                let expected = if path.contains("..") {
                    "FORBIDDEN"
                } else {
                    "MANIFEST_IDENTITY_CHANGED"
                };
                assert_eq!(code, expected, "{app}: {path}");
            }
            assert_eq!(fixture.tree(), before, "{app}: {paths:?}");
        }
    }
    assert_eq!(fixture.next_boot(), next_boot);

    // Escapes are not decoded: this names no file.
    let (_, errors) = delete_files(&fixture.app, ROOT_KEY, "drift", &["manifest%2Eyaml"]).await;
    assert_eq!(errors[0].1, "NOT_FOUND");
    // The version root keeps its own answer.
    let (_, errors) = delete_files(&fixture.app, ROOT_KEY, "drift", &[".", "/", "./."]).await;
    assert!(
        errors.iter().all(|(_, code)| code == "VALIDATION_ERROR"),
        "{errors:?}"
    );
    assert_eq!(fixture.tree(), before);

    // The other paths of the same call follow the contract by path.
    let paths = ["manifest.yaml", "docs", "missing.txt"];
    let (deleted, errors) = delete_files(&fixture.app, ROOT_KEY, "drift", &paths).await;
    assert_eq!(deleted, ["docs"]);
    let codes: Vec<_> = errors.iter().map(|(_, code)| code.as_str()).collect();
    assert_eq!(codes, ["MANIFEST_IDENTITY_CHANGED", "NOT_FOUND"]);
    assert_eq!(fixture.next_boot(), next_boot);
}

#[tokio::test]
async fn a_delete_that_keeps_the_identity_is_accepted() {
    for (app, paths) in [
        ("site", vec!["old.txt"]),
        ("drift", vec!["old.txt", "docs"]),
        ("drift", vec!["docs/manifest.yaml"]),
        // Not in use while the manifest declares both.
        ("drift", vec!["package.json"]),
        ("pair", vec!["manifest.yml"]),
        ("same", vec!["manifest.yaml"]),
        ("same", vec!["manifest.yaml", "manifest.yml"]),
        ("same", vec!["package.json", "manifest.yml"]),
        // Alone the manifest cannot go (see above); with `package.json` the
        // directory gives the same identity, in both orders.
        ("bare", vec!["manifest.yaml", "package.json"]),
        ("bare", vec!["package.json", "manifest.yaml"]),
    ] {
        let fixture = boot_for_delete();
        let token = key(&fixture.app, &[app]).await;
        let next_boot = fixture.next_boot();
        let (deleted, errors) = delete_files(&fixture.app, &token, app, &paths).await;
        assert_eq!(deleted, paths, "{app}: {errors:?}");
        assert!(errors.is_empty(), "{app}: {errors:?}");
        for path in &paths {
            assert!(
                !fixture.user().join(app).join(path).exists(),
                "{app}: {path}"
            );
        }
        assert_eq!(fixture.next_boot(), next_boot, "{app}: {paths:?}");
    }
}

/// The manifest was edited on disk and not indexed yet: a delete that does not
/// touch the file in effect changes nothing.
#[tokio::test]
async fn a_delete_does_not_answer_for_an_edit_already_on_disk() {
    let fixture = boot_for_delete();
    let edited = manifest("edited", "1.0.0", "");
    fs::write(fixture.user().join("pair/manifest.yaml"), edited).unwrap();
    let (deleted, errors) = delete_files(&fixture.app, ROOT_KEY, "pair", &["manifest.yml"]).await;
    assert_eq!(deleted, ["manifest.yml"], "{errors:?}");
}

/// A manifest that does not parse gives no identity; removing it uncovers the
/// next file.
#[tokio::test]
async fn deleting_a_manifest_that_does_not_parse_keeps_the_identity_too() {
    let fixture = boot_for_delete();
    for app in ["drift", "same"] {
        let files = [("manifest.yaml", "name: [")];
        if app == "same" {
            // Two manifests: only an edit on disk leaves it like this.
            fs::write(fixture.user().join("same/manifest.yaml"), files[0].1).unwrap();
            continue;
        }
        let (status, body) = upload(&fixture.app, ROOT_KEY, &format!("{app}/files"), &files).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (_, errors) = delete_files(&fixture.app, ROOT_KEY, "drift", &["manifest.yaml"]).await;
    assert_eq!(errors[0].1, "MANIFEST_IDENTITY_CHANGED");
    let (deleted, _) = delete_files(&fixture.app, ROOT_KEY, "same", &["manifest.yaml"]).await;
    assert_eq!(deleted, ["manifest.yaml"]);
    assert!(fixture.next_boot().contains(&"same@1.0.0".to_string()));
}

/// Files an operator linked inside the version count as the manifest.
#[cfg(unix)]
#[tokio::test]
async fn deleting_what_a_linked_manifest_points_at_is_refused() {
    use std::os::unix::fs::symlink;
    let fixture = boot_with(|user| {
        let dir = user.join("linked");
        write_files(&dir, &[("package.json", "{\"name\":\"free\"}")]);
        fs::create_dir(dir.join("conf")).unwrap();
        fs::write(dir.join("conf/app.yaml"), manifest("linked", "1.0.0", "")).unwrap();
        symlink("conf/app.yaml", dir.join("manifest.yaml")).unwrap();
        symlink(".", dir.join("self")).unwrap();
    });
    let before = fixture.tree_without_links();
    for path in [
        "conf",
        "conf/app.yaml",
        "manifest.yaml",
        "self/manifest.yaml",
    ] {
        let (deleted, errors) = delete_files(&fixture.app, ROOT_KEY, "linked", &[path]).await;
        assert!(deleted.is_empty(), "{path}");
        assert_eq!(errors[0].1, "MANIFEST_IDENTITY_CHANGED", "{path}");
    }
    assert_eq!(fixture.tree_without_links(), before);
    let (deleted, _) = delete_files(&fixture.app, ROOT_KEY, "linked", &["self"]).await;
    assert_eq!(deleted, ["self"]);
}

/// An install moves the package into a directory: without a name of its own,
/// the package would load under the name of that directory.
#[tokio::test]
async fn an_install_that_the_next_load_would_rename_is_refused_before_any_write() {
    let fixture = boot_with(|user| {
        let draft = manifest("draft", "1.0.0", "visibility: internal\n");
        write_files(&user.join("draft@1.0.0"), &[("manifest.yaml", &draft)]);
    });
    let (status, body) = upload(&fixture.app, ROOT_KEY, "draft/files", &[("note.txt", "x")]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].as_str().unwrap().to_string();
    let named = |name: &str, version: &str, extra: &str| {
        let text = manifest(name, version, extra);
        zip_package(&[("manifest.yaml", &text), ("index.ts", "")])
    };
    let nameless = |version: &str, extra: &str| {
        let text = format!("version: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}");
        zip_package(&[("manifest.yaml", &text), ("index.ts", "")])
    };
    let internal = "visibility: internal\n";
    let before = fixture.tree();
    for (query, hint, zip) in [
        ("?force=true", "draft.zip", nameless("1.0.0", internal)),
        // `site` exists, so version 2.0.0 goes to `site@2.0.0`.
        ("", "site.zip", nameless("2.0.0", "")),
    ] {
        let uri = format!("/api/admin/workers/install{query}");
        let headers = [
            ("x-edger-package-name", hint),
            ("x-edger-expected-revision", revision.as_str()),
        ];
        let (status, body) = call(&fixture.app, ROOT_KEY, "POST", &uri, &headers, zip).await;
        assert_identity_refused(status, &body, hint);
        assert_eq!(fixture.tree(), before, "{hint}");
    }
    // Controls: the same packages with a name, and a first install without one.
    for (query, hint, zip) in [
        (
            "?force=true",
            "draft.zip",
            named("draft", "1.0.0", internal),
        ),
        ("", "site.zip", named("site", "2.0.0", "")),
        ("", "fresh.zip", nameless("1.0.0", "")),
    ] {
        let uri = format!("/api/admin/workers/install{query}");
        let headers = [
            ("x-edger-package-name", hint),
            ("x-edger-expected-revision", revision.as_str()),
        ];
        let (status, body) = call(&fixture.app, ROOT_KEY, "POST", &uri, &headers, zip).await;
        assert!(status.is_success(), "{hint}: {status} {body}");
    }
    let next_boot = fixture.next_boot();
    for app in ["draft@1.0.0", "site@1.0.0", "site@2.0.0", "fresh@1.0.0"] {
        assert!(
            next_boot.iter().any(|found| found == app),
            "{app}: {next_boot:?}"
        );
    }
}

// --- EDG-109: what a version-root manifest may claim --------------------------

/// `(rule, manifest of `name`, code)` for each claim no app may make, plus the
/// `release` command, which only root may declare.
fn refused_claims(name: &str) -> Vec<(&'static str, String, StatusCode, &'static str)> {
    let with = |extra: &str| manifest(name, "1.0.0", extra);
    vec![
        (
            "name",
            manifest("free", "1.0.0", ""),
            StatusCode::BAD_REQUEST,
            "MANIFEST_IDENTITY_CHANGED",
        ),
        (
            "version",
            manifest(name, "7.0.0", ""),
            StatusCode::BAD_REQUEST,
            "MANIFEST_IDENTITY_CHANGED",
        ),
        (
            "base",
            with("base: /cpanel\n"),
            StatusCode::BAD_REQUEST,
            "CORE_NAME_RESERVED",
        ),
        (
            "reserved host",
            with("hosts: [\"console.example\"]\n"),
            StatusCode::FORBIDDEN,
            "HOST_RESERVED",
        ),
        (
            "host of another app",
            with("hosts: [\"other.example\"]\n"),
            StatusCode::CONFLICT,
            "COLLISION",
        ),
        (
            "release",
            with("release: \"true\"\n"),
            StatusCode::FORBIDDEN,
            "RELEASE_REQUIRES_ROOT",
        ),
    ]
}

const CODE: (&str, &str) = ("index.ts", "export default () => new Response();");

/// The rules hold for the only manifest and for a second one beside it.
#[tokio::test]
async fn install_checks_every_root_manifest_before_any_write() {
    let fixture = boot();
    let callers = upload_callers(&fixture.app, &["shop"]).await;
    let before = fixture.tree();
    let good = manifest("shop", "1.0.0", "");
    for (rule, bad, status, code) in refused_claims("shop") {
        let mut packages = vec![
            vec![
                ("manifest.yaml", good.as_str()),
                ("manifest.yml", &bad),
                CODE,
            ],
            vec![("manifest.yml", &bad), ("manifest.yaml", &good), CODE],
            vec![("manifest.yaml", &good), ("Manifest.yml", &bad), CODE],
        ];
        // Alone, another name or version is just another package.
        if code != "MANIFEST_IDENTITY_CHANGED" {
            packages.push(vec![("manifest.yaml", &bad), CODE]);
            packages.push(vec![("manifest.yml", &bad), CODE]);
        }
        for files in packages {
            for (caller, token) in callers.iter().enumerate() {
                // Root may declare the command; two manifests are still refused.
                let root_release = caller == 0 && rule == "release";
                if root_release && files.len() == 2 {
                    continue;
                }
                for query in ["", "?staged=true"] {
                    let (got, body) =
                        install(&fixture.app, token, query, zip_package(&files)).await;
                    let expected = if root_release {
                        (StatusCode::BAD_REQUEST, "DEPLOY_INVALID_PACKAGE")
                    } else {
                        (status, code)
                    };
                    assert_eq!(got, expected.0, "{rule}: {files:?}: {body}");
                    assert_eq!(body["code"], expected.1, "{rule}: {files:?}: {body}");
                    assert_eq!(fixture.tree(), before, "{rule}: {files:?}");
                }
            }
        }
    }
    // Controls: one manifest without those claims, and `release` from root.
    let zip = zip_package(&[("manifest.yml", &good), CODE]);
    let (status, body) = install(&fixture.app, &callers[2], "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let release = manifest("shop", "2.0.0", "release: \"true\"\n");
    let zip = zip_package(&[("manifest.yaml", &release), CODE]);
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let package = r#"{"name":"shop","version":"3.0.0"}"#;
    let zip = zip_package(&[("package.json", package), CODE]);
    let (status, body) = install(&fixture.app, &callers[2], "", zip).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn upload_checks_every_root_manifest_before_any_write() {
    let fixture = boot();
    let callers = upload_callers(&fixture.app, &["site"]).await;
    let before = fixture.tree();
    let good = manifest("site", "1.0.0", "");
    for (rule, bad, status, code) in refused_claims("site") {
        for files in [
            vec![("manifest.yaml", bad.as_str()), ("new.txt", "x")],
            vec![("manifest.yml", &bad)],
            vec![("manifest.yaml", &good), ("manifest.yml", &bad)],
            vec![("manifest.yml", &bad), ("manifest.yaml", &good)],
        ] {
            for (caller, token) in callers.iter().enumerate() {
                let (got, body) = upload(&fixture.app, token, "site/files", &files).await;
                if caller == 0 && rule == "release" {
                    // Root may declare it, in the one manifest of the app.
                    if files[0].0 == "manifest.yaml" && files.len() == 2 && files[1].0 == "new.txt"
                    {
                        assert_eq!(got, StatusCode::OK, "{body}");
                        let files = [("manifest.yaml", good.as_str())];
                        let (got, body) = upload(&fixture.app, token, "site/files", &files).await;
                        assert_eq!(got, StatusCode::OK, "{body}");
                    } else {
                        assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{body}");
                    }
                    continue;
                }
                assert_eq!(got, status, "{rule}: {files:?}: {body}");
                assert_eq!(body["code"], code, "{rule}: {files:?}: {body}");
            }
        }
        if rule != "release" {
            assert_eq!(fixture.tree(), before, "{rule}");
        }
    }
}

/// Apps already on disk with a second manifest load by the first one, and
/// removing the first is judged by what the second claims.
#[tokio::test]
async fn delete_checks_the_manifest_that_takes_effect() {
    let claims = refused_claims("pair");
    for (rule, bad, _, code) in &claims {
        let fixture = boot_with(|user| {
            let good = manifest("pair", "1.0.0", "");
            let files = [("manifest.yaml", good.as_str()), ("manifest.yml", bad)];
            write_files(&user.join("pair"), &files);
        });
        let next_boot = fixture.next_boot();
        assert!(next_boot.contains(&"pair@1.0.0".to_string()), "{rule}");
        let before = fixture.tree();
        let root_may = *rule == "release";
        let mut callers = upload_callers(&fixture.app, &["pair"]).await;
        callers.reverse();
        for (index, token) in callers.iter().enumerate() {
            let root = index == 2;
            for paths in [vec!["manifest.yaml"], vec!["old.txt", "./manifest.yaml"]] {
                if root && root_may || paths.len() == 2 && index != 0 {
                    continue;
                }
                let (deleted, errors) = delete_files(&fixture.app, token, "pair", &paths).await;
                assert!(
                    !deleted.iter().any(|path| path.contains("manifest")),
                    "{rule}"
                );
                assert_eq!(errors[0].1, *code, "{rule}: {paths:?}");
                assert!(fixture.user().join("pair/manifest.yaml").is_file());
                if paths.len() == 1 && index == 0 {
                    assert_eq!(fixture.tree(), before, "{rule}");
                }
            }
        }
        if root_may {
            let paths = ["manifest.yaml"];
            let (deleted, errors) = delete_files(&fixture.app, ROOT_KEY, "pair", &paths).await;
            assert_eq!(deleted, paths, "{errors:?}");
        }
        assert_eq!(fixture.next_boot(), next_boot, "{rule}");
    }
}

/// What root declared stays when another credential changes other files.
#[tokio::test]
async fn a_change_that_keeps_the_manifest_does_not_judge_its_claims() {
    let fixture = boot_with(|user| {
        let release = manifest("tool", "1.0.0", "release: \"true\"\n");
        let files = [("manifest.yaml", release.as_str()), ("package.json", "{}")];
        write_files(&user.join("tool"), &files);
        fs::write(user.join("tool/.edger-release"), "released\n").unwrap();
    });
    let token = key(&fixture.app, &["tool"]).await;
    for files in [
        [("new.txt", "x")],
        [("package.json", r#"{"dependencies":{}}"#)],
    ] {
        let (status, body) = upload(&fixture.app, &token, "tool/files", &files).await;
        assert_eq!(status, StatusCode::OK, "{files:?}: {body}");
    }
    let paths = ["new.txt", "package.json"];
    let (deleted, errors) = delete_files(&fixture.app, &token, "tool", &paths).await;
    assert_eq!(deleted, paths, "{errors:?}");
}

fn assert_two_manifests_refused(status: StatusCode, body: &Value, case: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {body}");
    assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{case}: {body}");
}

#[tokio::test]
async fn a_package_with_two_root_manifests_is_refused() {
    let fixture = boot_with(|user| {
        let draft = manifest("draft", "1.0.0", "visibility: internal\n");
        write_files(&user.join("draft"), &[("manifest.yaml", &draft)]);
    });
    let files = [("note.txt", "x")];
    let (_, body) = upload(&fixture.app, ROOT_KEY, "draft/files", &files).await;
    let revision = body["revision"].as_str().unwrap().to_string();
    let callers = upload_callers(&fixture.app, &["shop", "draft"]).await;
    let before = fixture.tree();
    let public = manifest("shop", "1.0.0", "");
    let draft = manifest("draft", "1.0.0", "visibility: internal\n");
    let utf16: Vec<u8> = "\u{feff}name: shop\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    for (query, first) in [
        ("", &public),
        ("?staged=true", &public),
        ("?force=true", &draft),
    ] {
        let large = format!("{first}# {}\n", "x".repeat(1024 * 1024));
        for (case, name, second) in [
            ("same", "manifest.yml", first.as_bytes()),
            ("invalid", "manifest.yml", b"name: [".as_slice()),
            ("utf-16", "manifest.yml", &utf16),
            ("large", "manifest.yml", large.as_bytes()),
            ("upper case", "Manifest.yml", first.as_bytes()),
        ] {
            let code = CODE.1.as_bytes();
            for files in [
                vec![
                    ("manifest.yaml", first.as_bytes()),
                    (name, second),
                    ("index.ts", code),
                ],
                // Wrapped in a folder.
                vec![
                    ("pkg/manifest.yaml", first.as_bytes()),
                    (&*format!("pkg/{name}"), second),
                    ("pkg/index.ts", code),
                ],
            ] {
                for token in &callers {
                    let uri = format!("/api/admin/workers/install{query}");
                    let headers = [("x-edger-expected-revision", revision.as_str())];
                    let zip = zip_bytes(&files);
                    let (status, body) =
                        call(&fixture.app, token, "POST", &uri, &headers, zip).await;
                    let case = format!("{case} {query}");
                    assert_two_manifests_refused(status, &body, &case);
                    let message = body["message"].as_str().unwrap();
                    assert!(message.contains("keep only one"), "{case}: {message}");
                    assert_eq!(fixture.tree(), before, "{case}");
                }
            }
        }
    }

    // A link in the archive is written as a file, so it counts; a directory
    // with the name of a manifest is not one.
    for (link, accepted) in [(true, false), (false, true)] {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, text) in [("manifest.yaml", public.as_str()), CODE] {
            writer.start_file(name, options).unwrap();
            writer.write_all(text.as_bytes()).unwrap();
        }
        if link {
            writer
                .add_symlink("manifest.yml", "index.ts", options)
                .unwrap();
        } else {
            writer.add_directory("manifest.yml", options).unwrap();
        }
        writer.finish().unwrap();
        let (status, body) = install(&fixture.app, &callers[2], "", cursor.into_inner()).await;
        if accepted {
            assert_eq!(status, StatusCode::CREATED, "{body}");
        } else {
            assert_two_manifests_refused(status, &body, "link");
            assert_eq!(fixture.tree(), before);
        }
    }
}

#[tokio::test]
async fn an_upload_does_not_leave_two_root_manifests() {
    let fixture = boot_with(|user| {
        let both = manifest("both", "1.0.0", "");
        let files = [("manifest.yaml", both.as_str()), ("manifest.yml", &both)];
        write_files(&user.join("both"), &files);
    });
    let callers = upload_callers(&fixture.app, &["site", "both"]).await;
    let good = manifest("site", "1.0.0", "");
    let both = manifest("both", "1.0.0", "");
    let before = fixture.tree();
    let next_boot = fixture.next_boot();
    for (target, files) in [
        ("site/files", vec![("manifest.yml", good.as_str())]),
        ("site/files?path=.", vec![("manifest.yml", &good)]),
        ("site/files", vec![("manifest.yml", "name: [")]),
        (
            "site/files",
            vec![("manifest.yaml", &good), ("manifest.yml", &good)],
        ),
        // Already on disk with two: a new manifest waits for the other to go.
        ("both/files", vec![("manifest.yaml", &both)]),
    ] {
        for token in &callers {
            let (status, body) = upload(&fixture.app, token, target, &files).await;
            assert_two_manifests_refused(status, &body, target);
        }
    }
    // An empty manifest declares no version, which is another identity.
    let files = [("manifest.yml", "")];
    let (status, body) = upload(&fixture.app, &callers[2], "site/files", &files).await;
    assert_identity_refused(status, &body, "empty");
    let zip = zip_package(&[("manifest.yaml", &good), ("manifest.yml", ""), CODE]);
    let (status, body) = install(&fixture.app, &callers[2], "?staged=true", zip).await;
    assert_identity_refused(status, &body, "empty");
    let files = [("Manifest.yml", good.as_str())];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "site/files", &files).await;
    assert_two_manifests_refused(status, &body, "upper case");
    assert_eq!(fixture.tree(), before);

    // Other files of that app, and the manifest once it is the only one.
    let token = &callers[2];
    let files = [("new.txt", "x"), ("docs/manifest.yml", "x")];
    let (status, body) = upload(&fixture.app, token, "both/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (deleted, _) = delete_files(&fixture.app, token, "both", &["manifest.yaml"]).await;
    assert_eq!(deleted, ["manifest.yaml"]);
    let files = [("manifest.yml", both.as_str())];
    let (status, body) = upload(&fixture.app, token, "both/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // One for the other: `package.json` keeps the identity in between.
    let files = [("package.json", r#"{"name":"site","version":"1.0.0"}"#)];
    let (status, body) = upload(&fixture.app, token, "site/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (deleted, _) = delete_files(&fixture.app, token, "site", &["manifest.yaml"]).await;
    assert_eq!(deleted, ["manifest.yaml"]);
    let files = [("manifest.yml", good.as_str())];
    let (status, body) = upload(&fixture.app, token, "site/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.next_boot(), next_boot);
}

/// A second manifest an operator linked is judged by the file it points at.
#[cfg(unix)]
#[tokio::test]
async fn delete_checks_a_linked_manifest_that_takes_effect() {
    let fixture = boot_with(|user| {
        let dir = user.join("linked");
        let good = manifest("linked", "1.0.0", "");
        write_files(&dir, &[("manifest.yaml", &good)]);
        let release = manifest("linked", "1.0.0", "release: \"true\"\n");
        fs::write(dir.join("alt.yaml"), release).unwrap();
        std::os::unix::fs::symlink("alt.yaml", dir.join("manifest.yml")).unwrap();
        // Not a file, so never a manifest.
        let dir = user.join("folder");
        let good = manifest("folder", "1.0.0", "");
        write_files(&dir, &[("manifest.yaml", &good)]);
        fs::create_dir(dir.join("manifest.yml")).unwrap();
    });
    let token = key(&fixture.app, &["linked", "folder"]).await;
    let (deleted, errors) = delete_files(&fixture.app, &token, "linked", &["manifest.yaml"]).await;
    assert!(deleted.is_empty());
    assert_eq!(errors[0].1, "RELEASE_REQUIRES_ROOT");
    let files = [("manifest.yaml", &*manifest("folder", "1.0.0", ""))];
    let (status, body) = upload(&fixture.app, &token, "folder/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A failed change puts back what was there, whatever it claims.
#[tokio::test]
async fn a_rollback_restores_an_app_that_breaks_the_rules() {
    let fixture = boot_with(|user| {
        let claims = "visibility: internal\nhosts: [\"console.example\"]\n";
        let first = manifest("draft", "1.0.0", claims);
        let second = manifest("free", "2.0.0", "release: \"true\"\n");
        let files = [("manifest.yaml", first.as_str()), ("manifest.yml", &second)];
        write_files(&user.join("draft"), &files);
    });
    let token = key(&fixture.app, &["draft"]).await;
    let files = [("note.txt", "x")];
    let (status, body) = upload(&fixture.app, &token, "draft/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].as_str().unwrap().to_string();
    let dir = fixture.user().join("draft");
    let before = tree(&dir);

    let health = "visibility: internal\nhealthCheck:\n  path: /health\n  mode: on-deploy\n";
    let unhealthy = manifest("draft", "1.0.0", health);
    let zip = zip_package(&[("manifest.yaml", &unhealthy), CODE, ("unhealthy.txt", "")]);
    let uri = "/api/admin/workers/install?force=true";
    let headers = [("x-edger-expected-revision", revision.as_str())];
    let (status, body) = call(&fixture.app, &token, "POST", uri, &headers, zip).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "DEPLOY_HEALTH_CHECK_FAILED", "{body}");
    assert_eq!(tree(&dir), before);

    // The second entry needs a directory where there is a file.
    let files = [("first.txt", "x"), ("index.ts/x", "x")];
    let (status, body) = upload(&fixture.app, &token, "draft/files", &files).await;
    assert!(!status.is_success(), "{body}");
    assert_eq!(tree(&dir), before);
}

#[tokio::test]
async fn the_install_refusal_says_to_declare_the_name() {
    let fixture = boot();
    let nameless = "version: \"2.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    let uri = "/api/admin/workers/install";
    let headers = [("x-edger-package-name", "site.zip")];
    let zip = zip_package(&[("manifest.yaml", nameless), CODE]);
    let (status, body) = call(&fixture.app, ROOT_KEY, "POST", uri, &headers, zip).await;
    assert_identity_refused(status, &body, "nameless");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.ends_with("declare name in manifest.yaml or package.json"),
        "{message}"
    );
}

/// Whatever `package.json` is, the manifest that takes effect is judged.
#[tokio::test]
async fn delete_checks_the_manifest_with_any_package_json() {
    for (rule, bad, _, code) in refused_claims("pair") {
        for package in ["{", "", "[]", "{\"name\": 1}"] {
            let fixture = boot_with(|user| {
                let good = manifest("pair", "1.0.0", "");
                let files = [("manifest.yaml", good.as_str()), ("manifest.yml", &bad)];
                write_files(&user.join("pair"), &files);
            });
            let next_boot = fixture.next_boot();
            let token = key(&fixture.app, &["pair"]).await;
            let case = format!("{rule}: {package:?}");
            let files = [("package.json", package)];
            let (status, body) = upload(&fixture.app, &token, "pair/files", &files).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            for paths in [vec!["manifest.yaml"], vec!["package.json", "manifest.yaml"]] {
                let (deleted, errors) = delete_files(&fixture.app, &token, "pair", &paths).await;
                assert!(deleted.is_empty(), "{case}: {deleted:?}");
                assert!(
                    errors.iter().all(|(_, got)| got == code),
                    "{case}: {errors:?}"
                );
            }
            // Both ways out of the invalid file leave the app as it was.
            let files = [("package.json", "{}")];
            let (status, body) = upload(&fixture.app, &token, "pair/files", &files).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            let (deleted, errors) =
                delete_files(&fixture.app, &token, "pair", &["package.json"]).await;
            assert_eq!(deleted, ["package.json"], "{case}: {errors:?}");
            assert_eq!(fixture.next_boot(), next_boot, "{case}");
        }
    }
}

/// The same for what only an operator puts there.
#[cfg(unix)]
#[tokio::test]
async fn delete_checks_the_manifest_with_an_unreadable_or_linked_package_json() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for kind in ["unreadable", "directory", "dangling link", "link"] {
        let fixture = boot_with(|user| {
            let good = manifest("pair", "1.0.0", "");
            let bad = manifest("pair", "1.0.0", "release: \"true\"\n");
            let dir = user.join("pair");
            write_files(&dir, &[("manifest.yaml", &good), ("manifest.yml", &bad)]);
            fs::write(dir.join("other.json"), "{").unwrap();
        });
        let dir = fixture.user().join("pair");
        let package = dir.join("package.json");
        match kind {
            "unreadable" => {
                fs::write(&package, "{}").unwrap();
                fs::set_permissions(&package, fs::Permissions::from_mode(0o000)).unwrap();
            }
            "directory" => fs::create_dir(&package).unwrap(),
            "dangling link" => symlink("missing.json", &package).unwrap(),
            _ => symlink("other.json", &package).unwrap(),
        }
        let token = key(&fixture.app, &["pair"]).await;
        let (deleted, errors) =
            delete_files(&fixture.app, &token, "pair", &["manifest.yaml"]).await;
        assert!(deleted.is_empty(), "{kind}");
        assert_eq!(errors[0].1, "RELEASE_REQUIRES_ROOT", "{kind}");
    }
}

/// A manifest that cannot be judged does not take effect through a delete, and
/// one already in effect keeps the files its identity may come from.
#[tokio::test]
async fn a_manifest_that_does_not_parse_does_not_open_the_way() {
    let fixture = boot_with(|user| {
        let good = manifest("pair", "1.0.0", "");
        let files = [
            ("manifest.yaml", good.as_str()),
            ("manifest.yml", "name: ["),
        ];
        write_files(&user.join("pair"), &files);
        let good = manifest("lone", "1.0.0", "");
        let files = [("manifest.yaml", good.as_str()), ("package.json", "{}")];
        write_files(&user.join("lone"), &files);
    });
    let broken = fixture.user().join("lone/manifest.yaml");
    fs::write(&broken, "name: [").unwrap();
    let before = fixture.tree();
    let callers = upload_callers(&fixture.app, &["pair", "lone"]).await;
    for token in &callers {
        for (app, path) in [("pair", "manifest.yaml"), ("lone", "package.json")] {
            let (deleted, errors) = delete_files(&fixture.app, token, app, &[path]).await;
            assert!(deleted.is_empty(), "{app}");
            assert_eq!(errors[0].1, "PARSE_ERROR", "{app}");
        }
        let files = [("package.json", r#"{"name":"free"}"#)];
        let (status, body) = upload(&fixture.app, token, "lone/files", &files).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "PARSE_ERROR", "{body}");
        assert_eq!(fixture.tree(), before);
    }
    // Ordinary files and the repair are still open.
    let token = &callers[2];
    let good = manifest("lone", "1.0.0", "");
    for files in [
        vec![("new.txt", "x")],
        vec![("manifest.yaml", good.as_str()), ("package.json", "{}")],
    ] {
        let (status, body) = upload(&fixture.app, token, "lone/files", &files).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let paths = ["manifest.yml", "old.txt"];
    let (deleted, errors) = delete_files(&fixture.app, token, "pair", &paths).await;
    assert_eq!(deleted, paths, "{errors:?}");
}

#[tokio::test]
async fn ordinary_files_change_beside_an_invalid_package_json() {
    let fixture = boot();
    let token = key(&fixture.app, &["site"]).await;
    for files in [
        [("package.json", "{")],
        [("new.txt", "x")],
        [("docs/a.txt", "x")],
    ] {
        let (status, body) = upload(&fixture.app, &token, "site/files", &files).await;
        assert_eq!(status, StatusCode::OK, "{files:?}: {body}");
    }
    let paths = ["old.txt", "new.txt", "docs", "package.json"];
    let (deleted, errors) = delete_files(&fixture.app, &token, "site", &paths).await;
    assert_eq!(deleted, paths, "{errors:?}");
}

// --- EDG-109: a version whose release has not finished -------------------------

/// The callers that are not root get the refusal for any path of `app`, and
/// nothing changes.
async fn assert_files_are_locked(fixture: &Fixture, app: &str, callers: &[String]) {
    let before = fixture.tree();
    for token in callers {
        for (target, files) in [
            ("files", [("run.sh", "exit 0")]),
            ("files", [("docs/a.txt", "x")]),
            ("files?path=docs", [("a.txt", "x")]),
            ("files", [("package.json", "{}")]),
        ] {
            let target = format!("{app}/{target}");
            let (status, body) = upload(&fixture.app, token, &target, &files).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{target}: {body}");
            assert_eq!(body["code"], "RELEASE_REQUIRES_ROOT", "{target}: {body}");
        }
        for path in ["run.sh", "docs/readme.txt", "missing.txt"] {
            let uri = format!("/api/admin/workers/{app}/files/delete");
            let body = json!({ "paths": [path] });
            let (status, body) = call_json(&fixture.app, token, "POST", &uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            assert_eq!(body["code"], "RELEASE_REQUIRES_ROOT", "{path}: {body}");
        }
    }
    assert_eq!(fixture.tree(), before);
}

async fn assert_files_are_open(fixture: &Fixture, app: &str, callers: &[String]) {
    for token in callers {
        let files = [("run.sh", "exit 0"), ("docs/readme.txt", "x")];
        let (status, body) = upload(&fixture.app, token, &format!("{app}/files"), &files).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (deleted, errors) = delete_files(&fixture.app, token, app, &["docs"]).await;
        assert_eq!(deleted, ["docs"], "{errors:?}");
    }
}

fn write_job(user: &Path, extra: &str) {
    let text = manifest("job", "1.0.0", extra);
    let files = [("manifest.yaml", text.as_str()), ("run.sh", "exit 0")];
    write_files(&user.join("job"), &files);
    fs::create_dir(user.join("job/docs")).unwrap();
    fs::write(user.join("job/docs/readme.txt"), "x").unwrap();
}

async fn job_callers(app: &Router) -> Vec<String> {
    vec![
        key(app, &["job"]).await,
        key(app, &["*"]).await,
        session(app, "operator").await,
        session(app, "admin").await,
    ]
}

const RELEASE: &str = "release: sh run.sh\n";

#[tokio::test]
async fn only_root_changes_files_while_the_release_is_pending() {
    let fixture = boot_with(|user| write_job(user, RELEASE));
    let callers = job_callers(&fixture.app).await;
    assert_files_are_locked(&fixture, "job", &callers).await;
    assert_files_are_open(&fixture, "job", &[ROOT_KEY.to_string()]).await;

    // The rescan runs the command and leaves the marker.
    let uri = "/api/admin/workers/rescan";
    let body = json!({ "dryRun": false });
    let (status, body) = call_json(&fixture.app, ROOT_KEY, "POST", uri, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(fixture.user().join("job/.edger-release").is_file());
    assert_files_are_open(&fixture, "job", &callers).await;
    // An app without the command was never locked.
    assert_files_are_open(&fixture, "site", &callers[1..]).await;
}

/// The next boot runs the command of the manifest on disk, and a rescan the
/// one of the index: either of them is enough.
#[tokio::test]
async fn a_pending_release_counts_on_disk_and_in_the_index() {
    let fixture = boot_with(|user| write_job(user, ""));
    let callers = job_callers(&fixture.app).await;
    assert_files_are_open(&fixture, "job", &callers).await;
    let release = manifest("job", "1.0.0", RELEASE);
    let files = [
        ("manifest.yaml", release.as_str()),
        ("docs/readme.txt", "x"),
    ];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "job/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_files_are_locked(&fixture, "job", &callers).await;
    let plain = manifest("job", "1.0.0", "");
    let files = [("manifest.yaml", plain.as_str())];
    let (status, body) = upload(&fixture.app, ROOT_KEY, "job/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_files_are_open(&fixture, "job", &callers).await;

    let fixture = boot_with(|user| write_job(user, RELEASE));
    let callers = job_callers(&fixture.app).await;
    let (status, body) = upload(&fixture.app, ROOT_KEY, "job/files", &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_files_are_locked(&fixture, "job", &callers).await;
}

/// The check runs with the slot of the version, which a running release holds.
#[tokio::test]
async fn a_running_release_keeps_the_files_busy() {
    let fixture = boot_with(|user| {
        write_job(
            user,
            "release: touch started; while [ -f started ] && [ ! -f go ]; do sleep 0.05; done\n",
        );
    });
    let token = key(&fixture.app, &["job"]).await;
    let dir = fixture.user().join("job");
    let app = fixture.app.clone();
    let rescan = tokio::spawn(async move {
        let uri = "/api/admin/workers/rescan";
        call_json(&app, ROOT_KEY, "POST", uri, json!({ "dryRun": false })).await
    });
    for _ in 0..200 {
        if dir.join("started").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(dir.join("started").exists());
    let files = [("run.sh", "exit 1")];
    for caller in [ROOT_KEY, &token] {
        let (status, body) = upload(&fixture.app, caller, "job/files", &files).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "DEPLOY_IN_PROGRESS", "{body}");
    }
    fs::write(dir.join("go"), "").unwrap();
    let (status, body) = rescan.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_files_are_open(&fixture, "job", &[token]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_manifest_that_cannot_be_read_does_not_open_the_files() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = boot_with(|user| write_job(user, ""));
    let token = key(&fixture.app, &["job"]).await;
    let path = fixture.user().join("job/manifest.yaml");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&path).is_ok() {
        return; // This user reads any file.
    }
    let files = [("run.sh", "exit 0")];
    let (status, body) = upload(&fixture.app, &token, "job/files", &files).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "MANIFEST_IO", "{body}");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_files_are_open(&fixture, "job", &[token]).await;
}
