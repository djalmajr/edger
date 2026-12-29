//! EDG-71: `POST /api/admin/workers/inspect` is the same reading as install,
//! without any effect.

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
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, load_master_key_file, ApiKeyService, AppSecretVault,
    ConsoleAuthService, ControlAuth, OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const INSPECT: &str = "/api/admin/workers/inspect";
const INSTALL: &str = "/api/admin/workers/install";

struct NamedFactory;

impl IsolateFactory for NamedFactory {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(NamedIsolate {
            label: format!("app:{}@{}", worker_ref.name, worker_ref.version),
        })
    }
}

struct NamedIsolate {
    label: String,
}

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
    root: tempfile::TempDir,
    _vault: Option<tempfile::TempDir>,
}

impl Fixture {
    fn tree(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        tree(self.root.path())
    }
}

fn boot() -> Fixture {
    boot_with(true)
}

fn boot_with(vault: bool) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    for dir in ["bundled", "overlay", "user"] {
        fs::create_dir(root.path().join(dir)).unwrap();
    }
    write_app(root.path(), "user/site", "site", "1.0.0", "");
    write_app(
        root.path(),
        "user/other",
        "other",
        "1.0.0",
        "hosts: [\"other.example\"]\n",
    );
    write_app(
        root.path(),
        "user/based",
        "based",
        "1.0.0",
        "base: /shared\n",
    );
    let index = load_manifests_at_boot(
        &[root.path().join("bundled")],
        Some(&root.path().join("overlay")),
        &[root.path().join("user")],
        ReservedHosts::parse("console.example").unwrap(),
    )
    .unwrap();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(NamedFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let vault_dir = if vault {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key");
        fs::write(&key_file, [42u8; 32]).unwrap();
        let vault = AppSecretVault::open(
            dir.path().join("app-secrets.db"),
            load_master_key_file(&key_file).unwrap(),
        )
        .unwrap();
        server.set_app_secrets(Arc::new(vault));
        Some(dir)
    } else {
        None
    };
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(PASSWORD)).unwrap();
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index,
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
    let path = root.join(dir);
    fs::create_dir_all(&path).unwrap();
    fs::write(
        path.join("index.ts"),
        "export default () => new Response();",
    )
    .unwrap();
    fs::write(path.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let files: Vec<(&str, &[u8])> = files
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
) -> (StatusCode, Value, String) {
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
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, text)
}

async fn call_json(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let (status, value, _) = call(
        app,
        token,
        method,
        uri,
        &[("content-type", "application/json")],
        body.to_string().into(),
    )
    .await;
    (status, value)
}

async fn inspect(app: &Router, token: &str, query: &str, zip: Vec<u8>) -> (StatusCode, Value) {
    let (status, value, _) = call(app, token, "POST", &format!("{INSPECT}{query}"), &[], zip).await;
    (status, value)
}

async fn inspect_hint(
    app: &Router,
    token: &str,
    query: &str,
    hint: &str,
    zip: Vec<u8>,
) -> (StatusCode, Value) {
    let (status, value, _) = call(
        app,
        token,
        "POST",
        &format!("{INSPECT}{query}"),
        &[("x-edger-package-name", hint)],
        zip,
    )
    .await;
    (status, value)
}

async fn install(app: &Router, token: &str, query: &str, zip: Vec<u8>) -> (StatusCode, Value) {
    let (status, value, _) = call(app, token, "POST", &format!("{INSTALL}{query}"), &[], zip).await;
    (status, value)
}

