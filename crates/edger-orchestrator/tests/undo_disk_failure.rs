//! EDG-182: what an install or a delete leaves when the files of a version cannot
//! be removed. A `release` may leave folders without write permission (the module
//! cache of Go is one), and nothing below them can be deleted before it is given back.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::Value;
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PUBLIC: &str = "9.0.0";
/// Leaves a folder that nobody can write to, with a file in it.
const READ_ONLY: &str =
    "release: \"mkdir -p cache/mod && touch cache/mod/file && chmod 555 cache/mod cache\"\n";
const HEALTH: &str = "healthCheck:\n  path: /health\n  mode: on-deploy\n";

/// Answers with the code that was in the version when its process started, as a
/// real process does, and is unhealthy when that code says so.
struct CodeFactory;

struct CodeIsolate(String);

impl IsolateFactory for CodeFactory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        let code = fs::read_to_string(worker.dir.join("index.ts")).unwrap_or_default();
        Box::new(CodeIsolate(code))
    }
}

#[async_trait::async_trait]
impl Isolate for CodeIsolate {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: if self.0.contains("unhealthy") {
                503
            } else {
                200
            },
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

struct Lab {
    root: tempfile::TempDir,
    app: Router,
    pool: WorkerPool,
}

impl Drop for Lab {
    fn drop(&mut self) {
        // What a failed test left has to go with the temporary folder.
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+rwX"])
            .arg(self.root.path())
            .status();
    }
}

fn lab() -> Lab {
    let root = tempfile::tempdir().unwrap();
    let roots = [root.path().to_path_buf()];
    let index = load_manifests_at_boot(&[], None, &roots, ReservedHosts::default()).unwrap();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(CodeFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool: pool.clone(),
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    });
    Lab { root, app, pool }
}

