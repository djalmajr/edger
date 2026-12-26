//! EDG-103: a credential gives an app only the hosts it may claim.
//!
//! An app keeps the hosts it already owns. A new one needs a key whose `hosts`
//! list covers it or, without a list, `workers: ["*"]`; anything else answers
//! `403 HOST_NOT_ALLOWED` before any write, on every path that puts a manifest
//! in effect. Root is never held by the rule.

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
    build_pipeline, load_manifests_at_boot, ApiKeyService, ConsoleAuthService, ControlAuth,
    ManifestIndex, OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const CODE: (&str, &str) = ("index.ts", "export default () => new Response();");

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
    index: ManifestIndex,
    /// Holds `apps/` and, beside it, `keys.db`.
    root: tempfile::TempDir,
}

/// The user app `loja`, owner of `loja.test`, and `outro`, owner of
/// `outro.test`; `reservado.test` belongs to the operator.
fn boot() -> Fixture {
    boot_with(|_| {})
}

fn boot_with(prepare: impl FnOnce(&Path)) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "loja", "1.0.0", &["loja.test"], "");
    write_app(root.path(), "outro", "1.0.0", &["outro.test"], "");
    prepare(&root.path().join("apps"));
    serve(root)
}

/// The production load and the production key store file, as in `bin/edger.rs`.
fn serve(root: tempfile::TempDir) -> Fixture {
    let index = load_manifests_at_boot(
        &[],
        None,
        &[root.path().join("apps")],
        ReservedHosts::parse("reservado.test").unwrap(),
    )
    .unwrap();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(NamedFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(PASSWORD)).unwrap();
    let keys = ApiKeyService::open(root.path().join("keys.db")).unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: index.clone(),
        auth: ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(keys))
            .with_console_service(console),
    });
    Fixture { app, index, root }
}

impl Fixture {
    fn tree(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        tree(&self.root.path().join("apps"))
    }

    fn owner(&self, host: &str) -> Option<String> {
        self.index.host_owner(host)
    }

    fn versions(&self) -> usize {
        self.index.worker_refs().len()
    }
}

fn manifest(name: &str, version: &str, hosts: &[&str], extra: &str) -> String {
    let hosts = serde_json::to_string(hosts).unwrap();
    format!(
        "name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nhosts: {hosts}\n{extra}"
    )
}