async fn key_with(app: &Router, body: Value) -> String {
    let (status, created) = call_json(app, ROOT_KEY, "POST", "/api/admin/keys", body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["rawKey"].as_str().unwrap().to_string()
}

async fn key(app: &Router, workers: &[&str]) -> String {
    key_with(
        app,
        json!({
            "name": "key",
            "permissions": edger_core::security::PERMISSION_CATALOG,
            "workers": workers,
        }),
    )
    .await
}

fn code_message(body: &Value) -> (Option<String>, Option<String>) {
    (
        body["code"].as_str().map(str::to_owned),
        body["message"].as_str().map(str::to_owned),
    )
}

#[tokio::test]
#[allow(clippy::type_complexity, clippy::vec_init_then_push)]
async fn every_pre_write_refusal_matches_install() {
    let fixture = boot();
    let star = key(&fixture.app, &["*"]).await;
    let site_only = key(&fixture.app, &["site"]).await;
    let no_secrets = key_with(
        &fixture.app,
        json!({
            "name": "no-secrets",
            "permissions": ["workers:install", "workers:read"],
            "workers": ["*"],
        }),
    )
    .await;
    let namespace_key = key_with(
        &fixture.app,
        json!({
            "name": "ns",
            "permissions": edger_core::security::PERMISSION_CATALOG,
            "workers": ["*"],
            "namespaces": ["@other"],
        }),
    )
    .await;
    let host_limited = key_with(
        &fixture.app,
        json!({
            "name": "host-limited",
            "permissions": edger_core::security::PERMISSION_CATALOG,
            "workers": ["*"],
            "hosts": ["allowed.example"],
        }),
    )
    .await;

    let good = manifest("newapp", "1.0.0", "");
    let code = ("index.ts", "export default () => new Response();");
    let mut many = Vec::new();
    for i in 0..50_001 {
        many.push((format!("f{i}.txt"), "x".as_bytes()));
    }
    // Each case: (label, token, query, zip, hint).
    let mut cases: Vec<(&str, String, &str, Vec<u8>, Option<&str>)> = Vec::new();
    cases.push((
        "invalid zip",
        ROOT_KEY.into(),
        "",
        b"not a zip".to_vec(),
        None,
    ));
    cases.push((
        "too many entries",
        ROOT_KEY.into(),
        "",
        zip_bytes(
            &many
                .iter()
                .map(|(n, c)| (n.as_str(), *c))
                .collect::<Vec<_>>(),
        ),
        None,
    ));
    cases.push((
        "invalid manifest",
        ROOT_KEY.into(),
        "",
        zip_package(&[("manifest.yaml", "name: ["), code]),
        None,
    ));
    cases.push((
        "two manifests",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            ("manifest.yaml", &manifest("newapp", "1.0.0", "")),
            ("manifest.yml", &manifest("newapp", "1.0.0", "")),
            code,
        ]),
        None,
    ));
    cases.push((
        "missing main file",
        ROOT_KEY.into(),
        "",
        zip_package(&[("manifest.yaml", &good)]),
        None,
    ));
    cases.push((
        "ignored value",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                "name: newapp\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fech\n",
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "core app by non-root",
        star.clone(),
        "",
        zip_package(&[("manifest.yaml", &manifest("cpanel", "3.0.0", "")), code]),
        None,
    ));
    cases.push((
        "key out of scope",
        site_only.clone(),
        "",
        zip_package(&[("manifest.yaml", &manifest("newapp", "1.0.0", "")), code]),
        None,
    ));
    cases.push((
        "namespace",
        namespace_key.clone(),
        "",
        zip_package(&[
            ("manifest.yaml", &manifest("@acme/site", "1.0.0", "")),
            code,
        ]),
        None,
    ));
    cases.push((
        "reserved host",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "hosts: [\"console.example\"]\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "host of another app",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "hosts: [\"other.example\"]\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "host not allowed",
        host_limited.clone(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "hosts: [\"free.example\"]\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "base taken",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "base: /shared\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "release without root",
        star.clone(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "release: \"echo hi\"\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "version already installed",
        ROOT_KEY.into(),
        "",
        zip_package(&[("manifest.yaml", &manifest("site", "1.0.0", "")), code]),
        None,
    ));
    cases.push((
        "enabled false",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "enabled: false\n"),
            ),
            code,
        ]),
        None,
    ));
    cases.push((
        "staged internal",
        ROOT_KEY.into(),
        "?staged=true",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("newapp", "1.0.0", "visibility: internal\n"),
            ),
            code,
        ]),
        None,
    ));
    // The name the target directory gives: a nameless package for an app
    // whose plain directory exists is judged against `site@2.0.0`, not `site`.
    cases.push((
        "nameless wrapped in existing app folder",
        ROOT_KEY.into(),
        "",
        zip_package(&[
            (
                "site/manifest.yaml",
                "version: \"2.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
            ),
            ("site/index.ts", "export default () => new Response();"),
        ]),
        None,
    ));
    // The credential is judged before the files of the package.
    cases.push((
        "scope before files",
        site_only.clone(),
        "",
        zip_package(&[("manifest.yaml", &manifest("newapp", "1.0.0", ""))]),
        None,
    ));
    // A key without secrets:read must not learn a secret warning on a refusal
    // path either; the refused package stays refused identically.
    cases.push((
        "no secrets read permission",
        no_secrets.clone(),
        "",
        zip_package(&[("manifest.yaml", &good)]),
        None,
    ));

    for (label, token, query, zip, hint) in &cases {
        let (i_status, i_body) = match hint {
            Some(hint) => inspect_hint(&fixture.app, token, query, hint, zip.clone()).await,
            None => inspect(&fixture.app, token, query, zip.clone()).await,
        };
        let (a_status, a_body) = install(&fixture.app, token, query, zip.clone()).await;
        assert_eq!(
            (i_status, code_message(&i_body)),
            (a_status, code_message(&a_body)),
            "{label}: inspect {i_status} {i_body} vs install {a_status} {a_body}"
        );
        if *label == "invalid zip" {
            assert_eq!(
                i_body["message"], "the file is not a zip, or part of it is missing",
                "{i_body}"
            );
        }
    }
    // Payload limit: both routes share the body limit.
    let big = vec![b'x'; 64 * 1024 * 1024 + 1];
    let (i_status, _, _) = call(&fixture.app, ROOT_KEY, "POST", INSPECT, &[], big.clone()).await;
    let (a_status, _, _) = call(&fixture.app, ROOT_KEY, "POST", INSTALL, &[], big).await;
    assert_eq!(i_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(i_status, a_status);
}

