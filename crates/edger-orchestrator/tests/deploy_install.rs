//! Epic 14 vertical slice: zip install + worker rescan (stories 14.01/14.02).

use std::fs;
use std::io::Write;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{
    ExecutionKind, Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig,
};
use edger_isolation::{DenoIsolate, WasmIsolate};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, load_manifests_from_roots, ApiKeyService,
    ControlAuth, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

struct RuntimeFactory;

impl IsolateFactory for RuntimeFactory {
    fn create_isolate(&self, worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        match worker_ref.kind {
            ExecutionKind::WasmModule { .. } => {
                Box::new(WasmIsolate::from_worker_config(&worker_ref.config))
            }
            _ => Box::new(DenoIsolate::new()),
        }
    }
}

struct SnapshotFactory;

impl IsolateFactory for SnapshotFactory {
    fn create_isolate(&self, worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        let marker = fs::read_to_string(worker_ref.dir.join("marker.txt"))
            .unwrap_or_else(|_| "missing-marker".into());
        Box::new(SnapshotIsolate { marker })
    }
}

struct SnapshotIsolate {
    marker: String,
}

#[async_trait::async_trait]
impl Isolate for SnapshotIsolate {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: 200,
            headers: Vec::new(),
            body: Some(bytes::Bytes::copy_from_slice(self.marker.as_bytes())),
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
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(
            SerializedRequest {
                method: "GET".into(),
                uri: "/".into(),
                headers: Vec::new(),
                body: None,
                request_id: "snapshot".into(),
                base_href: None,
            },
            config,
        )
        .await
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

struct EchoFactory;

impl IsolateFactory for EchoFactory {
    fn create_isolate(&self, worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        let marker = fs::read_to_string(worker_ref.dir.join("marker.txt"))
            .unwrap_or_else(|_| "missing-marker".into());
        Box::new(EchoIsolate { marker })
    }
}

struct EchoIsolate {
    marker: String,
}

#[async_trait::async_trait]
impl Isolate for EchoIsolate {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let body = req
            .body
            .as_deref()
            .map(String::from_utf8_lossy)
            .map(|body| body.into_owned())
            .unwrap_or_default();
        let payload = serde_json::to_vec(&serde_json::json!({
            "method": req.method,
            "uri": req.uri,
            "headers": req.headers,
            "body": body,
            "marker": self.marker,
        }))
        .unwrap();
        Ok(SerializedResponse {
            status: 207,
            headers: vec![("x-worker-response".into(), "echo".into())],
            body: Some(bytes::Bytes::from(payload)),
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
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(
            SerializedRequest {
                method: "GET".into(),
                uri: "/".into(),
                headers: Vec::new(),
                body: None,
                request_id: "echo".into(),
                base_href: None,
            },
            config,
        )
        .await
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

fn state_with_factory(
    root: std::path::PathBuf,
    factory: Arc<dyn IsolateFactory>,
) -> OrchestratorState {
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), factory);
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_dirs(&[root]).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    }
}

fn state_with_root(root: std::path::PathBuf) -> OrchestratorState {
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(RuntimeFactory));
    server.mark_ready(pool.clone());

    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_dirs(&[root]).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    }
}

fn state_with_roots(
    bundled: std::path::PathBuf,
    overlay: std::path::PathBuf,
    user: std::path::PathBuf,
) -> OrchestratorState {
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(RuntimeFactory));
    server.mark_ready(pool.clone());

    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_roots(&[bundled], Some(&overlay), &[user]).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    }
}

// Mesmo fixture do state_with_root, com o store de keys ligado para os gates
// de permissão exigirem credenciais escopadas (egk_) além da root.
fn state_with_root_and_keys(root: std::path::PathBuf) -> OrchestratorState {
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(RuntimeFactory));
    server.mark_ready(pool.clone());

    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_dirs(&[root]).unwrap(),
        auth: ControlAuth::with_static_key("test-root")
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
    }
}

async fn create_key(app: Router, permissions: &[&str]) -> (StatusCode, serde_json::Value, String) {
    send(
        app,
        "POST",
        "/api/admin/keys",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({
            "name": "scoped",
            "permissions": permissions,
        }))
        .unwrap(),
    )
    .await
}

async fn send(
    app: Router,
    method: &str,
    uri: &str,
    api_key: Option<&str>,
    content_type: &str,
    body: Vec<u8>,
) -> (StatusCode, serde_json::Value, String) {
    send_with_package_name(app, method, uri, api_key, content_type, body, None).await
}

/// Install force com o CAS do draft: manda x-edger-expected-revision.
async fn send_force_install(
    app: Router,
    body: Vec<u8>,
    expected_revision: Option<&str>,
) -> (StatusCode, serde_json::Value, String) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/admin/workers/install?force=true")
        .header("content-type", "application/zip")
        .header("authorization", "Bearer test-root");
    if let Some(revision) = expected_revision {
        request = request.header("x-edger-expected-revision", revision);
    }
    let res = app
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json, text)
}

#[allow(clippy::too_many_arguments)]
async fn send_with_package_name(
    app: Router,
    method: &str,
    uri: &str,
    api_key: Option<&str>,
    content_type: &str,
    body: Vec<u8>,
    package_name: Option<&str>,
) -> (StatusCode, serde_json::Value, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type);
    if let Some(key) = api_key {
        let header = if uri.contains("/invoke") {
            "x-edger-control-authorization"
        } else {
            "authorization"
        };
        request = request.header(header, format!("Bearer {key}"));
    }
    if let Some(package_name) = package_name {
        request = request.header("x-edger-package-name", package_name);
    }
    let res = app
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json, text)
}

async fn download(app: Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", "Bearer test-root")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, bytes.to_vec())
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn app_zip(version: &str, body_marker: &str) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!("name: zip-app\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n"),
        ),
        (
            "index.ts",
            &format!("Deno.serve(() => new Response(\"{body_marker}\"));"),
        ),
    ])
}

fn health_app_zip(version: &str, health_status: u16) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: health-app\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nhealthCheck:\n  path: /health\n  mode: on-deploy\n  timeout: 2s\n"
            ),
        ),
        (
            "index.ts",
            &format!(
                "Deno.serve((req) => new Response(new URL(req.url).pathname === '/health' ? 'health' : 'app', {{ status: new URL(req.url).pathname === '/health' ? {health_status} : 200 }}));"
            ),
        ),
    ])
}

#[tokio::test]
async fn on_deploy_health_check_gates_promotion_without_periodic_polling() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        health_app_zip("1.0.0", 200),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["name"], "health-app");
    assert_eq!(json["health"], "passed");
    assert_eq!(json["activation"], "active");

    let (status, _, text) = send(app, "GET", "/health-app", None, "text/plain", Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(text, "app");
}

#[tokio::test]
async fn disabled_candidate_runs_release_before_health_and_activation() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));
    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: release-health-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\nhealthCheck:\n  path: /health\n  mode: on-deploy\n  timeout: 10s\n",
        ),
        (
            "index.ts",
            "Deno.serve(() => new Response('healthy'));",
        ),
    ]);

    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["release"], "completed");
    assert_eq!(json["health"], "passed");
    assert_eq!(json["activation"], "active");
    assert!(
        std::path::Path::new(json["source"].as_str().unwrap())
            .join(".edger-release")
            .is_file(),
        "release marker must be created while the candidate is still gated"
    );
}

#[tokio::test]
async fn core_names_install_into_overlay_and_regular_workers_into_user_root() {
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let bundled_cpanel = bundled.path().join("cpanel");
    fs::create_dir(&bundled_cpanel).unwrap();
    fs::write(
        bundled_cpanel.join("manifest.yaml"),
        "name: cpanel\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: static\n",
    )
    .unwrap();
    fs::write(bundled_cpanel.join("index.html"), "bundled").unwrap();
    let app = build_pipeline(state_with_roots(
        bundled.path().to_path_buf(),
        overlay.path().to_path_buf(),
        user.path().to_path_buf(),
    ));
    let core_package = zip_package(&[
        (
            "manifest.yaml",
            "name: cpanel\nversion: \"2.0.0\"\nentrypoint: index.html\nkind: static\n",
        ),
        ("index.html", "overlay"),
    ]);

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        core_package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["origin"], "core_overlay");
    assert_eq!(json["defaultVersion"], "2.0.0");
    assert!(std::path::Path::new(json["source"].as_str().unwrap())
        .canonicalize()
        .unwrap()
        .starts_with(overlay.path().canonicalize().unwrap()));
    assert!(!user.path().join("cpanel").exists());

    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "user"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["origin"], "user");
    assert!(std::path::Path::new(json["source"].as_str().unwrap())
        .canonicalize()
        .unwrap()
        .starts_with(user.path().canonicalize().unwrap()));
}

fn cpanel_zip(version: &str, body: &str) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: cpanel\nversion: \"{version}\"\nentrypoint: index.html\nkind: static\n"
            ),
        ),
        ("index.html", body),
    ])
}