fn write_app(root: &Path, name: &str, version: &str, hosts: &[&str], extra: &str) {
    let dir = root.join("apps").join(format!("{name}@{version}"));
    fs::create_dir_all(&dir).unwrap();
    let text = manifest(name, version, hosts, extra);
    fs::write(dir.join("manifest.yaml"), text).unwrap();
    fs::write(dir.join(CODE.0), CODE.1).unwrap();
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

fn app_zip(name: &str, version: &str, hosts: &[&str], extra: &str) -> Vec<u8> {
    zip_package(&[
        ("manifest.yaml", &manifest(name, version, hosts, extra)),
        CODE,
    ])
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

async fn remove_files(
    app: &Router,
    token: &str,
    target: &str,
    paths: &[&str],
) -> (StatusCode, Value) {
    let uri = format!("/api/admin/workers/{target}");
    call_json(app, token, "POST", &uri, json!({ "paths": paths })).await
}

async fn create_key(
    app: &Router,
    token: &str,
    workers: &[&str],
    hosts: Option<&[&str]>,
) -> (StatusCode, Value) {
    let mut body = json!({
        "name": "key",
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "workers": workers,
    });
    if let Some(hosts) = hosts {
        body["hosts"] = json!(hosts);
    }
    call_json(app, token, "POST", "/api/admin/keys", body).await
}

/// An `egk_` key with every permission; `hosts: None` leaves the field out.
async fn key(app: &Router, workers: &[&str], hosts: Option<&[&str]>) -> String {
    let (status, created) = create_key(app, ROOT_KEY, workers, hosts).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["rawKey"].as_str().unwrap().to_string()
}

async fn listed_keys(app: &Router) -> Vec<Value> {
    let (status, body) = call(app, ROOT_KEY, "GET", "/api/admin/keys", &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["keys"].as_array().unwrap().clone()
}

fn mcp_call(tool: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    })
}

fn assert_not_allowed(status: StatusCode, body: &Value, case: &str) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{case}: {body}");
    assert_eq!(body["code"], "HOST_NOT_ALLOWED", "{case}: {body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("HOST_NOT_ALLOWED"), "{case}: {body}");
}

fn assert_installed(status: StatusCode, body: &Value, case: &str) {
    assert_eq!(status, StatusCode::CREATED, "{case}: {body}");
}

/// A console session with every permission, past the password change.
async fn session(app: &Router, role: &str, workers: &[&str]) -> String {
    let user = json!({
        "username": role,
        "password": PASSWORD,
        "role": role,
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "namespaces": ["*"],
        "workers": workers,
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

// --- E1: who may give a host to an app -------------------------------------

#[tokio::test]
async fn an_app_keeps_its_host_and_a_scoped_key_gets_no_new_one() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let (status, body) = install(
        &fixture.app,
        &token,
        "",
        app_zip("loja", "2.0.0", &["loja.test"], ""),
    )
    .await;
    assert_installed(status, &body, "own host");

    let before = fixture.tree();
    for hosts in [&["outra.test"][..], &["loja.test", "outra.test"]] {
        let zip = app_zip("loja", "3.0.0", hosts, "");
        let (status, body) = install(&fixture.app, &token, "", zip).await;
        assert_not_allowed(status, &body, "new host");
        assert!(body["message"].as_str().unwrap().contains("outra.test"));
    }
    assert_eq!(fixture.tree(), before);
    assert_eq!(fixture.versions(), 3);
    assert_eq!(fixture.owner("outra.test"), None);

    // No host at all is not a claim.
    let zip = app_zip("loja", "3.0.0", &[], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "no hosts");
}

/// The host is compared as it is registered: port, final dot, case and
/// repetition change nothing, for the owner and for the refusal.
#[tokio::test]
async fn every_spelling_of_a_host_gets_the_same_answer() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let own = ["LOJA.test.:443", "loja.test", "loja.test."];
    let zip = app_zip("loja", "2.0.0", &own, "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "own host");
    let listed = key(&fixture.app, &["loja"], Some(&["Nova.Test.:443"])).await;
    for (index, host) in ["nova.test", "NOVA.test", "nova.test.", "nova.test:8443"]
        .into_iter()
        .enumerate()
    {
        let zip = app_zip("loja", &format!("3.0.{index}"), &[host], "");
        let (status, body) = install(&fixture.app, &token, "", zip.clone()).await;
        // The first install below makes `loja` the owner.
        if index == 0 {
            assert_not_allowed(status, &body, host);
            let (status, body) = install(&fixture.app, &listed, "", zip).await;
            assert_installed(status, &body, host);
        } else {
            assert_installed(status, &body, host);
        }
    }
    for host in ["OUTRA.test", "outra.test.", "outra.test:8443"] {
        let zip = app_zip("loja", "4.0.0", &[host], "");
        let (status, body) = install(&fixture.app, &token, "", zip).await;
        assert_not_allowed(status, &body, host);
    }
}

#[tokio::test]
async fn a_key_for_every_app_and_without_a_list_claims_a_free_host() {
    let fixture = boot();
    let token = key(&fixture.app, &["*"], None).await;
    let zip = app_zip("nova", "1.0.0", &["nova.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "workers *");
    assert_eq!(fixture.owner("nova.test").as_deref(), Some("nova"));
}

#[tokio::test]
async fn a_wildcard_in_the_list_covers_subdomains_only() {
    let fixture = boot_with(|apps| {
        fs::remove_dir_all(apps.join("loja@1.0.0")).unwrap();
    });
    let token = key(&fixture.app, &["loja"], Some(&["*.loja.test"])).await;
    let before = fixture.tree();
    for host in ["loja.test", "xloja.test"] {
        let zip = app_zip("loja", "2.0.0", &[host], "");
        let (status, body) = install(&fixture.app, &token, "", zip).await;
        assert_not_allowed(status, &body, host);
    }
    assert_eq!(fixture.tree(), before);
    let zip = app_zip("loja", "2.0.0", &["a.loja.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "a.loja.test");
    assert_eq!(fixture.owner("a.loja.test").as_deref(), Some("loja"));
}

/// An empty list is not an absent one, and it does not take from the app what
/// it already owns.
#[tokio::test]
async fn an_empty_list_allows_no_new_host_even_for_every_app() {
    let fixture = boot();
    let token = key(&fixture.app, &["*"], Some(&[])).await;
    let zip = app_zip("nova", "1.0.0", &["nova.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_not_allowed(status, &body, "empty list");
    let zip = app_zip("loja", "2.0.0", &["loja.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "owned host");
}

/// A list never opens the host of another app nor a reserved one.
#[tokio::test]
async fn a_list_does_not_open_a_taken_or_a_reserved_host() {
    let fixture = boot();
    let token = key(&fixture.app, &["*"], Some(&["*"])).await;
    for caller in [token.as_str(), ROOT_KEY] {
        for (host, status, code) in [
            ("outro.test", StatusCode::CONFLICT, "COLLISION"),
            ("reservado.test", StatusCode::FORBIDDEN, "HOST_RESERVED"),
        ] {
            let zip = app_zip("loja", "2.0.0", &[host], "");
            let (got, body) = install(&fixture.app, caller, "", zip).await;
            assert_eq!(got, status, "{host}: {body}");
            assert_eq!(body["code"], code, "{host}: {body}");
        }
    }
}

// --- E1: every path that puts a manifest in effect --------------------------

#[tokio::test]
async fn a_staged_install_is_refused_before_any_write() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let before = fixture.tree();
    let zip = app_zip("loja", "2.0.0", &["outra.test"], "");
    let (status, body) = install(&fixture.app, &token, "?staged=true", zip).await;
    assert_not_allowed(status, &body, "staged");
    assert_eq!(fixture.tree(), before);
    assert_eq!(fixture.versions(), 2);
}

#[tokio::test]
async fn a_force_install_is_refused_before_any_write() {
    let fixture = boot();
    let internal = "visibility: internal\n";
    let zip = app_zip("loja", "2.0.0", &["loja.test"], internal);
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_installed(status, &body, "draft");
    let revision = body["revision"].as_str().unwrap().to_string();
    let token = key(&fixture.app, &["loja"], None).await;
    let before = fixture.tree();
    let headers = [("x-edger-expected-revision", revision.as_str())];
    let uri = "/api/admin/workers/install?force=true";
    let zip = app_zip("loja", "2.0.0", &["outra.test"], internal);
    let (status, body) = call(&fixture.app, &token, "POST", uri, &headers, zip).await;
    assert_not_allowed(status, &body, "force");
    assert_eq!(fixture.tree(), before);

    let zip = app_zip("loja", "2.0.0", &["loja.test"], internal);
    let (status, body) = call(&fixture.app, &token, "POST", uri, &headers, zip).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn an_install_over_mcp_is_refused_before_any_write() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let before = fixture.tree();
    let request = |host: &str| {
        let zip = app_zip("loja", "2.0.0", &[host], "");
        let zip = base64::engine::general_purpose::STANDARD.encode(zip);
        mcp_call("edger.install_worker", json!({ "zipBase64": zip }))
    };
    let send = |body| call_json(&fixture.app, &token, "POST", "/api/mcp", body);
    let (_, body) = send(request("outra.test")).await;
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert_eq!(body["result"]["_meta"]["status"], 403, "{body}");
    assert!(body.to_string().contains("HOST_NOT_ALLOWED"), "{body}");
    assert_eq!(fixture.tree(), before);
    let (_, body) = send(request("loja.test")).await;
    assert_eq!(body["result"]["isError"], false, "{body}");
}

#[tokio::test]
async fn a_files_upload_is_refused_before_any_write() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let bad = manifest("loja", "1.0.0", &["outra.test"], "");
    let before = fixture.tree();
    for target in [
        "loja/files?version=1.0.0",
        "loja/files?version=1.0.0&path=.",
    ] {
        for name in ["manifest.yaml", "manifest.yml", "./manifest.yaml"] {
            let files = [(name, bad.as_str()), CODE];
            let (status, body) = upload(&fixture.app, &token, target, &files).await;
            assert_not_allowed(status, &body, name);
        }
    }
    assert_eq!(fixture.tree(), before);

    let good = manifest("loja", "1.0.0", &["loja.test"], "");
    let files = [("manifest.yaml", good.as_str())];
    let target = "loja/files?version=1.0.0";
    let (status, body) = upload(&fixture.app, &token, target, &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Below the root the same file is not a manifest.
    let target = "loja/files?version=1.0.0&path=docs";
    let files = [("manifest.yaml", bad.as_str())];
    let (status, body) = upload(&fixture.app, &token, target, &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A host that the app has only on disk is already its own: the restricted key
/// may send it again, and still no other one.
#[tokio::test]
async fn a_host_owned_only_on_disk_is_not_a_new_one() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let target = "loja/files?version=1.0.0";
    let own = manifest("loja", "1.0.0", &["loja.test", "novo.test"], "");
    let files = [("manifest.yaml", own.as_str())];
    let (status, body) = upload(&fixture.app, &token, target, &files).await;
    assert_not_allowed(status, &body, "before root gives it");
    let (status, body) = upload(&fixture.app, ROOT_KEY, target, &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = upload(&fixture.app, &token, target, &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let zip = app_zip("loja", "2.0.0", &["novo.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "next version");
    let zip = app_zip("loja", "3.0.0", &["outra.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_not_allowed(status, &body, "another host");
}

/// Two uploads in a row, in both orders, end where one upload would.
#[tokio::test]
async fn an_upload_in_two_steps_does_not_get_a_new_host() {
    let fixture = boot_with(|apps| {
        let dir = apps.join("loja@1.0.0");
        fs::remove_file(dir.join("manifest.yaml")).unwrap();
        let package = "{\"name\":\"loja\",\"version\":\"1.0.0\"}";
        fs::write(dir.join("package.json"), package).unwrap();
    });
    let token = key(&fixture.app, &["loja"], None).await;
    let target = "loja/files?version=1.0.0";
    let package = [(
        "package.json",
        "{\"name\":\"loja\",\"version\":\"1.0.0\",\"hosts\":[\"outra.test\"]}",
    )];
    let partial = [("manifest.yaml", "hosts: [\"outra.test\"]\n")];

    let (status, body) = upload(&fixture.app, &token, target, &package).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = fixture.tree();
    let (status, body) = upload(&fixture.app, &token, target, &partial).await;
    assert_not_allowed(status, &body, "manifest after package.json");
    assert_eq!(fixture.tree(), before);

    let next = load_manifests_at_boot(
        &[],
        None,
        &[fixture.root.path().join("apps")],
        ReservedHosts::default(),
    )
    .unwrap();
    assert_eq!(next.host_owner("outra.test"), None);
}

/// Removing the first manifest would put in effect a second one, which was
/// already on disk with a host the app does not own.
#[tokio::test]
async fn a_files_delete_does_not_put_a_new_host_in_effect() {
    let fixture = boot_with(|apps| {
        let second = manifest("loja", "1.0.0", &["outra.test"], "");
        fs::write(apps.join("loja@1.0.0/manifest.yml"), second).unwrap();
    });
    let target = "loja/files/delete?version=1.0.0";
    let before = fixture.tree();
    let token = key(&fixture.app, &["loja"], None).await;
    let (status, body) = remove_files(&fixture.app, &token, target, &["manifest.yaml"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], json!([]), "{body}");
    assert_eq!(body["errors"][0]["code"], "HOST_NOT_ALLOWED", "{body}");
    assert_eq!(fixture.tree(), before);

    let listed = key(&fixture.app, &["loja"], Some(&["outra.test"])).await;
    let (_, body) = remove_files(&fixture.app, &listed, target, &["manifest.yaml"]).await;
    assert_eq!(body["deleted"], json!(["manifest.yaml"]), "{body}");
}

// --- identity and lifetime of the owner --------------------------------------

/// A disabled and a staged version keep the host for the app.
#[tokio::test]
async fn a_disabled_or_a_staged_version_counts_as_the_owner() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let zip = app_zip("loja", "2.0.0", &["prep.test"], "");
    let (status, body) = install(&fixture.app, ROOT_KEY, "?staged=true", zip).await;
    assert_installed(status, &body, "staged");
    let uri = "/api/admin/workers/loja/disable?version=1.0.0";
    let (status, body) = call(&fixture.app, ROOT_KEY, "POST", uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (version, host) in [("3.0.0", "loja.test"), ("4.0.0", "prep.test")] {
        let zip = app_zip("loja", version, &[host], "");
        let (status, body) = install(&fixture.app, &token, "", zip).await;
        assert_installed(status, &body, host);
    }
}

/// The owner is the full name: `@acme/loja` is another app.
#[tokio::test]
async fn the_same_name_in_another_namespace_inherits_nothing() {
    let fixture = boot();
    let token = key(&fixture.app, &["@acme/loja"], None).await;
    let before = fixture.tree();
    let zip = app_zip("@acme/loja", "1.0.0", &["loja.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "COLLISION", "{body}");
    let zip = app_zip("@acme/loja", "1.0.0", &["outra.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_not_allowed(status, &body, "new host");
    assert_eq!(fixture.tree(), before);
    assert_eq!(fixture.owner("loja.test").as_deref(), Some("loja"));
}

/// The host is free after the last version that declares it: a key that may
/// not claim it cannot take it back by installing again.
#[tokio::test]
async fn deleting_and_installing_again_does_not_get_the_host_back() {
    let fixture = boot();
    let token = key(&fixture.app, &["loja"], None).await;
    let zip = || app_zip("loja", "2.0.0", &["loja.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip()).await;
    assert_installed(status, &body, "second version");
    let delete = |version: &str| format!("/api/admin/workers/loja?version={version}");

    let uri = delete("1.0.0");
    let (status, body) = call(&fixture.app, &token, "DELETE", &uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.owner("loja.test").as_deref(), Some("loja"));

    let uri = delete("2.0.0");
    let (status, body) = call(&fixture.app, &token, "DELETE", &uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.owner("loja.test"), None);
    let before = fixture.tree();
    let (status, body) = install(&fixture.app, &token, "", zip()).await;
    assert_not_allowed(status, &body, "after the last version");
    assert_eq!(fixture.tree(), before);

    let listed = key(&fixture.app, &["loja"], Some(&["loja.test"])).await;
    let (status, body) = install(&fixture.app, &listed, "", zip()).await;
    assert_installed(status, &body, "with the host in the list");
}

/// The app owns the host, not the key that brought it; a promote and a revoke
/// change nothing.
#[tokio::test]
async fn revoking_the_key_or_promoting_does_not_change_the_owner() {
    let fixture = boot();
    let (status, created) =
        create_key(&fixture.app, ROOT_KEY, &["loja"], Some(&["nova.test"])).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let listed = created["rawKey"].as_str().unwrap();
    let zip = app_zip("loja", "2.0.0", &["nova.test"], "");
    let (status, body) = install(&fixture.app, listed, "?staged=true", zip).await;
    assert_installed(status, &body, "staged");
    let uri = format!("/api/admin/keys/{}/revoke", created["key"]["id"]);
    let (status, body) = call(&fixture.app, ROOT_KEY, "POST", &uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.owner("nova.test").as_deref(), Some("loja"));

    let token = key(&fixture.app, &["loja"], None).await;
    let uri = "/api/admin/workers/loja/promote?version=2.0.0";
    let (status, body) = call(&fixture.app, &token, "POST", uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.owner("nova.test").as_deref(), Some("loja"));
    let zip = app_zip("loja", "3.0.0", &["nova.test"], "");
    let (status, body) = install(&fixture.app, &token, "", zip).await;
    assert_installed(status, &body, "owned after the revoke");
}

// --- E6: sessions and root ----------------------------------------------------

#[tokio::test]
async fn a_console_session_follows_the_rule_without_a_list() {
    let fixture = boot();
    let scoped = session(&fixture.app, "operator", &["loja"]).await;
    let before = fixture.tree();
    let zip = || app_zip("loja", "2.0.0", &["outra.test"], "");
    let (status, body) = install(&fixture.app, &scoped, "", zip()).await;
    assert_not_allowed(status, &body, "scoped session");
    assert_eq!(fixture.tree(), before);
    let zip_own = app_zip("loja", "3.0.0", &["loja.test"], "");
    let (status, body) = install(&fixture.app, &scoped, "", zip_own).await;
    assert_installed(status, &body, "own host");

    let admin = session(&fixture.app, "admin", &["*"]).await;
    let (status, body) = install(&fixture.app, &admin, "", zip()).await;
    assert_installed(status, &body, "session of every app");
}

#[tokio::test]
async fn root_claims_any_free_host() {
    let fixture = boot();
    let zip = app_zip("loja", "2.0.0", &["outra.test"], "");
    let (status, body) = install(&fixture.app, ROOT_KEY, "", zip).await;
    assert_installed(status, &body, "root");
    let text = manifest("loja", "2.0.0", &["mais.test"], "");
    let files = [("manifest.yaml", text.as_str())];
    let target = "loja/files?version=2.0.0";
    let (status, body) = upload(&fixture.app, ROOT_KEY, target, &files).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// --- E2, E3, E5: the field in the key -----------------------------------------

/// Created over HTTP, listed and used again after the store is reopened.
#[tokio::test]
async fn the_list_of_a_key_survives_a_restart() {
    let fixture = boot();
    let cases = [
        (None, Value::Null),
        (Some(&[][..]), json!([])),
        (
            Some(&["Nova.Test.:443", "nova.test", "*.Loja.Test"][..]),
            json!(["nova.test", "*.loja.test"]),
        ),
    ];
    let mut tokens = Vec::new();
    for (hosts, stored) in &cases {
        let (status, created) = create_key(&fixture.app, ROOT_KEY, &["loja"], *hosts).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(&created["key"]["hosts"], stored, "{created}");
        tokens.push(created["rawKey"].as_str().unwrap().to_string());
    }
    let listed = listed_keys(&fixture.app).await;

    let Fixture { app, index, root } = fixture;
    drop((app, index));
    let fixture = serve(root);
    assert_eq!(listed_keys(&fixture.app).await, listed);
    for (entry, (_, stored)) in listed.iter().zip(&cases) {
        assert_eq!(entry.get("hosts"), Some(stored), "{entry}");
    }
    // Twice each: the second answer comes from the key cache.
    for round in 0..2 {
        for (index, token) in tokens.iter().enumerate() {
            let version = format!("2.{round}.{index}");
            let zip = app_zip("loja", &version, &[&format!("r{round}.loja.test")], "");
            let (status, body) = install(&fixture.app, token, "", zip).await;
            if index < 2 {
                assert_not_allowed(status, &body, &version);
            } else {
                assert_installed(status, &body, &version);
            }
        }
    }
}

#[tokio::test]
async fn an_invalid_item_is_refused_at_creation() {
    let fixture = boot();
    for hosts in [
        json!([""]),
        json!(["a.*.test"]),
        json!(["https://loja.test"]),
        json!(["ok.test", "*loja.test"]),
        json!("loja.test"),
        json!([1]),
    ] {
        let body = json!({ "name": "k", "permissions": ["workers:read"], "hosts": hosts });
        let (status, body) =
            call_json(&fixture.app, ROOT_KEY, "POST", "/api/admin/keys", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{hosts}: {body}");
        assert_eq!(body["code"], "VALIDATION_ERROR", "{hosts}: {body}");
    }
    assert!(listed_keys(&fixture.app).await.is_empty());
}

#[tokio::test]
async fn mcp_creates_and_lists_the_hosts_of_a_key() {
    let fixture = boot();
    let send = |body| call_json(&fixture.app, ROOT_KEY, "POST", "/api/mcp", body);
    let arguments = json!({
        "name": "ci",
        "permissions": ["workers:install"],
        "workers": ["loja"],
        "hosts": ["*.Loja.Test"],
    });
    let (_, body) = send(mcp_call("edger.create_api_key", arguments)).await;
    assert_eq!(body["result"]["isError"], false, "{body}");
    let (_, body) = send(mcp_call("edger.list_api_keys", json!({}))).await;
    let keys = &body["result"]["structuredContent"]["keys"];
    assert_eq!(keys[0]["hosts"], json!(["*.loja.test"]), "{body}");
}

// --- E4: nobody grants more than it has ----------------------------------------

#[tokio::test]
async fn a_creator_grants_only_hosts_it_may_claim() {
    let fixture = boot();
    let app = &fixture.app;
    let listed = key(app, &["loja"], Some(&["*.loja.test"])).await;
    let scoped = key(app, &["loja"], None).await;
    let open = key(app, &["*"], None).await;
    let count = listed_keys(app).await.len();
    for (creator, hosts) in [
        (&listed, None),
        (&listed, Some(&["loja.test"][..])),
        (&listed, Some(&["*"])),
        (&scoped, Some(&["loja.test"])),
    ] {
        let (status, body) = create_key(app, creator, &["loja"], hosts).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{hosts:?}: {body}");
        assert_eq!(body["code"], "KEY_GRANT_DENIED", "{hosts:?}: {body}");
    }
    assert_eq!(listed_keys(app).await.len(), count);
    for (creator, hosts) in [
        (&listed, Some(&["a.loja.test"][..])),
        (&listed, Some(&[])),
        (&scoped, None),
        (&open, Some(&["*.outra.test"])),
        (&open, None),
    ] {
        let (status, body) = create_key(app, creator, &["loja"], hosts).await;
        assert_eq!(status, StatusCode::CREATED, "{hosts:?}: {body}");
    }
}

/// Changing the permissions is a grant too: an editor with a list does not
/// add one to a key that may claim more hosts than itself.
#[tokio::test]
async fn an_editor_does_not_empower_a_key_with_more_hosts() {
    let fixture = boot();
    let app = &fixture.app;
    let editor = key(app, &["*"], Some(&["*.loja.test"])).await;
    let patch = json!({ "permissions": ["workers:read", "workers:install"] });
    for (hosts, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some(&["outra.test"][..]), StatusCode::FORBIDDEN),
        (Some(&["a.loja.test"]), StatusCode::OK),
    ] {
        let (_, created) = create_key(app, ROOT_KEY, &["*"], hosts).await;
        let uri = format!("/api/admin/keys/{}", created["key"]["id"]);
        let (status, body) = call_json(app, &editor, "PATCH", &uri, patch.clone()).await;
        assert_eq!(status, expected, "{hosts:?}: {body}");
        if status == StatusCode::OK {
            assert_eq!(body["hosts"], created["key"]["hosts"], "{body}");
        } else {
            assert_eq!(body["code"], "KEY_GRANT_DENIED", "{hosts:?}: {body}");
        }
    }
}