#[tokio::test]
async fn inspection_changes_nothing() {
    let fixture = boot();
    let before = fixture.tree();
    let (status, events_before) = call_json(
        &fixture.app,
        ROOT_KEY,
        "GET",
        "/api/admin/observability/events",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{events_before}");
    let staging_before = staging_dirs();
    // Accepted inspection.
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[
            ("manifest.yaml", &manifest("fresh", "1.0.0", "")),
            ("index.ts", "export default () => new Response();"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Refused inspection.
    let (status, _) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[("manifest.yaml", "name: [")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(fixture.tree(), before);
    let (status, events_after) = call_json(
        &fixture.app,
        ROOT_KEY,
        "GET",
        "/api/admin/observability/events",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(events_before, events_after);
    // Other tests use the same system tempdir at the same time: their staging
    // dirs go away on their own, and one left by the inspection stays.
    let mut left = staging_dirs();
    left.retain(|dir| !staging_before.contains(dir));
    for _ in 0..200 {
        left.retain(|dir| dir.exists());
        if left.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(left, Vec::<PathBuf>::new());
    let (status, body) = call_json(
        &fixture.app,
        ROOT_KEY,
        "GET",
        "/api/admin/workers",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|w| w["name"] != "fresh"));
}

fn staging_dirs() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(std::env::temp_dir())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(".edger-install-"))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn inspection_predicts_install_for_each_kind() {
    let fixture = boot();
    let code = ("index.ts", "export default () => new Response();");
    let fetchy = manifest("fetchy", "1.0.0", "");
    let cases: Vec<(&str, &str, Vec<(&str, &str)>, &str, Option<&str>)> = vec![
        (
            "static",
            "StaticSpa",
            vec![
                ("manifest.yaml", "name: statik\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: static-spa\n"),
                ("index.html", "<!doctype html>"),
            ],
            "index.html",
            None,
        ),
        (
            "fetch",
            "FetchHandler",
            vec![("manifest.yaml", fetchy.as_str()), code],
            "index.ts",
            None,
        ),
        (
            "routes",
            "RoutesTable",
            vec![
                ("manifest.yaml", "name: routesy\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: routes\n"),
                code,
            ],
            "index.ts",
            None,
        ),
        (
            "fullstack js",
            "Fullstack",
            vec![
                ("manifest.yaml", "name: fulljs\nversion: \"1.0.0\"\nkind: fullstack\nadapter: hono\nssrEntrypoint: index.ts\n"),
                code,
            ],
            "index.ts",
            Some("hono"),
        ),
        (
            "wasm",
            "WasmModule",
            vec![
                ("manifest.yaml", "name: wasmapp\nversion: \"1.0.0\"\nentrypoint: index.wat\nkind: wasm\n"),
                ("index.wat", "(module)"),
            ],
            "index.wat",
            None,
        ),
        (
            "fullstack wasm",
            "Fullstack",
            vec![
                ("manifest.yaml", "name: fullwasm\nversion: \"1.0.0\"\nkind: fullstack\nadapter: wasm\nclientDir: dist\nwasmBackend:\n  entrypoint: backend/index.wasm\n  apiPrefix: /api\n"),
                ("backend/index.wasm", ""),
                ("dist/index.html", "<!doctype html>"),
            ],
            "",
            Some("wasm"),
        ),
    ];
    for (label, kind, files, entrypoint, adapter) in cases {
        let zip = zip_package(&files);
        let (status, body) = inspect(&fixture.app, ROOT_KEY, "", zip.clone()).await;
        assert_eq!(status, StatusCode::OK, "{label}: {body}");
        assert_eq!(body["kind"], kind, "{label}");
        if !entrypoint.is_empty() {
            assert_eq!(body["entrypoint"], entrypoint, "{label}");
        }
        assert_eq!(body["adapter"].as_str(), adapter, "{label}: {body}");
        assert_eq!(body["currentDefault"], Value::Null, "{label}");
        let (status, installed) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED, "{label}: {installed}");
        assert_eq!(installed["defaultVersion"], body["version"], "{label}");
    }
}

#[tokio::test]
async fn each_warning_appears_only_in_its_case() {
    let fixture = boot();
    let code = ("index.ts", "export default () => new Response();");
    let warnings = |body: &Value| -> Vec<String> {
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning["code"].as_str().unwrap().to_owned())
            .collect()
    };
    // NAME_FROM_FILE: name from the zip file name, not from a declaration.
    let nameless = "version: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    let (status, body) = inspect_hint(
        &fixture.app,
        ROOT_KEY,
        "",
        "fromzip.zip",
        zip_package(&[("manifest.yaml", nameless), code]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "fromzip");
    assert!(
        warnings(&body).contains(&"NAME_FROM_FILE".to_owned()),
        "{body}"
    );
    let (status, body) = inspect_hint(
        &fixture.app,
        ROOT_KEY,
        "",
        "other.zip",
        zip_package(&[("manifest.yaml", &manifest("named", "1.0.0", "")), code]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !warnings(&body).contains(&"NAME_FROM_FILE".to_owned()),
        "{body}"
    );
    // VERSION_LATEST.
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[
            (
                "manifest.yaml",
                "name: latesty\nentrypoint: index.ts\nkind: fetch\n",
            ),
            code,
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        warnings(&body).contains(&"VERSION_LATEST".to_owned()),
        "{body}"
    );
    // RUNS_RELEASE: code only, never the command.
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[
            (
                "manifest.yaml",
                &manifest("relapp", "1.0.0", "release: \"echo secret-cmd\"\n"),
            ),
            code,
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        warnings(&body).contains(&"RUNS_RELEASE".to_owned()),
        "{body}"
    );
    assert!(!body.to_string().contains("secret-cmd"), "{body}");
    // REPLACES_DEFAULT: a newer version of site; an older one does not.
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[("manifest.yaml", &manifest("site", "2.0.0", "")), code]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["currentDefault"], "1.0.0");
    assert!(
        warnings(&body).contains(&"REPLACES_DEFAULT".to_owned()),
        "{body}"
    );
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[("manifest.yaml", &manifest("site", "0.9.0", "")), code]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !warnings(&body).contains(&"REPLACES_DEFAULT".to_owned()),
        "{body}"
    );
    // A brand-new app has no current default, so it becomes one; nothing
    // else warns.
    let (status, body) = inspect(
        &fixture.app,
        ROOT_KEY,
        "",
        zip_package(&[("manifest.yaml", &manifest("clean", "1.0.0", "")), code]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        warnings(&body),
        vec!["REPLACES_DEFAULT".to_owned()],
        "{body}"
    );
}

#[tokio::test]
async fn missing_secrets_warning_needs_the_permission_and_the_vault() {
    let fixture = boot();
    let with_read = key(&fixture.app, &["*"]).await;
    let without_read = key_with(
        &fixture.app,
        json!({
            "name": "no-read",
            "permissions": ["workers:install"],
            "workers": ["*"],
        }),
    )
    .await;
    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: vaulty\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nsecrets: [PRESENT, MISSING]\n",
        ),
        ("index.ts", "export default () => new Response();"),
    ]);
    let (status, _) = call_json(
        &fixture.app,
        ROOT_KEY,
        "PUT",
        "/api/admin/workers/vaulty/secrets/PRESENT",
        json!({ "value": "v" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = inspect(&fixture.app, &with_read, "", package.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let warnings: Vec<Value> = body["warnings"].as_array().unwrap().clone();
    let missing = warnings
        .iter()
        .find(|warning| warning["code"] == "MISSING_SECRETS");
    assert!(missing.is_some(), "{body}");
    assert!(missing.unwrap()["message"]
        .as_str()
        .unwrap()
        .contains("MISSING"));
    assert!(!missing.unwrap()["message"]
        .as_str()
        .unwrap()
        .contains("PRESENT"));
    assert_eq!(missing.unwrap()["names"], json!(["MISSING"]));
    let (status, body) = inspect(&fixture.app, &without_read, "", package.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|warning| warning["code"] != "MISSING_SECRETS"),
        "{body}"
    );
    // Without a vault configured, the warning does not appear.
    let fixture = boot_with(false);
    let (status, body) = inspect(&fixture.app, ROOT_KEY, "", package).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|warning| warning["code"] != "MISSING_SECRETS"),
        "{body}"
    );
}

