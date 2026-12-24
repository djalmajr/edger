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
        Box::new(NamedIsolate(format!(
            "app:{}@{}",
            worker_ref.name, worker_ref.version
        )))
    }
}

struct NamedIsolate(String);

#[async_trait::async_trait]
impl Isolate for NamedIsolate {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: 200,
            headers: Vec::new(),
            body: Some(bytes::Bytes::from(self.0.clone())),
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
        ReservedHosts::parse("").unwrap(),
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
    fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
    for (name, contents) in files {
        fs::write(dir.join(name), contents).unwrap();
    }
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

/// `(method, path)` of every write route the Admin API router declares.
fn declared_write_routes() -> Vec<(&'static str, String)> {
    let source = include_str!("../src/admin_api.rs");
    let router = source.split("pub fn router(").nth(1).unwrap();
    let router = router.split("\n}\n").next().unwrap();
    let mut routes = Vec::new();
    for declaration in router.split(".route(").skip(1) {
        let path = declaration.split('"').nth(1).unwrap();
        for (call, method) in [
            ("post(", "POST"),
            ("put(", "PUT"),
            ("patch(", "PATCH"),
            ("delete(", "DELETE"),
            ("any(", "POST"),
        ] {
            if declaration.contains(call) {
                routes.push((method, path.to_string()));
            }
        }
    }
    routes
}

/// Write routes that do not change one app named in the path: the ones that
/// take the name elsewhere have their own test here, the others change no app
/// or only call it. A new route has to be added here or carry `{name}`.
const ROUTES_WITHOUT_AN_APP_CHANGE: [&str; 17] = [
    // Own tests: `package_install_*` and `routing_policy_*`.
    "/api/admin/workers/install",
    "/api/admin/routing-policy",
    // Re-reads what is already on disk.
    "/api/admin/workers/rescan",
    // Call the app.
    "/api/admin/workers/{name}/invoke",
    "/api/admin/workers/{name}/invoke/{*path}",
    "/api/admin/workers/{name}/health-check",
    // Keys, users and sessions.
    "/api/admin/keys",
    "/api/admin/keys/{id}",
    "/api/admin/keys/{id}/revoke",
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
        .replace("{secret}", "API_TOKEN");
    assert!(!path.contains('{'), "unknown parameter in {path}");
    let versioned = !path.contains("/database") && !path.contains("/secrets");
    format!("{path}{}", if versioned { "?version=1.0.0" } else { "" })
}

/// A body the route accepts, so that only the rule can refuse the call.
fn body_for(path: &str) -> Vec<u8> {
    if path.ends_with("/files") {
        return zip_package(&[("new.txt", "x")]);
    }
    let body = if path.ends_with("/files/delete") {
        json!({ "paths": ["index.ts"] })
    } else if path.contains("/secrets/") {
        json!({ "value": "v" })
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
        "DELETE {name}/secrets/{secret}",
        "POST {name}/database/backup",
        "POST {name}/disable",
        "POST {name}/enable",
        "POST {name}/files",
        "POST {name}/files/delete",
        "POST {name}/promote",
        "POST {name}/recycle",
        "PUT {name}/database",
        "PUT {name}/secrets/{secret}",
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
            // Not wired in this fixture (sqld), or refused for a core app
            // whoever asks (files, delete); the others succeed.
            let core = CORE_APPS.contains(&name);
            let database = path.contains("/database");
            let read_only = core && (path.contains("/files") || path.ends_with("{name}"));
            let last_version = core && path.ends_with("/disable");
            // The secret was never written.
            let nothing_to_delete = method == "DELETE" && path.contains("/secrets/");
            if !database && !read_only && !last_version && !nothing_to_delete {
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
const TOOLS_WITHOUT_AN_APP_CHANGE: [&str; 7] = [
    "edger.list_capabilities",
    "edger.list_deployed_workers",
    "edger.invoke_worker",
    "edger.list_observability_events",
    "edger.list_api_keys",
    "edger.create_api_key",
    "edger.revoke_api_key",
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
            "edger.delete_worker",
            "edger.disable_worker",
            "edger.enable_worker",
            "edger.install_worker",
            "edger.promote_worker",
        ],
        "classify the new tool"
    );
    let request = |tool: &str| {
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
    // The health check already asks for the admin role.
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
        (
            "both files",
            "",
            vec![("manifest.yaml", &good), ("manifest.yml", &good)],
        ),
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
    let callers = upload_callers(&fixture.app, &["site"]).await;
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
        ("site", vec!["index.ts"]),
        ("drift", vec!["index.ts", "docs"]),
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