// D19: instalar pela Admin API um cPanel mais antigo que o ativo não o
// reativa — ele entra inativo, o default continua na versão ativa, e o
// caminho para ativá-lo é uma promoção explícita.
#[tokio::test]
async fn installing_an_older_cpanel_keeps_the_newer_one_active() {
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_roots(
        bundled.path().to_path_buf(),
        overlay.path().to_path_buf(),
        user.path().to_path_buf(),
    ));

    let (status, v2, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        cpanel_zip("2.0.0", "cpanel-two"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(v2["activation"], "active", "{text}");
    assert_eq!(v2["defaultVersion"], "2.0.0", "{text}");

    // O cPanel mais antigo entra inativo; o default segue na 2.0.0.
    let (status, v1, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        cpanel_zip("1.0.0", "cpanel-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(v1["activation"], "inactive", "{text}");
    assert_eq!(v1["defaultVersion"], "2.0.0", "{text}");

    // A rota sem versão continua servindo a 2.0.0.
    let (status, body) = body_of(app.clone(), "/cpanel/").await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert!(body.contains("cpanel-two"), "{body}");

    // Promover a 1.0.0 continua sendo o caminho para ativá-la.
    let (status, promoted, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/cpanel/promote?version=1.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(promoted["defaultVersion"], "1.0.0", "{text}");

    let (status, body) = body_of(app, "/cpanel/").await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert!(body.contains("cpanel-one"), "{body}");
}

// D23: instalar um cPanel mais novo com `?staged=true` não pode derrubar o
// cPanel ativo — é o promote que troca a versão.
#[tokio::test]
async fn staged_cpanel_install_keeps_the_active_one_until_promote() {
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_roots(
        bundled.path().to_path_buf(),
        overlay.path().to_path_buf(),
        user.path().to_path_buf(),
    ));

    let (status, v1, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        cpanel_zip("1.0.0", "cpanel-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(v1["activation"], "active", "{text}");
    assert_eq!(v1["defaultVersion"], "1.0.0", "{text}");

    // O cPanel novo chega staged — a versão ativa tem que continuar servida.
    let (status, v2, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install?staged=true",
        Some("test-root"),
        "application/zip",
        cpanel_zip("2.0.0", "cpanel-two"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(v2["staged"], true, "{text}");
    assert_eq!(v2["defaultVersion"], "1.0.0", "{text}");

    let (status, body) = body_of(app.clone(), "/cpanel/").await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert!(body.contains("cpanel-one"), "{body}");

    // O promote é que troca para a versão nova.
    let (status, promoted, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/cpanel/promote?version=2.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(promoted["defaultVersion"], "2.0.0", "{text}");

    let (status, body) = body_of(app, "/cpanel/").await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert!(body.contains("cpanel-two"), "{body}");
}

#[tokio::test]
async fn failed_on_deploy_health_check_keeps_candidate_unroutable() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        health_app_zip("2.0.0", 503),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_HEALTH_CHECK_FAILED");

    let (status, _, _) = send(
        app,
        "GET",
        "/health-app@2.0.0",
        None,
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        !root.path().join("health-app@2.0.0").exists(),
        "a candidate rejected by the on-deploy health gate must be removed from disk"
    );
}

// Mutation captured: dropping the `ManifestIndex::insert` call after the
// atomic rename (install writes to disk but never indexes) leaves the GET
// below at 404 and this test goes red.
#[tokio::test]
async fn install_zip_deploys_worker_without_restart() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "deployed-v1"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["name"], "zip-app");
    assert_eq!(json["version"], "1.0.0");
    assert_eq!(json["url"], "/zip-app");
    assert_eq!(json["kind"], "FetchHandler");

    let (status, _json, text) = send(
        app,
        "GET",
        "/zip-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(text, "deployed-v1");
}

// Mutation captured: extracting entries with `entry.name()` joined to the
// destination (instead of `enclosed_name`) writes `evil.txt` outside the
// staging dir and both assertions below go red.
#[tokio::test]
async fn install_rejects_zip_slip() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let malicious = zip_package(&[
        ("manifest.yaml", "name: evil-app\nentrypoint: index.ts\n"),
        ("../evil.txt", "escaped"),
    ]);
    let (status, json, _text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        malicious,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert!(
        !root.path().parent().unwrap().join("evil.txt").exists(),
        "zip-slip escaped the worker root"
    );
    assert!(
        fs::read_dir(root.path()).unwrap().next().is_none(),
        "failed install must not leave residue in the root"
    );
}

#[tokio::test]
async fn install_infers_manifestless_package_defaults_from_archive_name() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send_with_package_name(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zip_package(&[(
            "index.ts",
            "Deno.serve(() => new Response('manifestless-ok'));",
        )]),
        Some("manifestless-app.zip"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["name"], "manifestless-app");
    assert_eq!(json["version"], "latest");
    assert_eq!(json["kind"], "FetchHandler");

    let (status, _, text) = send(
        app,
        "GET",
        "/manifestless-app",
        None,
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(text, "manifestless-ok");
}

// Mutation captured: skipping entrypoint validation accepts arbitrary files
// as an app package and this test goes red.
#[tokio::test]
async fn install_rejects_package_without_entrypoint() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, _text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zip_package(&[("notes.txt", "not a worker")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["code"], "DEPLOY_INVALID_PACKAGE");
}

// Mutation captured: treating any presented key as root makes the invalid key
// deploy and the 401 assertion goes red.
#[tokio::test]
async fn install_requires_root_key() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, _json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        None,
        "application/zip",
        app_zip("1.0.0", "x"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("not-root"),
        "application/zip",
        app_zip("1.0.0", "x"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["code"], "UNAUTHORIZED");

    let (status, _json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "x"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
}

// Mutation captured: dropping the index COLLISION check (or the rollback of
// the target dir on insert failure) makes the second install return 201 and
// this test goes red.
#[tokio::test]
async fn install_duplicate_version_conflicts_and_new_version_coexists() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, _json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "deployed-v1"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");

    let (status, json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "deployed-v1-again"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        json["code"] == "COLLISION" || json["code"] == "DEPLOY_TARGET_EXISTS",
        "unexpected code: {json}"
    );

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("2.0.0", "deployed-v2"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["version"], "2.0.0");

    // latest resolves to the freshly installed v2.
    let (status, _json, text) = send(
        app,
        "GET",
        "/zip-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "deployed-v2");
}

fn write_manual_worker(root: &std::path::Path, name: &str, marker: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!("name: {name}\nversion: \"1.0.0\"\nentrypoint: index.html\n"),
    )
    .unwrap();
    fs::write(
        dir.join("index.html"),
        format!("<!doctype html><html><head></head><body>{marker}</body></html>"),
    )
    .unwrap();
}

#[tokio::test]
async fn worker_files_downloads_a_file_and_a_folder_zip() {
    let root = tempfile::tempdir().unwrap();
    write_manual_worker(root.path(), "download-app", "download-body");
    let assets = root.path().join("download-app/assets");
    fs::create_dir_all(assets.join("nested")).unwrap();
    fs::write(assets.join("plain.txt"), b"plain-bytes").unwrap();
    fs::write(assets.join("nested/deep.txt"), b"deep-bytes").unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, headers, body) = download(
        app.clone(),
        "/api/admin/workers/download-app/files/download?version=1.0.0&path=assets%2Fplain.txt",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"plain-bytes");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"plain.txt\""
    );

    let (status, headers, body) = download(
        app.clone(),
        "/api/admin/workers/download-app/files/download?version=1.0.0&path=assets",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/zip");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"assets.zip\""
    );
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let mut plain = String::new();
    std::io::Read::read_to_string(&mut archive.by_name("plain.txt").unwrap(), &mut plain).unwrap();
    assert_eq!(plain, "plain-bytes");
    let mut deep = String::new();
    std::io::Read::read_to_string(&mut archive.by_name("nested/deep.txt").unwrap(), &mut deep)
        .unwrap();
    assert_eq!(deep, "deep-bytes");

    let (status, headers, body) = download(
        app.clone(),
        "/api/admin/workers/download-app/files/download?version=1.0.0&path=",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/zip");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"download-app.zip\""
    );
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let mut manifest = String::new();
    std::io::Read::read_to_string(
        &mut archive.by_name("manifest.yaml").unwrap(),
        &mut manifest,
    )
    .unwrap();
    assert!(manifest.contains("name: download-app"));

    fs::write(root.path().join("secret.txt"), b"outside-worker").unwrap();
    let (status, _, _) = download(
        app.clone(),
        "/api/admin/workers/download-app/files/download?version=1.0.0&path=..%2Fsecret.txt",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    fs::write(
        root.path().join("download-app/oversized.bin"),
        vec![0_u8; edger_orchestrator::MAX_DEPLOY_PACKAGE_BYTES + 1],
    )
    .unwrap();
    let (status, _, _) = download(
        app,
        "/api/admin/workers/download-app/files/download?version=1.0.0&path=oversized.bin",
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn worker_files_listing_and_zip_hide_edge_r_bundle_artifacts() {
    let root = tempfile::tempdir().unwrap();
    write_manual_worker(root.path(), "hide-app", "hide-body");
    let dir = root.path().join("hide-app");
    // EdgeR's own bundle artifacts (EDG-20): the per-version cache dir with a
    // published bundle inside, and the legacy per-process tempdir shapes.
    let cache_key = dir.join(".edger-bundle-cache").join("v1-abc123");
    fs::create_dir_all(&cache_key).unwrap();
    fs::write(cache_key.join("x.bundle.mjs"), b"/*bundle*/").unwrap();
    fs::create_dir_all(dir.join(".edger-bundle-abc")).unwrap();
    fs::write(
        dir.join(".edger-bundle-abc").join("index.bundle.mjs"),
        b"/*stale*/",
    )
    .unwrap();
    fs::create_dir_all(dir.join(".edger-bridge-abc")).unwrap();
    fs::write(
        dir.join(".edger-bridge-abc").join("script.mjs"),
        b"/*script*/",
    )
    .unwrap();
    // A user dot-dir stays visible; an artifact nested under a user dir is
    // hidden at any depth.
    fs::create_dir_all(dir.join(".well-known")).unwrap();
    fs::write(dir.join(".well-known").join("a.txt"), b"dot-file").unwrap();
    fs::create_dir_all(dir.join("src").join(".edger-bundle-deep")).unwrap();
    fs::write(
        dir.join("src")
            .join(".edger-bundle-deep")
            .join("y.bundle.mjs"),
        b"/*deep*/",
    )
    .unwrap();
    fs::write(dir.join("src").join("visible.txt"), b"src-main").unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/hide-app/files?version=1.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let names: Vec<&str> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    for kept in ["index.html", "manifest.yaml", ".well-known", "src"] {
        assert!(names.contains(&kept), "missing from the listing: {kept}");
    }
    for hidden in [
        ".edger-bundle-cache",
        ".edger-bundle-abc",
        ".edger-bridge-abc",
    ] {
        assert!(!names.contains(&hidden), "leaked in the listing: {hidden}");
    }

    // The nested listing keeps the user dir visible and hides the artifact
    // one level down.
    let (status, json, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/hide-app/files?version=1.0.0&path=src",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let names: Vec<&str> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"visible.txt"), "{text}");
    assert!(!names.contains(&".edger-bundle-deep"), "{text}");

    let (status, _, body) = download(
        app.clone(),
        "/api/admin/workers/hide-app/files/download?version=1.0.0&path=",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let names: Vec<String> = archive
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .collect();
    for kept in [
        "manifest.yaml",
        "index.html",
        ".well-known/a.txt",
        "src/visible.txt",
    ] {
        assert!(
            names.iter().any(|name| name == kept),
            "missing from the zip: {kept}"
        );
    }
    assert!(
        names.iter().all(|name| !name.starts_with(".edger-")),
        "an EdgeR bundle artifact leaked into the zip: {names:?}"
    );
    let mut dot = String::new();
    std::io::Read::read_to_string(&mut archive.by_name(".well-known/a.txt").unwrap(), &mut dot)
        .unwrap();
    assert_eq!(dot, "dot-file");

    // A DIRECT path into a bundle artifact is 404, as if it did not exist
    // (listing and download, at the root and one level down).
    let (status, _, _) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/hide-app/files?version=1.0.0&path=.edger-bundle-cache",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/hide-app/files?version=1.0.0&path=.edger-bundle-cache%2Fv1-abc123",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = download(
        app.clone(),
        "/api/admin/workers/hide-app/files/download?version=1.0.0&path=.edger-bundle-cache",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = download(
        app,
        "/api/admin/workers/hide-app/files/download?version=1.0.0&path=.edger-bundle-cache%2Fv1-abc123",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn worker_files_rejects_uploads_to_core_origins() {
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    write_manual_worker(bundled.path(), "cpanel", "bundled-body");
    let app = build_pipeline(state_with_roots(
        bundled.path().to_path_buf(),
        overlay.path().to_path_buf(),
        user.path().to_path_buf(),
    ));

    let (status, _, text) = send(
        app,
        "POST",
        "/api/admin/workers/cpanel/files?version=1.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("index.html", "mutated")]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert!(fs::read_to_string(bundled.path().join("cpanel/index.html"))
        .unwrap()
        .contains("bundled-body"));
}

#[tokio::test]
async fn file_routes_gate_on_files_permissions_and_toggle_gates_enable() {
    let root = tempfile::tempdir().unwrap();
    write_manual_worker(root.path(), "gate-app", "gate-body");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    // files:read é o gate de listar/baixar: workers:read sozinho é 403.
    let (status, readonly, _) = create_key(app.clone(), &["workers:read"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let readonly_key = readonly["rawKey"].as_str().unwrap();
    let (status, denied, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/gate-app/files?version=1.0.0",
        Some(readonly_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(denied["code"], "FORBIDDEN");
    assert!(
        denied["message"].as_str().unwrap().contains("files:read"),
        "{text}"
    );
    let (status, denied, _) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/gate-app/files/download?version=1.0.0",
        Some(readonly_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");

    let (status, reader, _) = create_key(app.clone(), &["files:read"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let reader_key = reader["rawKey"].as_str().unwrap();
    let (status, listed, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/gate-app/files?version=1.0.0",
        Some(reader_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let names: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"index.html"), "{text}");
    let (status, _, _) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/gate-app/files/download?version=1.0.0",
        Some(reader_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // files:write é o gate do upload (e não a visibilidade): workers:install
    // sozinho é 403, e files:write aceita versão PÚBLICA de origem user.
    let (status, installer, _) = create_key(app.clone(), &["workers:install"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let installer_key = installer["rawKey"].as_str().unwrap();
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/gate-app/files?version=1.0.0",
        Some(installer_key),
        "application/zip",
        zip_package(&[("extra.txt", "nope")]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(denied["code"], "FORBIDDEN");

    let (status, writer, _) = create_key(app.clone(), &["files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let writer_key = writer["rawKey"].as_str().unwrap();
    let (status, uploaded, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/gate-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        zip_package(&[("extra.txt", "ok")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        uploaded["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "extra.txt"),
        "{text}"
    );

    // workers:toggle é o gate de enable/disable: workers:promote sozinho é 403.
    let (status, promoter, _) = create_key(app.clone(), &["workers:promote"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let promoter_key = promoter["rawKey"].as_str().unwrap();
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/gate-app/enable?version=1.0.0",
        Some(promoter_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(denied["code"], "FORBIDDEN");

    let (status, toggler, _) = create_key(app.clone(), &["workers:toggle"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let toggler_key = toggler["rawKey"].as_str().unwrap();
    let (status, enabled, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/gate-app/enable?version=1.0.0",
        Some(toggler_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(enabled["status"], "loaded");
    let (status, _, _) = send(
        app,
        "POST",
        "/api/admin/workers/gate-app/disable?version=1.0.0",
        Some(toggler_key),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// EDG-24: a `release` command runs outside the Deno sandbox as a subprocess
// of the EdgeR process, so only root may declare it — a non-root install is
// refused before any write and the command never runs.
#[tokio::test]
async fn non_root_install_with_release_is_refused_and_runs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, created, _) = create_key(app.clone(), &["workers:install"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let installer_key = created["rawKey"].as_str().unwrap();

    let package = zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: release-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);

    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some(installer_key),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");

    // a versão não aparece no inventário e o comando do release não rodou:
    // o arquivo-prova que a command grava não existe.
    let (status, list, text) = send(
        app,
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert!(
        list["workers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|worker| worker["name"] != "release-app"),
        "unexpected body: {text}"
    );
    assert!(!proof.exists());
}

// EDG-24: sem `release` no manifesto, a chave sem root continua instalando
// (sem regressão do escopo `workers:install`).
#[tokio::test]
async fn non_root_install_without_release_still_passes() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, created, _) = create_key(app.clone(), &["workers:install"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let installer_key = created["rawKey"].as_str().unwrap();

    let (status, installed, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some(installer_key),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["name"], "zip-app");
    assert_eq!(installed["release"], "not_configured");
}

// EDG-24: root declara `release` e o comando roda no install.
#[tokio::test]
async fn root_install_with_release_runs_the_command() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("root-release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let package = zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: root-release-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);

    let (status, installed, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["release"], "completed");
    assert!(proof.exists());
}

// EDG-24: `files:write` não-root não reescreve o manifest da raiz da versão
// com `release` não vazio — o upload inteiro é recusado antes de gravar
// qualquer arquivo.
#[tokio::test]
async fn non_root_files_upload_with_release_is_refused_and_leaves_disk_untouched() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("upload-release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let manifest_path = source.join("manifest.yaml");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let entrypoint_before = fs::read(source.join("index.ts")).unwrap();

    let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let writer_key = created["rawKey"].as_str().unwrap();

    let upload = zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);

    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");

    // nenhum arquivo foi gravado: manifest e index byte-idênticos e o
    // comando do `release` do upload não rodou.
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert!(!proof.exists());
}

// EDG-24: `.edger-release` é reservado para todos (inclusive root): o delete
// pela API de arquivos recusa com FORBIDDEN e o upload pula a entrada na raiz
// sem tocar o marcador existente.
#[tokio::test]
async fn release_marker_is_reserved_for_files_delete_and_upload() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    // root instala uma versão COM release: o marcador existe no disco.
    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: marker-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let marker = source.join(".edger-release");
    assert!(
        marker.is_file(),
        "the release marker must exist after a root install with release"
    );

    // delete recusa o marcador na raiz da versão (mesmo para root) e ele
    // continua no disco.
    let (status, result, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/marker-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": [".edger-release"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(result["deleted"], serde_json::json!([]));
    assert_eq!(result["errors"][0]["code"], "FORBIDDEN");
    assert_eq!(result["errors"][0]["message"], "reserved file");
    assert!(
        marker.is_file(),
        "the marker must survive the refused delete"
    );

    // upload pula a entrada `.edger-release` na raiz: o conteúdo do
    // marcador existente sobrevive e a entrada comum é gravada.
    fs::write(&marker, "sentinel\n").unwrap();
    let (status, _, text) = send(
        app,
        "POST",
        "/api/admin/workers/marker-app/files?version=1.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[(".edger-release", "shipped\n"), ("extra.txt", "ok")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "sentinel\n",
        "the upload must skip the reserved marker entry, not replace it"
    );
    assert!(source.join("extra.txt").is_file());
}

// EDG-24: o subprocesso de `release` parte de um ambiente limpo — só
// PATH/HOME/TMPDIR/LANG/LC_ALL do processo + o `env` do manifesto — e nunca
// vê `ROOT_API_KEY`/`EDGER_ROOT_KEY_FILE`.
#[tokio::test]
async fn release_command_runs_with_a_clean_environment() {
    let root = tempfile::tempdir().unwrap();
    let env_dump = root.path().join("release-env.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    // credenciais que o processo de teste carrega e o release não pode ver.
    // O guard limpa no Drop para uma falha de assertão não vazar para os
    // demais testes do mesmo binário.
    struct EnvGuard(&'static str);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }
    std::env::set_var("ROOT_API_KEY", "test-secret-root-key");
    std::env::set_var("EDGER_ROOT_KEY_FILE", "/nonexistent/root-key");
    let _root_key_guard = EnvGuard("ROOT_API_KEY");
    let _root_key_file_guard = EnvGuard("EDGER_ROOT_KEY_FILE");

    let package = zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: env-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"env > {}\"\nenv:\n  RELEASE_PROOF_VAR: marker-value\n",
                env_dump.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);

    let (status, installed, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["release"], "completed");

    let env: std::collections::BTreeMap<String, String> = fs::read_to_string(&env_dump)
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    assert_eq!(
        env.get("RELEASE_PROOF_VAR"),
        Some(&"marker-value".to_string())
    );
    assert!(!env.contains_key("ROOT_API_KEY"), "env dump: {env:?}");
    assert!(
        !env.contains_key("EDGER_ROOT_KEY_FILE"),
        "env dump: {env:?}"
    );
    // o pass-through do toolchain sobrevive ao ambiente limpo.
    assert!(env.contains_key("PATH"), "env dump: {env:?}");
}

// EDG-24 revisão F1: "raiz da versão" é o destino canônico, não a grafia —
// `path=.` é um alias da raiz e recebe a mesma recusa do upload canônico.
#[tokio::test]
async fn non_root_files_upload_to_dot_alias_with_release_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("dot-upload-release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let manifest_path = source.join("manifest.yaml");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let entrypoint_before = fs::read(source.join("index.ts")).unwrap();

    let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let writer_key = created["rawKey"].as_str().unwrap();

    let upload = zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);

    // `path=.` resolve para a raiz da versão: mesma recusa, disco intacto.
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0&path=.",
        Some(writer_key),
        "application/zip",
        upload.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert!(!proof.exists());

    // o upload do mesmo zip num subcaminho continua permitido: o manifest
    // lá não é o manifest da raiz da versão.
    let (status, _payload, text) = send(
        app,
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0&path=docs",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
}

// EDG-24 revisão F1: delete do marcador por um alias de caminho (`./`)
// continua reservado — o pai canônico do alvo é a raiz da versão.
#[tokio::test]
async fn dot_alias_delete_of_release_marker_is_refused_per_path() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: dot-marker-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let marker = source.join(".edger-release");
    assert!(marker.is_file());

    // `./.edger-release` graficamente diferente, canonicamente a raiz:
    // o lote responde 200 com o erro por caminho FORBIDDEN e o marcador
    // continua no disco.
    let (status, result, text) = send(
        app,
        "POST",
        "/api/admin/workers/dot-marker-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["./.edger-release"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(result["deleted"], serde_json::json!([]));
    assert_eq!(result["errors"][0]["path"], "./.edger-release");
    assert_eq!(result["errors"][0]["code"], "FORBIDDEN");
    assert_eq!(result["errors"][0]["message"], "reserved file");
    assert!(marker.is_file(), "the marker must survive the alias delete");
}

// EDG-24 revisão F2: a recusa é monotônica — dois manifests de raiz, em
// qualquer ordem (e o loader escolhe `manifest.yaml` primeiro), um com
// `release` recusa o upload inteiro.
#[tokio::test]
async fn dual_manifest_upload_with_release_is_refused_in_both_orders() {
    for (name, manifest_yaml, manifest_yml) in [
        (
            "dual-a",
            Some(
                "name: dual-a\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
            ),
            None,
        ),
        (
            "dual-b",
            None,
            Some(
                "name: dual-b\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
            ),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let state = state_with_root_and_keys(root.path().to_path_buf());
        let app = build_pipeline(state);

        let (status, installed, text) = send(
            app.clone(),
            "POST",
            "/api/admin/workers/install",
            Some("test-root"),
            "application/zip",
            zip_package(&[
                (
                    "manifest.yaml",
                    &format!("name: {name}\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n"),
                ),
                ("index.ts", "Deno.serve(() => new Response('ok'));"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
        let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
        let manifest_before = fs::read(source.join("manifest.yaml")).unwrap();

        let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
        assert_eq!(status, StatusCode::CREATED);
        let writer_key = created["rawKey"].as_str().unwrap();

        let mut files: Vec<(&str, String)> = Vec::new();
        if let Some(release_manifest) = manifest_yaml {
            files.push(("manifest.yaml", release_manifest.to_string()));
            files.push(("manifest.yml", format!("name: {name}\nversion: \"1.0.0\"\nentrypoint: index.ts\n")));
        } else {
            files.push(("manifest.yml", manifest_yml.unwrap().to_string()));
            files.push(("manifest.yaml", format!("name: {name}\nversion: \"1.0.0\"\nentrypoint: index.ts\n")));
        }
        let upload = zip_package(&files.iter().map(|(n, c)| (*n, c.as_str())).collect::<Vec<_>>());

        let (status, denied, text) = send(
            app,
            "POST",
            &format!("/api/admin/workers/{name}/files?version=1.0.0"),
            Some(writer_key),
            "application/zip",
            upload,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
        assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");
        assert_eq!(fs::read(source.join("manifest.yaml")).unwrap(), manifest_before);
    }
}

// EDG-103: só o segundo manifesto do ZIP declara `release`. Olhar apenas o
// primeiro deixaria passar um comando que roda fora do sandbox.
#[tokio::test]
async fn release_only_in_the_second_uploaded_manifest_is_refused() {
    let clean = "name: second\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n";
    let release = format!("{clean}release: \"true\"\n");
    for (first, second) in [
        ("manifest.yml", "manifest.yaml"),
        ("manifest.yaml", "manifest.yml"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("second@1.0.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.yaml"), clean).unwrap();
        fs::write(dir.join("index.ts"), "export default () => new Response();").unwrap();
        let app = build_pipeline(state_with_root_and_keys(root.path().to_path_buf()));
        let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
        assert_eq!(status, StatusCode::CREATED);
        let upload = |second_manifest: &str| {
            send(
                app.clone(),
                "POST",
                "/api/admin/workers/second/files?version=1.0.0",
                created["rawKey"].as_str(),
                "application/zip",
                zip_package(&[(first, clean), (second, second_manifest)]),
            )
        };
        let (status, denied, text) = upload(&release).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
        assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");
        assert_eq!(
            fs::read_to_string(dir.join("manifest.yaml")).unwrap(),
            clean
        );
        assert!(!dir.join("manifest.yml").exists());
        // Control: without `release`, what is left to refuse is the second
        // manifest itself (EDG-109).
        let (status, denied, text) = upload(clean).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
        assert_eq!(denied["code"], "DEPLOY_INVALID_PACKAGE");
        assert!(!dir.join("manifest.yml").exists());
    }
}

// EDG-24 revisão F3: um `.edger-release` embarcado num pacote desembrulhado
// (subpasta única) não pode suprimir o release da versão nova — o marcador
// final é o que o EdgeR escreve após rodar (ou ausente, sem release).
#[tokio::test]
async fn wrapped_package_release_marker_is_purged_on_install() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    // (a) root + release: o marcador final é o que o EdgeR escreve.
    let wrapped = zip_package(&[
        (
            "wrap/manifest.yaml",
            "name: wrapped-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("wrap/index.ts", "Deno.serve(() => new Response('ok'));"),
        ("wrap/.edger-release", "shipped"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        wrapped,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["release"], "completed");
    let marker = std::path::Path::new(installed["source"].as_str().unwrap()).join(".edger-release");
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "released\n",
        "the shipped marker must be purged; the deploy reports completed only when the command really ran"
    );

    // (b) não-root + release no pacote embrulhado: recusa, sem versão nova.
    let (status, created, _) = create_key(app.clone(), &["workers:install"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let installer_key = created["rawKey"].as_str().unwrap();
    let wrapped_nonroot = zip_package(&[
        (
            "wrap/manifest.yaml",
            "name: wrapped-nonroot\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("wrap/index.ts", "Deno.serve(() => new Response('ok'));"),
        ("wrap/.edger-release", "shipped"),
    ]);
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some(installer_key),
        "application/zip",
        wrapped_nonroot,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");

    // (c) root sem release: o marcador embarcado não fica no disco.
    let wrapped_plain = zip_package(&[
        (
            "wrap/manifest.yaml",
            "name: wrapped-plain\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        ),
        ("wrap/index.ts", "Deno.serve(() => new Response('ok'));"),
        ("wrap/.edger-release", "shipped"),
    ]);
    let (status, installed, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        wrapped_plain,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["release"], "not_configured");
    assert!(
        !std::path::Path::new(installed["source"].as_str().unwrap())
            .join(".edger-release")
            .exists(),
        "a shipped marker without release must not survive the install"
    );
}

// EDG-24 revisão G2: nomes de manifesto sem distinção de caixa —
// `MANIFEST.YAML` e `Manifest.yml` são o manifesto da raiz em filesystem
// case-insensitive e a recusa de não-root tem que cobri-los.
#[tokio::test]
async fn upper_case_manifest_upload_with_release_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("upper-upload-release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let manifest_path = source.join("manifest.yaml");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let entrypoint_before = fs::read(source.join("index.ts")).unwrap();

    let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let writer_key = created["rawKey"].as_str().unwrap();

    // `MANIFEST.YAML` (caixa total) com release: recusa, disco intacto.
    let upload = zip_package(&[
        (
            "MANIFEST.YAML",
            &format!(
                "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert!(!proof.exists());

    // `Manifest.yml` (caixa mista, outro nome): mesma recusa.
    let upload = zip_package(&[
        (
            "Manifest.yml",
            &format!(
                "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);
    let (status, denied, text) = send(
        app,
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert!(!proof.exists());
}

// EDG-24 revisão G2: delete do marcador por variante de caixa (`.EDGER-RELEASE`)
// é recusado pela regra de NOME (pai canônico + nome reservado), antes do
// check de existência — em Linux o arquivo com essa caixa nem existe e o
// marcador canônico continua intacto.
#[tokio::test]
async fn upper_case_release_marker_delete_is_refused_per_path() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: upper-marker-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let marker = source.join(".edger-release");
    assert!(
        marker.is_file(),
        "the release marker must exist after a root install with release"
    );

    // `.EDGER-RELEASE`: variante de caixa do nome reservado. A recusa roda
    // antes da existência — em filesystem case-sensitive esse arquivo não
    // existe e o teste prova a regra de nome, não o filesystem.
    let (status, result, text) = send(
        app,
        "POST",
        "/api/admin/workers/upper-marker-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": [".EDGER-RELEASE"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(result["deleted"], serde_json::json!([]));
    assert_eq!(result["errors"][0]["path"], ".EDGER-RELEASE");
    assert_eq!(result["errors"][0]["code"], "FORBIDDEN");
    assert_eq!(result["errors"][0]["message"], "reserved file");
    assert!(
        marker.is_file(),
        "the marker must survive the refused delete"
    );
}

// EDG-24 revisão G2: upload com variantes de caixa dos marcadores reservados
// na raiz — as entradas são puladas (nem o marcador existente é substituído,
// nem os nomes com caixa diferente chegam a ser criados).
#[tokio::test]
async fn upper_case_marker_entries_are_skipped_on_upload() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: skip-marker-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let marker = source.join(".edger-release");
    fs::write(&marker, "sentinel\n").unwrap();

    // Variantes de caixa dos dois marcadores + um arquivo comum na raiz.
    let (status, _, text) = send(
        app,
        "POST",
        "/api/admin/workers/skip-marker-app/files?version=1.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[
            (".Edger-Release", "variant\n"),
            (".EDGER-Enabled", "true\n"),
            ("extra.txt", "ok\n"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    // Regra de NOME (não de filesystem): em APFS a variante de caixa nem
    // existe como nome distinto, então o teste compara os nomes exatos da
    // listagem — se a skip falhar, o nome com caixa diferente aparece aqui
    // (em Linux, filesystem case-sensitive, a entrada seria criada).
    let listing: Vec<String> = std::fs::read_dir(source.as_path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        listing.iter().any(|n| n == "extra.txt"),
        "listing: {listing:?}"
    );
    assert!(
        !listing.iter().any(|n| n == ".Edger-Release"),
        "listing: {listing:?}"
    );
    assert!(
        !listing.iter().any(|n| n == ".EDGER-Enabled"),
        "listing: {listing:?}"
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "sentinel\n",
        "the upload must skip the reserved marker entries, not replace them"
    );
}

// EDG-24 emenda 3: alias Unicode do manifesto (`manifeſt.yaml`, long s
// U+017F — no APFS é o próprio arquivo `manifest.yaml`) — não root:
// recusa com release E sem release (defesa extra); o alias nunca é gravado.
#[tokio::test]
async fn unicode_manifest_alias_upload_by_non_root_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let proof = root.path().join("unicode-upload-release-ran.txt");
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let manifest_path = source.join("manifest.yaml");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let entrypoint_before = fs::read(source.join("index.ts")).unwrap();

    let (status, created, _) = create_key(app.clone(), &["files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let writer_key = created["rawKey"].as_str().unwrap();

    // (a) `manifeſt.yaml` COM release: recusa.
    let upload = zip_package(&[
        (
            "manife\u{17F}t.yaml",
            &format!(
                "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch {}\"\n",
                proof.display()
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");

    // (b) a MESMA entrada SEM release: recusa pela defesa extra — o alias
    // Unicode do manifesto nunca é gravado por quem não é root.
    let upload = zip_package(&[
        (
            "manife\u{17F}t.yaml",
            "name: zip-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('edited'));"),
    ]);
    let (status, denied, text) = send(
        app,
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some(writer_key),
        "application/zip",
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unexpected body: {text}");
    assert_eq!(denied["code"], "RELEASE_REQUIRES_ROOT");

    // Regra de nome (Linux e APFS): sem a entrada de alias na listagem
    // (nome exato), manifest/entrypoint byte-idênticos e release não rodou.
    let listing: Vec<String> = std::fs::read_dir(source.as_path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !listing.iter().any(|n| n == "manife\u{17F}t.yaml"),
        "listing: {listing:?}"
    );
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert!(!proof.exists());
}

// EDG-24 emenda 3: delete do marcador por alias Unicode (`.edger-releaſe`,
// long s U+017F) é recusado pela regra de nome — em Linux o arquivo com
// essa grafia nem existe (o check roda antes da existência); no APFS ele
// É o marcador.
#[tokio::test]
async fn unicode_release_marker_delete_is_refused_per_path() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let package = zip_package(&[
        (
            "manifest.yaml",
            "name: unicode-marker-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('ok'));"),
    ]);
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        package,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let marker = source.join(".edger-release");
    assert!(
        marker.is_file(),
        "the release marker must exist after a root install with release"
    );

    let (status, result, text) = send(
        app,
        "POST",
        "/api/admin/workers/unicode-marker-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": [".edger-relea\u{17F}e"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(result["deleted"], serde_json::json!([]));
    assert_eq!(result["errors"][0]["path"], ".edger-relea\u{17F}e");
    assert_eq!(result["errors"][0]["code"], "FORBIDDEN");
    assert_eq!(result["errors"][0]["message"], "reserved file");
    assert!(
        marker.is_file(),
        "the marker must survive the refused delete"
    );
}

// EDG-24 emenda 3: um `.edger-releaſe` (long s) embarcado num pacote
// embrulhado cai no purge — o marcador final é o que o EdgeR escreve após
// rodar a command.
#[tokio::test]
async fn unicode_marker_in_wrapped_package_is_purged_on_install() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    let wrapped = zip_package(&[
        (
            "wrap/manifest.yaml",
            "name: unicode-wrapped-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        ),
        ("wrap/index.ts", "Deno.serve(() => new Response('ok'));"),
        ("wrap/.edger-relea\u{17F}e", "shipped\n"),
    ]);
    let (status, installed, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        wrapped,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(installed["release"], "completed");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    // Regra de nome: a variante embarcada (nome exato) não fica e o
    // marcador final é o do EdgeR.
    let listing: Vec<String> = std::fs::read_dir(source.as_path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !listing.iter().any(|n| n == ".edger-relea\u{17F}e"),
        "listing: {listing:?}"
    );
    assert_eq!(
        fs::read_to_string(source.join(".edger-release")).unwrap(),
        "released\n",
        "the shipped variant must be purged; release: completed only when the command really ran"
    );
}

#[tokio::test]
async fn files_delete_removes_batch_with_partial_errors_and_bumps_revision() {
    let root = tempfile::tempdir().unwrap();
    write_manual_worker(root.path(), "delete-app", "delete-body");
    let dir = root.path().join("delete-app");
    fs::create_dir_all(dir.join("assets/nested")).unwrap();
    fs::create_dir_all(dir.join("docs")).unwrap();
    fs::write(dir.join("top.txt"), b"top").unwrap();
    fs::write(dir.join("assets/plain.txt"), b"plain").unwrap();
    fs::write(dir.join("assets/nested/deep.txt"), b"deep").unwrap();
    fs::write(dir.join("docs/notes.txt"), b"notes").unwrap();
    // Marcador real na raiz (como numa versão instalada) e um arquivo
    // reservado em nível mais fundo: os dois resistem ao lote.
    fs::write(dir.join(".edger-revision"), "v-test-1\n").unwrap();
    fs::write(dir.join("docs/.edger-revision"), b"rev-doc").unwrap();
    let state = state_with_root_and_keys(root.path().to_path_buf());
    let app = build_pipeline(state);

    // Sem files:delete: 403 mesmo com o resto das permissões de arquivos.
    let (status, reader, _) = create_key(app.clone(), &["files:read", "files:write"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let reader_key = reader["rawKey"].as_str().unwrap();
    let (status, denied, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/delete-app/files/delete?version=1.0.0",
        Some(reader_key),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["top.txt"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(denied["code"], "FORBIDDEN");

    // Lote com falha parcial por item: arquivo + pastas somem; raiz, "..",
    // .edger-revision (em qualquer nível) e inexistente viram erro do item —
    // e a resposta continua 200.
    let (status, result, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/delete-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({
            "paths": [
                "top.txt",
                "assets",
                "docs/.edger-revision",
                "docs",
                "/",
                "..",
                ".edger-revision",
                "ghost.txt"
            ]
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        result["deleted"],
        serde_json::json!(["top.txt", "assets", "docs"])
    );
    let code_of = |path: &str| {
        result["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|error| error["path"] == path)
            .unwrap()
            .clone()
    };
    assert_eq!(code_of("/")["code"], "VALIDATION_ERROR");
    assert!(code_of("/")["message"]
        .as_str()
        .unwrap()
        .contains("use the version delete"));
    assert_eq!(code_of("..")["code"], "FORBIDDEN");
    assert_eq!(code_of(".edger-revision")["code"], "FORBIDDEN");
    assert_eq!(code_of(".edger-revision")["message"], "reserved file");
    assert_eq!(code_of("docs/.edger-revision")["code"], "FORBIDDEN");
    assert_eq!(code_of("ghost.txt")["code"], "NOT_FOUND");
    assert!(result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["name"] != "assets" && entry["name"] != "top.txt",));
    assert!(!dir.join("assets").exists(), "recursive folder delete");
    assert!(!dir.join("top.txt").exists());
    assert!(
        dir.join("manifest.yaml").exists(),
        "version root must survive"
    );
    assert!(
        dir.join(".edger-revision").exists(),
        "the reserved marker must survive"
    );
    let bumped = result["revision"].as_str().unwrap().to_string();
    assert_ne!(bumped, "v-test-1", "a delete must advance the CAS revision");

    // Nada apagado (todos os itens falharam): mesma resposta, deleted vazio,
    // erros por item, e a revisão NÃO avança.
    let (status, none, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/delete-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["ghost.txt"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(none["deleted"], serde_json::json!([]));
    assert_eq!(none["errors"].as_array().unwrap().len(), 1);
    assert_eq!(
        none["revision"], bumped,
        "an all-failed batch must not bump the revision"
    );
}

#[tokio::test]
async fn files_delete_removes_symlinks_without_following_them() {
    let root = tempfile::tempdir().unwrap();
    write_manual_worker(root.path(), "link-app", "link-body");
    let dir = root.path().join("link-app");
    // Marcador com estado staged: tem que sobreviver a qualquer alias.
    fs::write(dir.join(".edger-revision"), "v-marker\nstaged=true\n").unwrap();
    std::os::unix::fs::symlink(".", dir.join("root-alias")).unwrap();
    std::os::unix::fs::symlink(".edger-revision", dir.join("marker-alias")).unwrap();
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious.txt"), b"keep").unwrap();
    let state = state_with_root(root.path().to_path_buf());
    // Depois da carga, que recusa um link para fora da versão (EDG-106).
    std::os::unix::fs::symlink("../outside", dir.join("outside-alias")).unwrap();
    let app = build_pipeline(state);

    // root-alias -> .: apaga só o link; a versão continua íntegra.
    let (status, root_alias, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/link-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["root-alias"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(root_alias["deleted"], serde_json::json!(["root-alias"]));
    assert!(!dir.join("root-alias").exists(), "only the link goes");
    assert!(dir.join("index.html").exists(), "version must survive");
    assert!(dir.join(".edger-revision").exists());

    // marker-alias -> .edger-revision: só o link some; o marcador continua
    // lá e o estado staged sobrevive (o bump avança só a revisão).
    let (status, marker_alias, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/link-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["marker-alias"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(marker_alias["deleted"], serde_json::json!(["marker-alias"]));
    assert!(!dir.join("marker-alias").exists());
    let marker = fs::read_to_string(dir.join(".edger-revision")).unwrap();
    assert!(
        marker.contains("staged=true"),
        "the marker (and its staged state) must survive: {marker}"
    );

    // outside-alias -> ../outside: o link é apagado como link, sem tocar no
    // destino fora da versão.
    let (status, outside_alias, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/link-app/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["outside-alias"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        outside_alias["deleted"],
        serde_json::json!(["outside-alias"])
    );
    assert!(!dir.join("outside-alias").exists());
    assert!(
        outside.join("precious.txt").exists(),
        "the symlink target must survive"
    );
}

#[tokio::test]
async fn files_delete_refuses_core_workers_and_out_of_bounds_batches() {
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    write_manual_worker(bundled.path(), "cpanel", "bundled-body");
    let app = build_pipeline(state_with_roots(
        bundled.path().to_path_buf(),
        overlay.path().to_path_buf(),
        user.path().to_path_buf(),
    ));

    // Origem core é somente leitura, como no upload.
    let (status, core, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/cpanel/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": ["index.html"] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(core["code"], "FORBIDDEN");

    // Lote vazio ou acima do teto (1000) são VALIDATION_ERROR (400).
    let (status, empty, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/cpanel/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": [] })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(empty["code"], "VALIDATION_ERROR");
    let huge: Vec<String> = (0..1001).map(|index| format!("f{index}.txt")).collect();
    let (status, too_many, text) = send(
        app,
        "POST",
        "/api/admin/workers/cpanel/files/delete?version=1.0.0",
        Some("test-root"),
        "application/json",
        serde_json::to_vec(&serde_json::json!({ "paths": huge })).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(too_many["code"], "VALIDATION_ERROR");
}

// Mutation captured: making rescan apply behave like dry-run (never touching
// the index) keeps the manual worker at 404 after apply and this test goes
// red.
#[tokio::test]
async fn rescan_indexes_manually_copied_worker_and_removes_deleted_one() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    write_manual_worker(root.path(), "manual-app", "manual-online");

    // Dry-run reports the diff without applying it.
    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/rescan",
        Some("test-root"),
        "application/json",
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(json["dryRun"], true);
    assert_eq!(json["added"][0], "manual-app@1.0.0");
    let (status, _json, _text) = send(
        app.clone(),
        "GET",
        "/manual-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "dry-run must not index");

    // Apply indexes the worker; it serves without restart.
    let (status, json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/rescan",
        Some("test-root"),
        "application/json",
        br#"{"dryRun":false}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["added"][0], "manual-app@1.0.0");
    let (status, _json, text) = send(
        app.clone(),
        "GET",
        "/manual-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert!(text.contains("manual-online"));

    // Deleting from disk + apply removes it from the index.
    fs::remove_dir_all(root.path().join("manual-app")).unwrap();
    let (status, json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/rescan",
        Some("test-root"),
        "application/json",
        br#"{"dryRun":false}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["removed"][0], "manual-app@1.0.0");
    let (status, _json, _text) = send(
        app,
        "GET",
        "/manual-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// Mutation captured: a dry-run that mutates the index reports an empty diff
// on the second call and the repeated-diff assertion goes red.
#[tokio::test]
async fn rescan_dry_run_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));
    write_manual_worker(root.path(), "idem-app", "idem");

    for _ in 0..2 {
        let (status, json, _text) = send(
            app.clone(),
            "POST",
            "/api/admin/workers/rescan",
            Some("test-root"),
            "application/json",
            b"{}".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["added"][0], "idem-app@1.0.0");
        assert_eq!(json["removed"].as_array().unwrap().len(), 0);
    }
}

// Mutation captured: raising the install route's package limit accepts the
// oversized package and this test goes red.
#[tokio::test]
async fn install_rejects_body_above_cap() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let oversized = vec![0u8; edger_orchestrator::MAX_DEPLOY_PACKAGE_BYTES + 1];
    let (status, _json, _text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        oversized,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

async fn body_of(app: Router, uri: &str) -> (StatusCode, String) {
    let (status, _json, text) =
        send(app, "GET", uri, Some("test-root"), "text/plain", Vec::new()).await;
    (status, text)
}

// Mutation captured: making `latest` resolution ignore the `enabled` flag (or
// making disable target the wrong version) breaks the rollback: after
// disabling v2, `/zip-app` would still serve v2 and the rollback assertion
// goes red.
#[tokio::test]
async fn deploy_v2_then_rollback_to_v1() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    for (version, marker) in [("1.0.0", "deployed-v1"), ("2.0.0", "deployed-v2")] {
        let (status, _json, text) = send(
            app.clone(),
            "POST",
            "/api/admin/workers/install",
            Some("test-root"),
            "application/zip",
            app_zip(version, marker),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "install {version}: {text}");
    }

    // latest serves the freshly installed v2.
    assert_eq!(
        body_of(app.clone(), "/zip-app").await,
        (StatusCode::OK, "deployed-v2".into())
    );
    // pinned routes serve their exact version.
    assert_eq!(
        body_of(app.clone(), "/zip-app@1.0.0").await,
        (StatusCode::OK, "deployed-v1".into())
    );
    assert_eq!(
        body_of(app.clone(), "/zip-app@2.0.0").await,
        (StatusCode::OK, "deployed-v2".into())
    );

    // Rollback: disable v2 -> latest falls back to v1 without a restart.
    let (status, json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/disable?version=2.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "disabled");
    assert_eq!(
        body_of(app.clone(), "/zip-app").await,
        (StatusCode::OK, "deployed-v1".into())
    );
    // pinned v1 keeps serving throughout the cycle.
    assert_eq!(
        body_of(app.clone(), "/zip-app@1.0.0").await,
        (StatusCode::OK, "deployed-v1".into())
    );

    // Re-enable v2 -> latest returns to v2 (roll-forward).
    let (status, _json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/enable?version=2.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body_of(app.clone(), "/zip-app").await,
        (StatusCode::OK, "deployed-v2".into())
    );

    // Disabling the OLDER version (not latest) must target exactly v1: latest
    // stays v2 and the pinned v1 route stops resolving. Holds only if disable
    // honors the requested version instead of always hitting latest.
    // Mutation captured: making disable ignore `version` and always target
    // latest disables v2 here, so `/zip-app` drops to v1 and this goes red.
    let (status, _json, _text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/disable?version=1.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body_of(app.clone(), "/zip-app").await,
        (StatusCode::OK, "deployed-v2".into())
    );
    assert_eq!(
        body_of(app, "/zip-app@1.0.0").await.0,
        StatusCode::NOT_FOUND
    );
}

// Mutation captured: dropping the per-version status in the admin listing (or
// listing only one version per name) makes this per-version state assertion go
// red.
#[tokio::test]
async fn admin_lists_each_version_with_its_state() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    for version in ["1.0.0", "2.0.0"] {
        send(
            app.clone(),
            "POST",
            "/api/admin/workers/install",
            Some("test-root"),
            "application/zip",
            app_zip(version, version),
        )
        .await;
    }
    send(
        app.clone(),
        "POST",
        "/api/admin/workers/zip-app/disable?version=2.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;

    let (status, json, _text) = send(
        app,
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<_> = json["workers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["name"] == "zip-app")
        .map(|w| {
            (
                w["version"].as_str().unwrap(),
                w["status"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(rows.contains(&("1.0.0", "loaded")), "rows: {rows:?}");
    assert!(rows.contains(&("2.0.0", "disabled")), "rows: {rows:?}");
}

// A public worker whose handler throws on first request — exercises the
// per-worker error log.
fn throwing_public_zip() -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            "name: boom-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        ),
        (
            "index.ts",
            "Deno.serve(() => { throw new Error(\"boom on first request\"); });",
        ),
    ])
}

// Mutation captured: dropping the installed worker identity from the response
// makes the cPanel unable to link to the new worker and breaks these assertions.
#[tokio::test]
async fn install_response_reports_worker_identity() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "x"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["name"], "zip-app");
    assert_eq!(json["version"], "1.0.0");
    assert_eq!(json["url"], "/zip-app");

    let (status, json, _text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        throwing_public_zip(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json["name"], "boom-app");
    assert_eq!(json["url"], "/boom-app");
}

// Mutation captured: not recording worker dispatch errors (or the errors
// endpoint ignoring the per-worker log) leaves `errors` empty and this goes
// red.
#[tokio::test]
async fn worker_first_request_error_is_visible_via_admin_api() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        throwing_public_zip(),
    )
    .await;

    // No errors before the first request.
    let (status, json, _text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/boom-app/errors",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["errors"].as_array().unwrap().len(), 0);

    // First request fails (handler throws) -> surfaces a 5xx.
    let (status, _json, _text) = send(
        app.clone(),
        "GET",
        "/boom-app",
        None,
        "text/plain",
        Vec::new(),
    )
    .await;
    assert!(
        status.is_server_error(),
        "expected worker error, got {status}"
    );

    // The failure is now visible per worker, without stdout diving.
    let (status, json, _text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/boom-app/errors",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let errors = json["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "unexpected: {json}");
    assert_eq!(errors[0]["code"], "WORKER_ERROR");
    assert!(errors[0]["status"].as_u64().unwrap() >= 500);
    assert!(!errors[0]["requestId"].as_str().unwrap().is_empty());
    // Mutation captured: dropping ANSI stripping in `record` leaves terminal
    // escape codes in the stored message and this goes red.
    assert!(
        !errors[0]["message"].as_str().unwrap().contains('\u{1b}'),
        "message must be ANSI-stripped"
    );

    // The Workers listing summary reflects the same failure per worker.
    // Mutation captured: an empty/omitted summary makes the count assertion red.
    let (status, json, _text) = send(
        app,
        "GET",
        "/api/admin/workers/error-summary",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json["summary"]["boom-app"]["count"], 1,
        "unexpected: {json}"
    );
    assert_eq!(
        json["summary"]["boom-app"]["latest"]["code"],
        "WORKER_ERROR"
    );
}

fn worker_zip(name: &str, version: &str, visibility: &str, marker: &str) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: {name}\nversion: \"{version}\"\nvisibility: {visibility}\nentrypoint: index.ts\nkind: fetch\n"
            ),
        ),
        ("index.ts", "Deno.serve(() => new Response('unused'));"),
        ("marker.txt", marker),
    ])
}

#[tokio::test]
async fn force_install_replaces_internal_draft_and_rejects_public_release() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let pool = state.pool.clone();
    let app = build_pipeline(state);

    let (status, install_json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("live-draft", "0.0.0", "internal", "before"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let revision = install_json["revision"].as_str().unwrap().to_string();
    assert!(!revision.is_empty(), "install must return the CAS revision");
    let (status, _, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/live-draft/invoke",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "before");
    assert_eq!(pool.len(), 1, "first invocation should warm one process");

    // Autosave stale (revisão inventada) é recusado ANTES do swap.
    let (status, stale_json, _) = send_force_install(
        app.clone(),
        worker_zip("live-draft", "0.0.0", "internal", "after"),
        Some("not-the-current-revision"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale_json["code"], "DEPLOY_REVISION_STALE");

    // Force sem a revisão esperada não é CAS - recusado.
    let (status, missing_json, _) = send_force_install(
        app.clone(),
        worker_zip("live-draft", "0.0.0", "internal", "after"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(missing_json["code"], "DEPLOY_REVISION_REQUIRED");

    let (status, json, text) = send_force_install(
        app.clone(),
        worker_zip("live-draft", "0.0.0", "internal", "after"),
        Some(&revision),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["name"], "live-draft");
    let next_revision = json["revision"].as_str().unwrap();
    assert_ne!(
        next_revision, revision,
        "a replaced draft must advance its revision"
    );
    let (status, _, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/live-draft/invoke",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text, "after",
        "the warm draft isolate must be recycled after the atomic swap"
    );

    let (status, _, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("release-app", "1.0.0", "public", "release"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, json, _) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install?force=true",
        Some("test-root"),
        "application/zip",
        worker_zip("release-app", "1.0.0", "public", "mutated"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "DEPLOY_PUBLIC_VERSION_IMMUTABLE");

    let (status, json, _) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("live-draft", "0.0.0", "internal", "duplicate"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "COLLISION");
}

#[tokio::test]
async fn install_refusal_names_no_staging_path() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let app = build_pipeline(state);

    let bad_root = zip_package(&[("manifest.yaml", "name: [unclosed\n")]);
    let (status, json, _) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        bad_root,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    let message = json["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("failed to parse manifest.yaml:"),
        "{message}"
    );
    assert!(!message.contains(".edger-install"), "{message}");
    assert!(!message.contains("/tmp"), "{message}");

    let bad_sub = zip_package(&[("sub/manifest.yaml", "name: [unclosed\n")]);
    let (status, json, _) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        bad_sub,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    let message = json["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("failed to parse sub/manifest.yaml:"),
        "{message}"
    );
    assert!(!message.contains(".edger-install"), "{message}");
}

#[tokio::test]
async fn install_of_an_existing_version_says_it_is_already_installed() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let app = build_pipeline(state);

    let (status, _, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("shop", "1.1.0", "public", "first"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, json, _) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("shop", "1.1.0", "public", "second"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "COLLISION");
    assert_eq!(
        json["message"].as_str(),
        Some("shop@1.1.0 is already installed. Deploy another version, or delete this one first.")
    );
}

/// O arquivo de revisão sozinho não é CAS: dois forces concorrentes podiam
/// ler a revisão A antes de qualquer swap e AMBOS vencerem, com o código mais
/// velho publicado por último. O lock por name@version serializa check→swap;
/// aqui as duas requisições partem da MESMA revisão e exatamente uma entra.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_force_installs_with_same_revision_admit_exactly_one() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let app = build_pipeline(state);

    let (status, install_json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("cas-draft", "0.0.0", "internal", "seed"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let revision = install_json["revision"].as_str().unwrap().to_string();

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for marker in ["writer-a", "writer-b"] {
        let app = app.clone();
        let revision = revision.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            send_force_install(
                app,
                worker_zip("cas-draft", "0.0.0", "internal", marker),
                Some(&revision),
            )
            .await
        }));
    }

    let mut ok = 0;
    let mut conflicts = 0;
    for task in tasks {
        let (status, json, text) = task.await.unwrap();
        match status {
            StatusCode::OK => ok += 1,
            StatusCode::CONFLICT => {
                // O perdedor cai no slot (transação em andamento) ou, se
                // chegou depois do commit, na revisão que já avançou.
                let code = json["code"].as_str().unwrap_or_default().to_string();
                assert!(
                    code == "DEPLOY_REVISION_STALE" || code == "DEPLOY_IN_PROGRESS",
                    "{text}"
                );
                conflicts += 1;
            }
            other => panic!("unexpected status {other}: {text}"),
        }
    }
    assert_eq!(
        (ok, conflicts),
        (1, 1),
        "exactly one writer may win the CAS"
    );
}

/// A reserva precisa durar a TRANSAÇÃO inteira: req A troca o diretório e
/// fica preso no release; req B não pode forçar por cima nesse meio-tempo,
/// senão o ROLLBACK de A (release falhou) clobberaria o que B publicou.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_install_in_flight_blocks_second_writer_and_rollback_restores_draft() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let app = build_pipeline(state);

    let (status, install_json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("slot-draft", "0.0.0", "internal", "seed"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let revision = install_json["revision"].as_str().unwrap().to_string();

    // Writer A: swap + release QUE FALHA, sinalizando a entrada com um marker
    // no próprio diretório do worker - o teste sincroniza pelo marker, não
    // por sleep cego, e o `sleep 1` só SEGURA a janela já comprovada.
    let slow_failing = zip_package(&[
        (
            "manifest.yaml",
            "name: slot-draft\nversion: \"0.0.0\"\nvisibility: internal\nentrypoint: index.ts\nkind: fetch\nrelease: \"touch .release-started && sleep 1 && false\"\n",
        ),
        ("index.ts", "Deno.serve(() => new Response('unused'));"),
        ("marker.txt", "writer-a"),
    ]);
    let writer_a = tokio::spawn({
        let app = app.clone();
        let revision = revision.clone();
        async move { send_force_install(app, slow_failing, Some(&revision)).await }
    });

    // Espera COMPROVADA de A dentro do release (marker no dir do worker, com
    // timeout): num runner ocupado um sleep fixo deixaria B chegar primeiro
    // e inverter a asserção. Só então B (force), DELETE e files entram - o
    // slot recusa os três: delete "bem-sucedido" seria ressuscitado pelo
    // rollback de A, e o upload mutaria o candidato de A.
    let marker_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let started = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("slot-draft")
            })
            .any(|entry| entry.path().join(".release-started").exists());
        if started {
            break;
        }
        assert!(
            std::time::Instant::now() < marker_deadline,
            "writer A never reached its release command"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let (status, json, text) = send_force_install(
        app.clone(),
        worker_zip("slot-draft", "0.0.0", "internal", "writer-b"),
        Some(&revision),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert_eq!(json["code"], "DEPLOY_IN_PROGRESS");
    let (status, json, _) = send(
        app.clone(),
        "DELETE",
        "/api/admin/workers/slot-draft?version=0.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "DEPLOY_IN_PROGRESS");
    let (status, json, _) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/slot-draft/files?version=0.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("marker.txt", "mid-flight-edit")]),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "DEPLOY_IN_PROGRESS");
    // Upload em SUBPASTA nova na mesma janela: além do 409, o diretório não
    // pode ter sido criado - o claim vem antes de QUALQUER mutação.
    let (status, json, _) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/slot-draft/files?version=0.0.0&path=nova-pasta",
        Some("test-root"),
        "application/zip",
        zip_package(&[("f.txt", "x")]),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "DEPLOY_IN_PROGRESS");
    let leaked = std::fs::read_dir(root.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("slot-draft")
        })
        .any(|entry| entry.path().join("nova-pasta").exists());
    assert!(!leaked, "409 must not leave the new subdirectory behind");

    // A termina em falha de release -> rollback restaura o SEED do draft.
    let (status, _, _) = writer_a.await.unwrap();
    assert_ne!(status, StatusCode::OK, "writer A release must fail");
    let (status, _, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers/slot-draft/invoke",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "seed", "rollback must restore the pre-force draft");

    // Upload de files avança a revisão CAS: o force com a revisão ANTIGA vira
    // stale, e só a revisão devolvida pelo upload entra.
    let (status, files_json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/slot-draft/files?version=0.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("marker.txt", "edited")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let bumped = files_json["revision"].as_str().unwrap().to_string();
    assert_ne!(
        bumped, revision,
        "file upload must advance the CAS revision"
    );

    let (status, json, _) = send_force_install(
        app.clone(),
        worker_zip("slot-draft", "0.0.0", "internal", "writer-b"),
        Some(&revision),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "DEPLOY_REVISION_STALE");

    let (status, json, text) = send_force_install(
        app,
        worker_zip("slot-draft", "0.0.0", "internal", "writer-b"),
        Some(&bumped),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["name"], "slot-draft");
}

#[tokio::test]
async fn delete_worker_removes_exact_or_all_versions_from_disk_index_and_pool() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(SnapshotFactory));
    let pool = state.pool.clone();
    let app = build_pipeline(state);

    for (version, marker) in [("1.0.0", "one"), ("2.0.0", "two")] {
        let (status, _, text) = send(
            app.clone(),
            "POST",
            "/api/admin/workers/install",
            Some("test-root"),
            "application/zip",
            worker_zip("remove-app", version, "public", marker),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }
    assert_eq!(
        body_of(app.clone(), "/remove-app").await,
        (StatusCode::OK, "two".into())
    );
    assert_eq!(pool.len(), 1);

    let (status, json, text) = send(
        app.clone(),
        "DELETE",
        "/api/admin/workers/remove-app?version=2.0.0",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["versions"], serde_json::json!(["2.0.0"]));
    assert!(!root.path().join("remove-app@2.0.0").exists());
    assert_eq!(
        body_of(app.clone(), "/remove-app").await,
        (StatusCode::OK, "one".into())
    );

    let (status, json, text) = send(
        app.clone(),
        "DELETE",
        "/api/admin/workers/remove-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["versions"], serde_json::json!(["1.0.0"]));
    assert!(!root.path().join("remove-app").exists());
    assert_eq!(pool.len(), 0);
    assert_eq!(
        body_of(app.clone(), "/remove-app").await.0,
        StatusCode::NOT_FOUND
    );

    let (status, json, _) = send(
        app,
        "DELETE",
        "/api/admin/workers/remove-app",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["code"], "NOT_FOUND");
}

#[tokio::test]
async fn internal_draft_is_private_invokable_and_never_promotable() {
    let root = tempfile::tempdir().unwrap();
    let state = state_with_factory(root.path().to_path_buf(), Arc::new(EchoFactory));
    let app = build_pipeline(state);

    for (version, visibility, marker) in [
        ("1.0.0", "public", "public-one"),
        ("2.0.0", "public", "public-two"),
        ("3.0.0", "internal", "draft-three"),
    ] {
        let (status, json, text) = send(
            app.clone(),
            "POST",
            "/api/admin/workers/install",
            Some("test-root"),
            "application/zip",
            worker_zip("studio-app", version, visibility, marker),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        assert_eq!(json["visibility"], visibility);
    }

    let (status, inventory, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let visibilities = inventory["workers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|worker| worker["name"] == "studio-app")
        .map(|worker| worker["visibility"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(visibilities, vec!["public", "public", "internal"]);

    let (status, body) = body_of(app.clone(), "/studio-app").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["marker"],
        "public-two",
        "an internal draft must not shadow the latest public release"
    );
    assert_eq!(
        body_of(app.clone(), "/studio-app@3.0.0").await.0,
        StatusCode::NOT_FOUND
    );

    let forged = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/studio-app@3.0.0")
                .header("x-edger-internal", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::NOT_FOUND);

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/studio-app/promote?version=3.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(json["code"], "PROMOTE_INTERNAL_VERSION");
    assert!(json["message"].as_str().unwrap().contains("1.0.0, 2.0.0"));

    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/studio-app/promote?version=1.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["defaultVersion"], "1.0.0");
    let (_, body) = body_of(app.clone(), "/studio-app").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["marker"],
        "public-one"
    );
    let (_, body) = body_of(app.clone(), "/studio-app@2.0.0").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["marker"],
        "public-two",
        "promote must not disable immutable pinned releases"
    );

    // O LIST também carrega o ponteiro (é o que permite ao consumidor
    // detectar drift de default sem depender da resposta de uma mutação).
    let (status, json, _) = send(
        app.clone(),
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listado = json["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["name"] == "studio-app")
        .unwrap();
    assert_eq!(listado["defaultVersion"], "1.0.0");

    let restarted = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));
    let (_, body) = body_of(restarted, "/studio-app").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["marker"],
        "public-one",
        "the promoted default must survive rebuilding the manifest index"
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/workers/studio-app/invoke/probe?version=abc&q=7")
                .header("x-edger-control-authorization", "Bearer test-root")
                .header("authorization", "Bearer app-token")
                .header("x-api-key", "app-key")
                .header("content-type", "text/plain")
                .header("x-client", "studio")
                .header("x-edger-worker-version", "3.0.0")
                .body(Body::from("payload"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    assert_eq!(response.headers()["x-worker-response"], "echo");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let echo: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(echo["marker"], "draft-three");
    assert_eq!(echo["method"], "POST");
    assert_eq!(echo["uri"], "/probe?version=abc&q=7");
    assert_eq!(echo["body"], "payload");
    let headers = echo["headers"].as_array().unwrap();
    assert!(headers
        .iter()
        .any(|header| { header[0] == "x-client" && header[1] == "studio" }));
    assert!(headers
        .iter()
        .any(|header| { header[0] == "authorization" && header[1] == "Bearer app-token" }));
    assert!(headers
        .iter()
        .any(|header| header[0] == "x-api-key" && header[1] == "app-key"));
    assert!(headers.iter().all(|header| {
        header[0] != "x-edger-control-authorization"
            && header[0] != "x-edger-worker-version"
            && header[0] != "x-edger-internal"
            && header[1] != "Bearer test-root"
            && header[1] != "test-root"
    }));

    // files:write gates the mutability: uma versão pública de origem user
    // aceita upload (o 409 DEPLOY_PUBLIC_VERSION_IMMUTABLE saiu da rota).
    let (status, json, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/studio-app/files?version=1.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("marker.txt", "mutated-release")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "marker.txt"),
        "uploaded file must be listed at the version root: {json}"
    );

    let (status, _, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/studio-app/files?version=3.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("marker.txt", "edited-draft")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/admin/workers/studio-app/invoke")
                .header("x-edger-control-authorization", "Bearer test-root")
                .header("x-edger-worker-version", "3.0.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["marker"], "edited-draft");

    let (status, json, _) = send(
        app,
        "POST",
        "/api/admin/workers/install?force=true",
        Some("test-root"),
        "application/zip",
        worker_zip("studio-app", "3.0.0", "public", "visibility-flip"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["code"], "DEPLOY_VISIBILITY_IMMUTABLE");
}

// Mutation captured: admitting staged entries into the unversioned SemVer
// fallback makes the second install take traffic before promote.
#[tokio::test]
async fn staged_public_release_stays_pinned_until_promoted_across_rescan_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, installed_v1, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        worker_zip("staged-app", "1.0.0", "public", "public-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed_v1["staged"], false);
    assert_eq!(installed_v1["defaultVersion"], "1.0.0");

    let (status, installed_v2, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install?staged=true",
        Some("test-root"),
        "application/zip",
        zip_package(&[
            (
                "manifest.yaml",
                "name: staged-app\nversion: \"2.0.0\"\nvisibility: public\nentrypoint: index.ts\nkind: fetch\nbase: /staged-plugin\nhosts:\n  - staged.example\nhealthCheck:\n  path: /health\n  mode: on-deploy\n  timeout: 2s\n",
            ),
            ("index.ts", "export default () => new Response('ok');"),
            ("marker.txt", "public-two"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed_v2["staged"], true);
    assert_eq!(installed_v2["health"], "passed");
    assert_eq!(installed_v2["defaultVersion"], "1.0.0");
    let revision_path =
        std::path::Path::new(installed_v2["source"].as_str().unwrap()).join(".edger-revision");
    assert!(
        fs::read_to_string(&revision_path)
            .unwrap()
            .lines()
            .any(|line| line == "staged=true"),
        "staged marker must travel inside the immutable version directory"
    );

    let (status, body) = body_of(app.clone(), "/staged-app").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(marker(&body), "public-one");
    // EDG-27: a versão staged declara hosts, então o pin @version pela rota
    // por nome num Host sem dono responde 404 (a mesma forma de worker
    // inexistente); o acesso versionado público segue pelo host próprio.
    let (status, _body) = body_of(app.clone(), "/staged-app@2.0.0").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body_of(app.clone(), "/staged-plugin/probe").await.0,
        StatusCode::NOT_FOUND,
        "staged plugin base received unversioned traffic"
    );
    let staged_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/probe")
                .header("host", "staged.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        staged_host.status(),
        StatusCode::NOT_FOUND,
        "staged host alias received unversioned traffic"
    );

    let (status, inventory, text) = send(
        app.clone(),
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let staged_v2 = inventory["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["name"] == "staged-app" && worker["version"] == "2.0.0")
        .unwrap();
    assert_eq!(staged_v2["staged"], true);
    assert_eq!(staged_v2["revision"], installed_v2["revision"]);

    let (status, _, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/rescan",
        Some("test-root"),
        "application/json",
        br#"{"dryRun":false}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, body) = body_of(app, "/staged-app").await;
    assert_eq!(marker(&body), "public-one", "rescan admitted staged v2");

    let restarted = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));
    let (_, body) = body_of(restarted.clone(), "/staged-app").await;
    assert_eq!(marker(&body), "public-one", "restart admitted staged v2");
    let (status, _body) = body_of(restarted.clone(), "/staged-app@2.0.0").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, promoted, text) = send(
        restarted.clone(),
        "POST",
        "/api/admin/workers/staged-app/promote?version=2.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(promoted["defaultVersion"], "2.0.0");
    assert!(
        !fs::read_to_string(&revision_path)
            .unwrap()
            .lines()
            .any(|line| line == "staged=true"),
        "promote must clear the durable staged marker"
    );
    // EDG-27: o default promovido declara hosts; a rota por nome num Host
    // sem dono fica oculta (o vhost abaixo já provou a troca para a v2).
    let (status, _body) = body_of(restarted.clone(), "/staged-app").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // EDG-27 (F2): a base de plugin do mesmo worker com hosts também fica
    // oculta num Host sem dono; o vhost logo abaixo prova que a v2 atende.
    let (status, _body) = body_of(restarted.clone(), "/staged-plugin/probe").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let promoted_host = restarted
        .clone()
        .oneshot(
            Request::builder()
                .uri("/probe")
                .header("host", "staged.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(promoted_host.status(), StatusCode::MULTI_STATUS);
    let promoted_host_body = axum::body::to_bytes(promoted_host.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&promoted_host_body).unwrap()),
        "public-two"
    );

    let (status, inventory, text) = send(
        restarted,
        "GET",
        "/api/admin/workers",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let promoted_v2 = inventory["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["name"] == "staged-app" && worker["version"] == "2.0.0")
        .unwrap();
    assert_eq!(promoted_v2["staged"], false);

    let restarted_after_promote = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));
    // EDG-27: default promovido declara hosts — a rota por nome responde 404
    // (se o default ainda fosse a v1, sem hosts, ela responderia 207);
    // o vhost prova que o default sobreviveu ao restart como v2.
    let (status, _body) = body_of(restarted_after_promote.clone(), "/staged-app").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "promoted default (with hosts) must hide the name route after restart"
    );
    let restarted_host = restarted_after_promote
        .oneshot(
            Request::builder()
                .uri("/probe")
                .header("host", "staged.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(restarted_host.status(), StatusCode::MULTI_STATUS);
    let restarted_host_body = axum::body::to_bytes(restarted_host.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&restarted_host_body).unwrap()),
        "public-two",
        "promoted default did not survive restart"
    );
}

fn zero_zip(version: &str, marker: &str) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!(
                "name: zero-app\nversion: \"{version}\"\nvisibility: public\nentrypoint: index.ts\nkind: fetch\nhosts:\n  - zero.example\n"
            ),
        ),
        ("index.ts", "export default () => new Response('ok');"),
        ("marker.txt", marker),
    ])
}

async fn probe_host(app: &Router, host: &str, uri: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

// Mutation captured: keeping the host tied to a version (hoje) makes the
// staged install of the second version collide (409) instead of reserving
// the domain for an atomic promote.
#[tokio::test]
async fn host_alias_switches_versions_on_promote_without_downtime() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, installed_v1, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zero_zip("1.0.0", "zero-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed_v1["staged"], false);
    assert_eq!(installed_v1["defaultVersion"], "1.0.0");

    let (status, body) = probe_host(&app, "zero.example", "/probe").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(marker(&body), "zero-one");

    // A v2 staged com o mesmo host só pode instalar se o domínio pertencer
    // ao nome (hoje seria 409 COLLISION) e não pode assumir o domínio.
    let (status, installed_v2, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install?staged=true",
        Some("test-root"),
        "application/zip",
        zero_zip("2.0.0", "zero-two"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed_v2["staged"], true);
    assert_eq!(installed_v2["defaultVersion"], "1.0.0");

    let (status, body) = probe_host(&app, "zero.example", "/probe").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(
        marker(&body),
        "zero-one",
        "staged v2 took the domain before promote"
    );

    let (status, promoted, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/zero-app/promote?version=2.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(promoted["defaultVersion"], "2.0.0");

    let (status, body) = probe_host(&app, "zero.example", "/probe").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(
        marker(&body),
        "zero-two",
        "promote must hand the domain to v2 atomically"
    );

    let restarted = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));
    let (status, body) = probe_host(&restarted, "zero.example", "/probe").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(
        marker(&body),
        "zero-two",
        "host version switch did not survive restart"
    );

    // Rollback: promover a versão anterior devolve o domínio a ela.
    let (status, promoted, text) = send(
        restarted.clone(),
        "POST",
        "/api/admin/workers/zero-app/promote?version=1.0.0",
        Some("test-root"),
        "application/json",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(promoted["defaultVersion"], "1.0.0");

    let (status, body) = probe_host(&restarted, "zero.example", "/probe").await;
    assert_eq!(status, StatusCode::MULTI_STATUS);
    assert_eq!(
        marker(&body),
        "zero-one",
        "rollback must hand the domain back to v1"
    );
}

// Domínio com dono é inteiro do app (D6): com Host dono, as rotas fixas do
// control plane e os caminhos reservados vão para o worker dono; sem dono,
// o control plane segue respondendo.
#[tokio::test]
async fn owned_host_receives_control_plane_paths() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zero_zip("1.0.0", "zero-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed["defaultVersion"], "1.0.0");

    for uri in [
        "/",
        "/health",
        "/metrics",
        "/metrics/stats",
        "/.well-known/openid-configuration",
        "/api/anything",
    ] {
        let (status, body) = probe_host(&app, "zero.example", uri).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{uri}");
        assert_eq!(marker(&body), "zero-one", "{uri}");
    }

    // Mesmo com credencial de root, /api/admin no domínio do app vai ao app.
    let admin_on_owned_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/admin/workers")
                .header("host", "zero.example")
                .header("authorization", "Bearer test-root")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_on_owned_host.status(), StatusCode::MULTI_STATUS);
    let admin_body = axum::body::to_bytes(admin_on_owned_host.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&admin_body).unwrap()),
        "zero-one"
    );

    let mcp_on_owned_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/mcp")
                .header("host", "zero.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_on_owned_host.status(), StatusCode::MULTI_STATUS);
    let mcp_body = axum::body::to_bytes(mcp_on_owned_host.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(marker(std::str::from_utf8(&mcp_body).unwrap()), "zero-one");

    // Sem Host, ou com outro Host, o control plane segue respondendo: / dá
    // 307 e /api/admin com root dá 200.
    for host in [None, Some("other.example")] {
        let mut redirect_builder = Request::builder().uri("/");
        if let Some(host) = host {
            redirect_builder = redirect_builder.header("host", host);
        }
        let redirect = app
            .clone()
            .oneshot(redirect_builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);

        let mut admin_builder = Request::builder()
            .uri("/api/admin/workers")
            .header("authorization", "Bearer test-root");
        if let Some(host) = host {
            admin_builder = admin_builder.header("host", host);
        }
        let admin = app
            .clone()
            .oneshot(admin_builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
    }
}

// D20 (P1): em HTTP/2 a autoridade vem do pseudo-header `:authority` (o
// hyper a expõe em `uri().authority()`) e o header `Host` pode não existir;
// aqui o request-target em forma absoluta simula esse caso. O domínio com
// dono tem que ser inteiro do app também nesse caminho.
#[tokio::test]
async fn owned_host_is_detected_from_uri_authority_without_host_header() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zero_zip("1.0.0", "zero-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed["defaultVersion"], "1.0.0");

    // Sem header `Host`: `/api/admin/workers` chega ao worker (marcador
    // zero-one), e não 200 da Admin API.
    let admin_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("http://zero.example/api/admin/workers")
                .header("authorization", "Bearer test-root")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_response.status(), StatusCode::MULTI_STATUS);
    let admin_body = axum::body::to_bytes(admin_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&admin_body).unwrap()),
        "zero-one"
    );

    // Sem header `Host`: `/` chega ao worker, e não 307 do control plane.
    let home_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("http://zero.example/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(home_response.status(), StatusCode::MULTI_STATUS);
    let home_body = axum::body::to_bytes(home_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(marker(std::str::from_utf8(&home_body).unwrap()), "zero-one");
}

// D20 (revisada): `userinfo@` não faz parte da autoridade usada no
// roteamento — `http://user@zero.example/...` ainda cai no domínio com
// dono, e não no control plane.
#[tokio::test]
async fn owned_host_ignores_userinfo_in_uri_authority() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zero_zip("1.0.0", "zero-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(installed["defaultVersion"], "1.0.0");

    // `userinfo@` na autoridade, sem header `Host`: `/api/admin/workers`
    // chega ao worker (marcador zero-one), e não 200 da Admin API.
    let admin_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("http://user@zero.example/api/admin/workers")
                .header("authorization", "Bearer test-root")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_response.status(), StatusCode::MULTI_STATUS);
    let admin_body = axum::body::to_bytes(admin_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&admin_body).unwrap()),
        "zero-one"
    );

    // O mesmo com `/health` → worker, e não 200 da rota de health.
    let health_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("http://user@zero.example/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_response.status(), StatusCode::MULTI_STATUS);
    let health_body = axum::body::to_bytes(health_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        marker(std::str::from_utf8(&health_body).unwrap()),
        "zero-one"
    );
}

// D20 (P2): o ponto final de DNS antes da porta (`ZERO.EXAMPLE.:443`) tem
// que resolver para o dono registrado.
#[tokio::test]
async fn owned_host_matches_trailing_dot_before_port() {
    let root = tempfile::tempdir().unwrap();
    let marker = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["marker"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let app = build_pipeline(state_with_factory(
        root.path().to_path_buf(),
        Arc::new(EchoFactory),
    ));

    let (status, _installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zero_zip("1.0.0", "zero-one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/admin/workers")
                .header("host", "ZERO.EXAMPLE.:443")
                .header("authorization", "Bearer test-root")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(marker(std::str::from_utf8(&body).unwrap()), "zero-one");
}

/// Replacement de draft precisa funcionar quando o root configurado NÃO é o
/// path canônico (RUNTIME_WORKER_DIRS relativo ou atrás de symlink): o scan
/// indexa o dir como configurado, install_root() canonicaliza, e a guarda de
/// root comparava cru contra canônico — recusando todo autosave legítimo com
/// DEPLOY_TARGET_MISMATCH.
#[cfg(unix)]
#[tokio::test]
async fn force_install_replaces_draft_scanned_through_symlinked_root() {
    let real_root = tempfile::tempdir().unwrap();
    let worker_dir = real_root.path().join("live-draft");
    std::fs::create_dir_all(&worker_dir).unwrap();
    std::fs::write(
        worker_dir.join("manifest.yaml"),
        "name: live-draft\nversion: \"0.0.0\"\nvisibility: internal\nentrypoint: index.ts\nkind: fetch\n",
    )
    .unwrap();
    std::fs::write(
        worker_dir.join("index.ts"),
        "Deno.serve(() => new Response('unused'));",
    )
    .unwrap();
    std::fs::write(worker_dir.join("marker.txt"), "before").unwrap();
    std::fs::write(worker_dir.join(".edger-revision"), "seed-revision\n").unwrap();

    let holder = tempfile::tempdir().unwrap();
    let linked_root = holder.path().join("linked-root");
    std::os::unix::fs::symlink(real_root.path(), &linked_root).unwrap();

    let state = state_with_factory(linked_root.clone(), Arc::new(SnapshotFactory));
    let app = build_pipeline(state);

    let (status, json, text) = send_force_install(
        app.clone(),
        worker_zip("live-draft", "0.0.0", "internal", "after"),
        Some("seed-revision"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_ne!(
        json["revision"].as_str().unwrap(),
        "seed-revision",
        "a replaced draft must advance its revision"
    );

    let (status, _, text) = send(
        app,
        "GET",
        "/api/admin/workers/live-draft/invoke",
        Some("test-root"),
        "text/plain",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "after");
}

/// A one-file zip (stored) whose declared sizes, in the local header and in
/// the central directory, are smaller than the content.
fn zip_with_short_declared_size() -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("index.ts", options).unwrap();
        writer
            .write_all(b"Deno.serve(() => new Response('declared-short'));")
            .unwrap();
        writer.finish().unwrap();
    }
    let mut bytes = cursor.into_inner();
    for (signature, offsets) in [
        ([0x50, 0x4b, 0x03, 0x04], [18, 22]),
        ([0x50, 0x4b, 0x01, 0x02], [20, 24]),
    ] {
        let start = bytes
            .windows(4)
            .position(|window| window == signature)
            .unwrap();
        for offset in offsets {
            bytes[start + offset..start + offset + 4].copy_from_slice(&5_u32.to_le_bytes());
        }
    }
    bytes
}

// EDG-37: the install refuses a `../x` entry on its own check, answers 400
// `DEPLOY_PATH_DENIED` and writes nothing next to the worker root.
#[tokio::test]
async fn install_denies_parent_dir_entry_and_writes_nothing_outside() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("root");
    fs::create_dir(&root).unwrap();
    let app = build_pipeline(state_with_root(root.clone()));

    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zip_package(&[
            ("manifest.yaml", "name: slip-app\nentrypoint: index.ts\n"),
            ("index.ts", "Deno.serve(() => new Response('x'));"),
            ("../x", "escaped"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert!(!parent.path().join("x").exists());
    assert!(!root.join("x").exists());
    assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    assert!(fs::read_dir(&root).unwrap().next().is_none());
}

// EDG-37: the files upload refuses a `../x` entry too and nothing lands in
// the worker root that holds the version dir (nor in the version dir).
#[tokio::test]
async fn files_upload_denies_parent_dir_entry_and_writes_nothing_outside() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    let listing_before = fs::read_dir(root.path()).unwrap().count();

    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/zip-app/files?version=1.0.0",
        Some("test-root"),
        "application/zip",
        zip_package(&[("index.ts", "edited"), ("../x", "escaped")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert!(!root.path().join("x").exists());
    assert!(!source.join("x").exists());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), listing_before);
}

// EDG-37: an entry that cannot be read (declared size smaller than the
// content) is a malformed package: 400, never a 500 `DEPLOY_IO`.
#[tokio::test]
async fn install_answers_400_for_an_entry_with_a_short_declared_size() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        zip_with_short_declared_size(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_INVALID_PACKAGE");
    assert!(
        json["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("failed to read zip entry: ")),
        "unexpected body: {text}"
    );
    assert!(fs::read_dir(root.path()).unwrap().next().is_none());
}

// EDG-37: a directory entry that points at the package root (`./`, as
// `zip -r pkg.zip .` writes it) stays a no-op: the install succeeds.
#[tokio::test]
async fn install_ignores_a_directory_entry_that_points_at_the_package_root() {
    let root = tempfile::tempdir().unwrap();
    let app = build_pipeline(state_with_root(root.path().to_path_buf()));

    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        writer.add_directory("./", options).unwrap();
        writer.start_file("manifest.yaml", options).unwrap();
        writer
            .write_all(b"name: dot-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n")
            .unwrap();
        writer.start_file("index.ts", options).unwrap();
        writer
            .write_all(b"Deno.serve(() => new Response('dot-ok'));")
            .unwrap();
        writer.finish().unwrap();
    }
    let (status, json, text) = send(
        app,
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        cursor.into_inner(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    assert_eq!(json["name"], "dot-app");
}

// EDG-39: a files upload is all or nothing. Each test photographs the version
// tree (relative path, type and contents) before the upload and compares it
// after; the `.edger-revision` CAS file is part of the photo.
type TreePhoto = std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>;

/// Relative path -> `Some(contents)` for a file, `None` for a directory.
fn photo_tree(root: &std::path::Path) -> TreePhoto {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut TreePhoto) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let file_type = fs::symlink_metadata(&path).unwrap().file_type();
            if file_type.is_dir() {
                out.insert(relative, None);
                walk(root, &path, out);
            } else {
                assert!(file_type.is_file(), "unexpected entry {path:?}");
                out.insert(relative, Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = TreePhoto::new();
    walk(root, root, &mut out);
    out
}

fn upload_temp_dirs(parent: &std::path::Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".edger-upload-"))
        .collect()
}

/// Installs `zip-app@1.0.0` and returns the app and its version dir.
async fn installed_zip_app(root: &std::path::Path) -> (Router, std::path::PathBuf) {
    let app = build_pipeline(state_with_root_and_keys(root.to_path_buf()));
    let (status, installed, text) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/install",
        Some("test-root"),
        "application/zip",
        app_zip("1.0.0", "plain"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "unexpected body: {text}");
    let source = std::path::PathBuf::from(installed["source"].as_str().unwrap());
    (app, source)
}

async fn upload(
    app: Router,
    query: &str,
    body: Vec<u8>,
) -> (StatusCode, serde_json::Value, String) {
    send(
        app,
        "POST",
        &format!("/api/admin/workers/zip-app/files?version=1.0.0{query}"),
        Some("test-root"),
        "application/zip",
        body,
    )
    .await
}

/// Breaks the CRC of the `nth` entry (0-based) in both its local header and
/// its central-directory record: reading it fails mid-archive.
fn corrupt_entry_crc(bytes: &mut [u8], nth: usize) {
    for (signature, offset) in [
        ([0x50, 0x4b, 0x03, 0x04], 14),
        ([0x50, 0x4b, 0x01, 0x02], 16),
    ] {
        let start = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, window)| *window == signature)
            .map(|(position, _)| position)
            .nth(nth)
            .expect("entry header present");
        bytes[start + offset..start + offset + 4].copy_from_slice(&0xdead_beef_u32.to_le_bytes());
    }
}

// 1. A valid entry then a path-denied one: same answer as before, identical
// tree, revision unchanged.
#[tokio::test]
async fn files_upload_refused_by_path_leaves_the_version_untouched() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    let revision_before = fs::read(source.join(".edger-revision")).unwrap();
    let before = photo_tree(&source);

    let (status, json, text) = upload(
        app,
        "",
        zip_package(&[("fresh.txt", "fresh"), ("../escape.txt", "escaped")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert_eq!(photo_tree(&source), before);
    assert_eq!(
        fs::read(source.join(".edger-revision")).unwrap(),
        revision_before
    );
    assert!(!source.parent().unwrap().join("escape.txt").exists());
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// 2. A valid entry then a malformed one (read error): 400
// DEPLOY_INVALID_PACKAGE, identical tree.
#[tokio::test]
async fn files_upload_with_a_malformed_entry_leaves_the_version_untouched() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    let before = photo_tree(&source);

    let mut body = zip_package(&[("fresh.txt", "fresh"), ("broken.txt", "broken contents")]);
    corrupt_entry_crc(&mut body, 1);
    let (status, json, text) = upload(app, "", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_INVALID_PACKAGE");
    assert_eq!(photo_tree(&source), before);
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// 3. An upload that overwrites an existing file and then fails: the file
// keeps its old contents.
#[tokio::test]
async fn files_upload_that_fails_after_an_overwrite_keeps_the_old_contents() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    let entrypoint_before = fs::read(source.join("index.ts")).unwrap();
    let before = photo_tree(&source);

    let (status, json, text) = upload(
        app,
        "",
        zip_package(&[
            ("index.ts", "Deno.serve(() => new Response('edited'));"),
            ("../escape.txt", "escaped"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert_eq!(
        fs::read(source.join("index.ts")).unwrap(),
        entrypoint_before
    );
    assert_eq!(photo_tree(&source), before);
}

// 4. `?path=<new subfolder>` with a refused zip: the subfolder is not created.
#[tokio::test]
async fn files_upload_refused_into_a_new_subfolder_does_not_create_it() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    let before = photo_tree(&source);

    let (status, json, text) = upload(
        app,
        "&path=brand-new%2Fnested",
        zip_package(&[("ok.txt", "ok"), ("../escape.txt", "escaped")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unexpected body: {text}");
    assert_eq!(json["code"], "DEPLOY_PATH_DENIED");
    assert!(!source.join("brand-new").exists());
    assert_eq!(photo_tree(&source), before);
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// 5. Type conflict: the version has the directory `a/` and the zip brings a
// new `b.txt` and then a file `a`. Nothing is applied (no `b.txt`) and the
// error code is the one the upload answered before EDG-39 (DEPLOY_IO from the
// failed file write).
#[tokio::test]
async fn files_upload_with_a_type_conflict_applies_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    fs::create_dir_all(source.join("a")).unwrap();
    fs::write(source.join("a/inner.txt"), "inner").unwrap();
    let before = photo_tree(&source);

    let (status, json, text) = upload(
        app,
        "",
        zip_package(&[("b.txt", "new"), ("a", "a file where a dir is")]),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "unexpected body: {text}"
    );
    assert_eq!(json["code"], "DEPLOY_IO");
    assert!(!source.join("b.txt").exists());
    assert_eq!(photo_tree(&source), before);
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// 6. Success keeps the current behavior: files applied, overwrite, a new
// subfolder, the revision advances, and no `.edger-upload-*` is left.
#[tokio::test]
async fn files_upload_success_applies_everything_and_leaves_no_upload_dirs() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    let revision_before = fs::read_to_string(source.join(".edger-revision")).unwrap();

    let (status, json, text) = upload(
        app.clone(),
        "",
        zip_package(&[
            ("index.ts", "Deno.serve(() => new Response('edited'));"),
            ("docs/new.txt", "new"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(
        fs::read_to_string(source.join("index.ts")).unwrap(),
        "Deno.serve(() => new Response('edited'));"
    );
    assert_eq!(
        fs::read_to_string(source.join("docs/new.txt")).unwrap(),
        "new"
    );
    let revision = json["revision"].as_str().unwrap().to_string();
    assert_ne!(revision, revision_before.trim());
    assert_eq!(
        fs::read_to_string(source.join(".edger-revision"))
            .unwrap()
            .trim(),
        revision
    );
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());

    // A new subfolder through `?path=` is created on success, as before.
    let (status, _json, text) = upload(
        app,
        "&path=fresh%2Fsub",
        zip_package(&[("leaf.txt", "leaf")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(
        fs::read_to_string(source.join("fresh/sub/leaf.txt")).unwrap(),
        "leaf"
    );
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// A `.edger-upload-*` left by a process that died mid-upload holds a valid
// worker package: it is never indexed as a version.
#[tokio::test]
async fn leftover_upload_dir_is_never_indexed() {
    let root = tempfile::tempdir().unwrap();
    let leftover = root.path().join(".edger-upload-abc123");
    fs::create_dir_all(&leftover).unwrap();
    fs::write(
        leftover.join("manifest.yaml"),
        "name: ghost-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
    )
    .unwrap();
    fs::write(
        leftover.join("index.ts"),
        "Deno.serve(() => new Response('ghost'));",
    )
    .unwrap();
    // Control: the same package in an ordinary dir IS indexed.
    let control = root.path().join("control-app");
    fs::create_dir_all(&control).unwrap();
    fs::write(
        control.join("manifest.yaml"),
        "name: control-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
    )
    .unwrap();
    fs::write(
        control.join("index.ts"),
        "Deno.serve(() => new Response('ok'));",
    )
    .unwrap();

    let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
    let names: Vec<String> = index.worker_refs().into_iter().map(|w| w.name).collect();
    assert!(names.contains(&"control-app".to_string()), "{names:?}");
    assert!(!names.contains(&"ghost-app".to_string()), "{names:?}");
}

// EDG-39 review F2: two names the filesystem treats as one file share one
// staged file; the upload answers 200 with ONE file holding the last entry,
// as before EDG-39. Runs only where the tempdir is case-insensitive (macOS
// default volumes); a case-sensitive filesystem (Linux CI) skips it.
#[tokio::test]
async fn files_upload_with_case_alias_names_keeps_the_last_entry() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("case-probe"), "probe").unwrap();
    if !root.path().join("CASE-PROBE").exists() {
        eprintln!("skip: the tempdir filesystem is case-sensitive");
        return;
    }
    let (app, source) = installed_zip_app(root.path()).await;

    let (status, _json, text) = upload(
        app,
        "",
        zip_package(&[("Name.txt", "first"), ("name.txt", "last")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(fs::read_to_string(source.join("Name.txt")).unwrap(), "last");
    let aliases: Vec<String> = fs::read_dir(&source)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("name.txt"))
        .collect();
    assert_eq!(aliases, ["Name.txt"]);
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// EDG-39 review F3: a read-only target is refused as the old `fs::write` did
// (500 DEPLOY_IO, `Permission denied`); its contents, the revision and the
// rest of the zip stay unapplied.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_over_a_read_only_file_is_refused_and_applies_nothing() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: root writes over a read-only file");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    fs::write(source.join("locked.txt"), "old").unwrap();
    fs::set_permissions(source.join("locked.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    let revision_before = fs::read(source.join(".edger-revision")).unwrap();
    let before = photo_tree(&source);

    let (status, json, text) = upload(
        app,
        "",
        zip_package(&[("fresh.txt", "fresh"), ("locked.txt", "new")]),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "unexpected body: {text}"
    );
    assert_eq!(json["code"], "DEPLOY_IO");
    let message = json["message"].as_str().unwrap();
    assert!(message.starts_with("failed to write file: "), "{message}");
    assert!(message.contains("Permission denied"), "{message}");
    assert_eq!(
        fs::read_to_string(source.join("locked.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read(source.join(".edger-revision")).unwrap(),
        revision_before
    );
    assert!(!source.join("fresh.txt").exists());
    assert_eq!(photo_tree(&source), before);
    assert!(upload_temp_dirs(source.parent().unwrap()).is_empty());
}

// EDG-39 review F4: the type-conflict messages are the system errors the old
// `create_dir_all` / `fs::write` answered, not fabricated text.
#[tokio::test]
async fn files_upload_type_conflicts_answer_the_system_errors() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    fs::write(source.join("taken"), "file").unwrap();
    fs::create_dir(source.join("directory")).unwrap();
    let before = photo_tree(&source);

    // The exact messages of the old `create_dir_all` / `fs::write` flow
    // (`File exists` on the final segment, `Not a directory` below a file).
    for (query, entry, status, code, message) in [
        (
            "&path=taken%2Fchild",
            "fresh.txt",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "cannot create path: Not a directory (os error 20)",
        ),
        (
            "&path=taken",
            "fresh.txt",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
            "cannot create path: File exists (os error 17)",
        ),
        (
            "",
            "directory",
            StatusCode::INTERNAL_SERVER_ERROR,
            "DEPLOY_IO",
            "failed to write file: Is a directory (os error 21)",
        ),
        (
            "",
            "taken/inner.txt",
            StatusCode::INTERNAL_SERVER_ERROR,
            "DEPLOY_IO",
            "failed to create dir: File exists (os error 17)",
        ),
        (
            "",
            "taken/sub/inner.txt",
            StatusCode::INTERNAL_SERVER_ERROR,
            "DEPLOY_IO",
            "failed to create dir: Not a directory (os error 20)",
        ),
    ] {
        let (actual, json, text) = upload(app.clone(), query, zip_package(&[(entry, "x")])).await;
        assert_eq!(actual, status, "{query} {entry}: {text}");
        assert_eq!(json["code"], code, "{query} {entry}");
        assert_eq!(json["message"], message, "{query} {entry}");
        assert_eq!(photo_tree(&source), before, "{query} {entry}");
    }
}

// Archive order is kept: with repeated names the last entry wins. EDG-40: the
// variant where two names reached one file through an existing link
// (`alias.txt -> target.txt`) is gone with the write through links; that
// link is now refused (see `files_upload_never_follows_a_symbolic_link`) and
// two names for one file remain covered by the case-alias test above.
#[tokio::test]
async fn files_upload_with_repeated_names_keeps_the_last_entry() {
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;

    // The zip writer refuses a repeated name: write `dup.tx2` and rename it
    // to `dup.txt` in the local header and the central directory.
    let mut body = zip_package(&[("dup.txt", "first"), ("dup.tx2", "last")]);
    let mut renamed = 0;
    for start in 0..body.len().saturating_sub(6) {
        if &body[start..start + 7] == b"dup.tx2" {
            body[start..start + 7].copy_from_slice(b"dup.txt");
            renamed += 1;
        }
    }
    assert_eq!(renamed, 2, "local header + central directory");
    let (status, _json, text) = upload(app, "", body).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(fs::read_to_string(source.join("dup.txt")).unwrap(), "last");
}

// EDG-40: links never followed. Like `photo_tree`, but a link records its
// target (it is never followed) and the root may hold anything.
#[cfg(unix)]
type LinkPhoto = std::collections::BTreeMap<std::path::PathBuf, String>;

#[cfg(unix)]
fn photo_with_links(root: &std::path::Path) -> LinkPhoto {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut LinkPhoto) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let file_type = fs::symlink_metadata(&path).unwrap().file_type();
            if file_type.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(relative, format!("link:{}", target.display()));
            } else if file_type.is_dir() {
                out.insert(relative, "dir".into());
                walk(root, &path, out);
            } else {
                let contents = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                out.insert(relative, format!("file:{contents}"));
            }
        }
    }
    let mut out = LinkPhoto::new();
    walk(root, root, &mut out);
    out
}

/// A zip whose entries are `(name, Some(contents))` files or `(name, None)`
/// directory entries, in order.
#[cfg(unix)]
fn zip_with_dirs(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in entries {
            match contents {
                Some(contents) => {
                    writer.start_file(*name, options).unwrap();
                    writer.write_all(contents.as_bytes()).unwrap();
                }
                None => writer.add_directory(*name, options).unwrap(),
            }
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

/// `zip-app@1.0.0` with links planted from outside EdgeR: `out-file` ->
/// `<outside>/secret.txt`, `linkdir` -> `<outside>/dir`, `inner-file` ->
/// `target.txt` and `inner-link` -> `sub` (both inside the version).
#[cfg(unix)]
async fn version_with_links(
    root: &std::path::Path,
    outside: &std::path::Path,
) -> (Router, std::path::PathBuf) {
    let (app, source) = installed_zip_app(root).await;
    fs::write(outside.join("secret.txt"), "secret").unwrap();
    fs::create_dir(outside.join("dir")).unwrap();
    fs::write(source.join("target.txt"), "inside").unwrap();
    fs::create_dir(source.join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), source.join("out-file")).unwrap();
    std::os::unix::fs::symlink(outside.join("dir"), source.join("linkdir")).unwrap();
    std::os::unix::fs::symlink("target.txt", source.join("inner-file")).unwrap();
    std::os::unix::fs::symlink("sub", source.join("inner-link")).unwrap();
    (app, source)
}

// EDG-40, tests 1, 2, 3, 6 and 7 of the brief: a zip entry that meets a link
// in any component is 400 DEPLOY_PATH_DENIED; the version (links included),
// its revision and the outside dir stay identical, and an earlier valid entry
// is rolled back. Mutation captured: dropping the final-target link check
// (`FileType::Symlink` in `apply_upload_file`) turns cases 1, 6 and 7 into
// `DEPLOY_IO` and this test goes red.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_never_follows_a_symbolic_link() {
    for (case, entries, denied) in [
        // 1. The final target links to a file outside the version.
        ("1", vec![("out-file", Some("new"))], "out-file"),
        // 2. An intermediate directory links to a dir outside.
        ("2", vec![("linkdir/x.txt", Some("x"))], "linkdir/x.txt"),
        // 3. A directory entry over a link.
        ("3", vec![("linkdir/", None)], "linkdir"),
        // 3b. A directory entry below a link.
        ("3b", vec![("linkdir/deeper/", None)], "linkdir/deeper"),
        // 6. The final target links to a file inside the version.
        ("6", vec![("inner-file", Some("new"))], "inner-file"),
        // 6b. An intermediate link to a dir inside the version.
        (
            "6b",
            vec![("inner-link/x.txt", Some("x"))],
            "inner-link/x.txt",
        ),
        // 7. A valid entry (a new file, a new dir, an overwrite) before the
        // one that meets a link: nothing applied.
        (
            "7",
            vec![
                ("fresh.txt", Some("fresh")),
                ("newdir/inner.txt", Some("inner")),
                ("target.txt", Some("overwritten")),
                ("out-file", Some("new")),
            ],
            "out-file",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (app, source) = version_with_links(root.path(), outside.path()).await;
        let revision_before = fs::read(source.join(".edger-revision")).unwrap();
        let version_before = photo_with_links(&source);
        let outside_before = photo_with_links(outside.path());

        let (status, json, text) = upload(app, "", zip_with_dirs(&entries)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {text}");
        assert_eq!(json["code"], "DEPLOY_PATH_DENIED", "{case}");
        assert_eq!(
            json["message"],
            format!("zip entry crosses a symbolic link: {denied}"),
            "{case}"
        );
        assert_eq!(photo_with_links(&source), version_before, "{case}");
        assert_eq!(
            photo_with_links(outside.path()),
            outside_before,
            "{case}: nothing outside"
        );
        assert_eq!(
            fs::read(source.join(".edger-revision")).unwrap(),
            revision_before,
            "{case}"
        );
        assert!(
            upload_temp_dirs(source.parent().unwrap()).is_empty(),
            "{case}"
        );
    }
}

// EDG-40, tests 4 and 5 of the brief, plus the EDG-39 review P3 residual: a
// `?path=` segment that is a link — to a dir outside, to a dir inside, in a
// cycle, to a target without search permission, dangling, or followed by
// more segments — is 403 FORBIDDEN; nothing is created inside or outside.
// Mutation captured: dropping the link detection of the `?path=` walk (in
// `split_upload_path` and in the obstacle re-read, which catches the link on
// its own when only the first goes) answers 400 BAD_REQUEST and this test
// goes red.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_path_through_a_symbolic_link_is_forbidden() {
    use std::os::unix::fs::PermissionsExt;
    // Restores the mode even when an assertion fails, so the tempdir goes.
    struct Searchable(std::path::PathBuf);
    impl Drop for Searchable {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    for query in [
        "&path=linkdir",
        "&path=linkdir%2Fnew",
        "&path=inner-link",
        "&path=sub%2F..%2Finner-link",
        "&path=loop",
        "&path=locked-link",
        "&path=dangling",
        "&path=.%2Finner-link%2F",
    ] {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (app, source) = version_with_links(root.path(), outside.path()).await;
        std::os::unix::fs::symlink("loop", source.join("loop")).unwrap();
        std::os::unix::fs::symlink("missing", source.join("dangling")).unwrap();
        fs::create_dir_all(outside.path().join("locked/inner")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("locked/inner"),
            source.join("locked-link"),
        )
        .unwrap();
        let version_before = photo_with_links(&source);
        let outside_before = photo_with_links(outside.path());
        fs::set_permissions(
            outside.path().join("locked"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let _searchable = Searchable(outside.path().join("locked"));
        let revision_before = fs::read(source.join(".edger-revision")).unwrap();

        let (status, json, text) = upload(app, query, zip_package(&[("fresh.txt", "fresh")])).await;
        drop(_searchable);
        if query.contains("..") {
            // `..` keeps its own (older) refusal, same code.
            assert_eq!(status, StatusCode::FORBIDDEN, "{query}: {text}");
            assert_eq!(json["code"], "FORBIDDEN", "{query}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{query}: {text}");
            assert_eq!(json["code"], "FORBIDDEN", "{query}");
            assert_eq!(json["message"], "path crosses a symbolic link", "{query}");
        }
        assert_eq!(photo_with_links(&source), version_before, "{query}");
        assert_eq!(
            photo_with_links(outside.path()),
            outside_before,
            "{query}: nothing outside"
        );
        assert_eq!(
            fs::read(source.join(".edger-revision")).unwrap(),
            revision_before,
            "{query}"
        );
        assert!(
            upload_temp_dirs(source.parent().unwrap()).is_empty(),
            "{query}"
        );
    }
}

// EDG-40 (decision 5): with the write through links gone, archive order is
// observable in which problem answers: the first entry of the zip that phase
// 2 refuses defines the error, in both orders, and nothing is applied.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_first_refused_entry_defines_the_error() {
    for (entries, status, code, message) in [
        (
            [("inner-file", "new"), ("sub", "x")],
            StatusCode::BAD_REQUEST,
            "DEPLOY_PATH_DENIED",
            "zip entry crosses a symbolic link: inner-file",
        ),
        (
            [("sub", "x"), ("inner-file", "new")],
            StatusCode::INTERNAL_SERVER_ERROR,
            "DEPLOY_IO",
            "failed to write file: Is a directory (os error 21)",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (app, source) = version_with_links(root.path(), outside.path()).await;
        let before = photo_with_links(&source);
        let mut all = vec![("fresh.txt", "fresh")];
        all.extend(entries);
        let (actual, json, text) = upload(app, "", zip_package(&all)).await;
        assert_eq!(actual, status, "{entries:?}: {text}");
        assert_eq!(json["code"], code, "{entries:?}");
        assert_eq!(json["message"], message, "{entries:?}");
        assert_eq!(photo_with_links(&source), before, "{entries:?}");
    }
}

// Control: the same version with links planted accepts an upload that meets
// none of them, in the root and in a real subfolder.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_beside_symbolic_links_still_applies() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (app, source) = version_with_links(root.path(), outside.path()).await;
    let outside_before = photo_with_links(outside.path());
    let (status, _json, text) = upload(
        app.clone(),
        "",
        zip_package(&[("fresh.txt", "fresh"), ("target.txt", "updated")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    let (status, _json, text) =
        upload(app, "&path=sub%2Fnew", zip_package(&[("x.txt", "x")])).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(
        fs::read_to_string(source.join("fresh.txt")).unwrap(),
        "fresh"
    );
    assert_eq!(
        fs::read_to_string(source.join("target.txt")).unwrap(),
        "updated"
    );
    assert_eq!(
        fs::read_link(source.join("inner-file")).unwrap(),
        std::path::Path::new("target.txt")
    );
    assert_eq!(
        fs::read_to_string(source.join("sub/new/x.txt")).unwrap(),
        "x"
    );
    assert_eq!(photo_with_links(outside.path()), outside_before);
}

// An overwrite keeps the mode of the file it replaces, as `fs::write` did.
#[cfg(unix)]
#[tokio::test]
async fn files_upload_overwrite_keeps_the_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let (app, source) = installed_zip_app(root.path()).await;
    fs::write(source.join("mode.txt"), "old").unwrap();
    fs::set_permissions(source.join("mode.txt"), fs::Permissions::from_mode(0o751)).unwrap();

    let (status, _json, text) = upload(app, "", zip_package(&[("mode.txt", "new")])).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {text}");
    assert_eq!(fs::read_to_string(source.join("mode.txt")).unwrap(), "new");
    assert_eq!(
        fs::metadata(source.join("mode.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o751
    );
}