#[tokio::test]
async fn hint_is_converted_once_for_both_reads() {
    let fixture = boot();
    let nameless = "entrypoint: index.ts\nkind: fetch\n";
    let zip = zip_package(&[("manifest.yaml", nameless), ("index.ts", "")]);
    // Without a declared name, `app.zip` gives the app `app` on both routes.
    let (status, body) = inspect_hint(&fixture.app, ROOT_KEY, "", "app.zip", zip.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "app");
    let (status, installed) = {
        let (status, value, _) = call(
            &fixture.app,
            ROOT_KEY,
            "POST",
            INSTALL,
            &[("x-edger-package-name", "app.zip")],
            zip,
        )
        .await;
        (status, value)
    };
    assert_eq!(status, StatusCode::CREATED, "{installed}");
    assert_eq!(installed["name"], "app");
}

#[tokio::test]
async fn replaces_default_prediction_matches_the_real_install() {
    let fixture = boot();
    let code = ("index.ts", "export default () => new Response();");
    let predicts = |body: &Value| {
        body["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning["code"] == "REPLACES_DEFAULT")
    };
    let run =
        async |fixture: &Fixture, manifest_text: &str, query: &str, expected: bool, label: &str| {
            let zip = zip_package(&[("manifest.yaml", manifest_text), code]);
            let (status, body) = inspect(&fixture.app, ROOT_KEY, query, zip.clone()).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(predicts(&body), expected, "{label}: {body}");
            let (status, installed) = install(&fixture.app, ROOT_KEY, query, zip).await;
            assert_eq!(status, StatusCode::CREATED, "{label}: {installed}");
            let is_default = installed["defaultVersion"]
                .as_str()
                .is_some_and(|version| version == body["version"].as_str().unwrap());
            assert_eq!(is_default, expected, "{label}: {installed}");
        };
    // First version of a new app.
    run(
        &fixture,
        &manifest("firsty", "1.0.0", ""),
        "",
        true,
        "first version",
    )
    .await;
    // Newer than the current default.
    run(&fixture, &manifest("site", "2.0.0", ""), "", true, "newer").await;
    // Older than the current default.
    run(&fixture, &manifest("site", "0.9.0", ""), "", false, "older").await;
    // Pre-release above the current release, then below a newer release.
    run(
        &fixture,
        &manifest("site", "3.0.0-rc.1", ""),
        "",
        true,
        "prerelease above",
    )
    .await;
    run(
        &fixture,
        &manifest("site", "3.0.0", ""),
        "",
        true,
        "release above prerelease",
    )
    .await;
    run(
        &fixture,
        &manifest("site", "3.0.0-rc.2", ""),
        "",
        false,
        "prerelease below release",
    )
    .await;
    // `latest` never beats a semver default.
    run(
        &fixture,
        "name: site\nentrypoint: index.ts\nkind: fetch\n",
        "",
        false,
        "latest",
    )
    .await;
    // Staged and internal versions are not the unversioned default.
    run(
        &fixture,
        &manifest("site", "4.0.0", ""),
        "?staged=true",
        false,
        "staged",
    )
    .await;
    // A staged version is not served, however high it is.
    run(
        &fixture,
        &manifest("site", "3.1.0", ""),
        "",
        true,
        "below a staged version",
    )
    .await;
    run(
        &fixture,
        &manifest("site", "5.0.0", "visibility: internal\n"),
        "",
        false,
        "internal",
    )
    .await;
    // A recorded default pointer wins over a higher version.
    {
        let (status, promoted, _) = call(
            &fixture.app,
            ROOT_KEY,
            "POST",
            "/api/admin/workers/site/promote?version=1.0.0",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{promoted}");
        assert_eq!(promoted["defaultVersion"], "1.0.0");
    }
    run(
        &fixture,
        &manifest("site", "6.0.0", ""),
        "",
        false,
        "promoted pointer",
    )
    .await;
    // An older cpanel version stays inactive: it is not the default.
    {
        let zip = zip_package(&[("manifest.yaml", &manifest("cpanel", "2.0.0", "")), code]);
        let (status, _) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED);
        let zip = zip_package(&[("manifest.yaml", &manifest("cpanel", "1.5.0", "")), code]);
        let (status, body) = inspect(&fixture.app, ROOT_KEY, "", zip.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!predicts(&body), "{body}");
        let (status, installed) = install(&fixture.app, ROOT_KEY, "", zip).await;
        assert_eq!(status, StatusCode::CREATED, "{installed}");
        assert_eq!(installed["defaultVersion"], "2.0.0", "{installed}");
    }
    // A newer cpanel replaces even a promoted one.
    {
        let (status, promoted, _) = call(
            &fixture.app,
            ROOT_KEY,
            "POST",
            "/api/admin/workers/cpanel/promote?version=1.5.0",
            &[],
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{promoted}");
    }
    run(
        &fixture,
        &manifest("cpanel", "3.0.0", ""),
        "",
        true,
        "cpanel above the promoted one",
    )
    .await;
    // An internal cpanel is active too: an older public one stays inactive.
    run(
        &fixture,
        &manifest("cpanel", "5.0.0", "visibility: internal\n"),
        "",
        false,
        "internal cpanel",
    )
    .await;
    run(
        &fixture,
        &manifest("cpanel", "4.0.0", ""),
        "",
        false,
        "cpanel below an internal one",
    )
    .await;
    run(
        &fixture,
        &manifest("cpanel", "6.0.0", ""),
        "",
        true,
        "cpanel above an internal one",
    )
    .await;
}