fn package_with(version: &str, files: &[(&str, &str)], extra: &str) -> Vec<u8> {
    // Only a draft can be replaced, and only a public version can be the default.
    let visibility = match version {
        PUBLIC => "public",
        _ => "internal",
    };
    let manifest = format!(
        "name: loja\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nvisibility: {visibility}\n{extra}"
    );
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    let manifest = [("manifest.yaml", manifest.as_str())];
    for (name, contents) in manifest.iter().chain(files) {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    cursor.into_inner()
}

impl Lab {
    async fn send(&self, method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, String) {
        self.send_to("1.0.0", method, uri, body).await
    }

    async fn send_to(
        &self,
        version: &str,
        method: &str,
        uri: &str,
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {ROOT_KEY}"))
            .header(
                "x-edger-control-authorization",
                format!("Bearer {ROOT_KEY}"),
            )
            .header("x-edger-expected-revision", self.revision())
            .header("x-edger-worker-version", version)
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn install(&self, query: &str, code: &str, extra: &str) -> (StatusCode, Value) {
        self.install_version("1.0.0", query, code, extra).await
    }

    async fn install_version(
        &self,
        version: &str,
        query: &str,
        code: &str,
        extra: &str,
    ) -> (StatusCode, Value) {
        let uri = format!("/api/admin/workers/install{query}");
        let zip = package_with(version, &[("index.ts", code)], extra);
        let (status, body) = self.send("POST", &uri, zip).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn visit(&self) -> (StatusCode, String) {
        self.visit_version("1.0.0").await
    }

    async fn visit_version(&self, version: &str) -> (StatusCode, String) {
        self.send_to(version, "GET", "/api/admin/workers/loja/invoke", vec![])
            .await
    }

    async fn delete(&self) -> (StatusCode, String) {
        self.send("DELETE", "/api/admin/workers/loja?version=1.0.0", vec![])
            .await
    }

    /// A replacement names the revision that it replaces.
    fn revision(&self) -> String {
        let marker = self.root.path().join("loja/.edger-revision");
        let marker = fs::read_to_string(marker).unwrap_or_default();
        marker.lines().next().unwrap_or_default().to_string()
    }

    /// Nothing that an install or a delete moved away is left.
    #[track_caller]
    fn assert_no_leftovers(&self) {
        let left: Vec<_> = fs::read_dir(self.root.path().join(".edger-swaps"))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
    }

    fn version_dir(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    fn processes(&self) -> usize {
        let groups = self.pool.get_metrics().worker_groups;
        groups.iter().map(|group| group.total_processes).sum()
    }
}

/// The folder of a version itself is read-only, so it cannot be moved away.
#[tokio::test]
async fn a_delete_that_stops_halfway_puts_every_version_back() {
    let lab = lab();
    for version in ["1.0.0", "2.0.0"] {
        let (status, body) = lab.install_version(version, "", version, "").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let last = lab.root.path().join("loja@2.0.0");
    fs::set_permissions(&last, fs::Permissions::from_mode(0o555)).unwrap();

    let (status, body) = lab.send("DELETE", "/api/admin/workers/loja", vec![]).await;
    assert!(!status.is_success(), "{body}");
    assert!(body.contains("DEPLOY_IO"), "{body}");
    assert_eq!(lab.version_dir(), ["loja", "loja@2.0.0"]);
    lab.assert_no_leftovers();
    for version in ["1.0.0", "2.0.0"] {
        let (status, body) = lab.visit_version(version).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, version));
    }
}

/// The version left the index, and only then something failed.
#[tokio::test]
async fn a_delete_that_fails_at_the_end_leaves_no_process() {
    let lab = lab();
    let (status, body) = lab.install_version(PUBLIC, "", "code", "").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let promote = format!("/api/admin/workers/loja/promote?version={PUBLIC}");
    let (status, body) = lab.send("POST", &promote, vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.visit_version(PUBLIC).await.1, "code");
    assert_eq!(lab.processes(), 1);

    let pointers = lab.root.path().join(".edger-defaults");
    fs::set_permissions(&pointers, fs::Permissions::from_mode(0o555)).unwrap();
    let (status, body) = lab.send("DELETE", "/api/admin/workers/loja", vec![]).await;
    assert!(!status.is_success(), "{body}");
    assert_eq!(lab.visit_version(PUBLIC).await.0, StatusCode::NOT_FOUND);
    assert_eq!(lab.processes(), 0);
}

/// A folder with the name of a temporary marker is refused, when the previous
/// version is already out of its place.
#[tokio::test]
async fn a_replacement_refused_on_disk_puts_the_previous_version_back() {
    for folder in [".edger-enabled-x.tmp/file", ".edger-release-x.tmp/file"] {
        let lab = lab();
        lab.install("", "good", READ_ONLY).await;
        let files = [("index.ts", "refused"), (folder, "")];
        let zip = package_with("1.0.0", &files, READ_ONLY);
        let (status, body) = lab
            .send("POST", "/api/admin/workers/install?force=true", zip)
            .await;
        assert!(!status.is_success(), "{folder}: {body}");
        assert!(body.contains("shipped marker"), "{folder}: {body}");
        let (status, body) = lab.visit().await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, "good"),
            "{folder}"
        );
        lab.assert_no_leftovers();
    }
}

fn is_read_only(dir: &Path) -> bool {
    fs::metadata(dir).unwrap().permissions().readonly()
}

#[tokio::test]
async fn a_refused_replacement_never_answers_after_the_rollback() {
    let lab = lab();
    let (status, body) = lab.install("", "good", READ_ONLY).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(lab.visit().await.1, "good");
    let dir = lab.root.path().join(&lab.version_dir()[0]);
    assert!(is_read_only(&dir.join("cache")));

    let extra = format!("{READ_ONLY}{HEALTH}");
    let (_, body) = lab.install("?force=true", "unhealthy", &extra).await;
    assert_eq!(body["code"], "DEPLOY_HEALTH_CHECK_FAILED", "{body}");

    let (status, body) = lab.visit().await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "good"));
    lab.assert_no_leftovers();
}

#[tokio::test]
async fn a_refused_first_install_can_be_tried_again() {
    let lab = lab();
    let extra = format!("{READ_ONLY}{HEALTH}");
    let (_, body) = lab.install("", "unhealthy", &extra).await;
    assert_eq!(body["code"], "DEPLOY_HEALTH_CHECK_FAILED", "{body}");
    assert!(lab.version_dir().is_empty(), "{:?}", lab.version_dir());
    assert_eq!(lab.processes(), 0);

    let (status, body) = lab.install("", "good", &extra).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(lab.visit().await.1, "good");
}

#[tokio::test]
async fn a_deleted_version_leaves_no_process_and_no_file() {
    let lab = lab();
    lab.install("", "old", READ_ONLY).await;
    assert_eq!(lab.visit().await.1, "old");

    let (status, body) = lab.delete().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.processes(), 0);
    lab.assert_no_leftovers();

    lab.install("", "new", "").await;
    assert_eq!(lab.visit().await.1, "new");
}

#[tokio::test]
async fn a_replacement_that_works_is_a_success() {
    let lab = lab();
    lab.install("", "old", READ_ONLY).await;
    let (status, body) = lab.install("?force=true", "new", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.visit().await.1, "new");
    lab.assert_no_leftovers();
}
