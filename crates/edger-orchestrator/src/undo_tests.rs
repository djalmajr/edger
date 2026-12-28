//! EDG-186: the files of a version that nobody can remove. The operation is done,
//! the answer says so, and no process of the removed version goes on.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

use crate::version_dir::{testing, Point};
use crate::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};

/// From now on nothing leaves `.edger-swaps`, as with a disk that fails after the
/// files were moved there.
fn hold_swaps(root: &Path) {
    let swaps = root.join(".edger-swaps");
    testing::at(Point::TreeDirSeen, move || set_mode(&swaps, 0o555));
}

fn set_mode(dir: &Path, mode: u32) {
    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
}

/// Its health check answers 503 in a version with `unhealthy`, and in every case
/// is the moment from which nothing leaves `.edger-swaps`.
struct Factory(PathBuf);

struct Process {
    root: PathBuf,
    status: u16,
    /// Not even the rename into `.edger-swaps` works.
    hold_now: bool,
}

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        let unhealthy = worker.dir.join("unhealthy").exists();
        Box::new(Process {
            root: self.0.clone(),
            status: if unhealthy { 503 } else { 200 },
            hold_now: worker.config.env.contains_key("HOLD_NOW"),
        })
    }
}

#[async_trait::async_trait]
impl Isolate for Process {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        if req.uri.contains("/health") {
            if self.hold_now {
                set_mode(&self.root.join(".edger-swaps"), 0o555);
            } else {
                hold_swaps(&self.root);
            }
        }
        Ok(SerializedResponse {
            status: self.status,
            headers: Vec::new(),
            body: None,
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
        let swaps = self.root.path().join(".edger-swaps");
        if swaps.exists() {
            let _ = fs::set_permissions(&swaps, fs::Permissions::from_mode(0o755));
        }
    }
}

impl Lab {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let roots = [root.path().to_path_buf()];
        let index = load_manifests_at_boot(&[], None, &roots, ReservedHosts::default()).unwrap();
        let factory = Arc::new(Factory(root.path().to_path_buf()));
        let pool = WorkerPool::with_factory(PoolConfig::default(), factory);
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        let app = build_pipeline(OrchestratorState {
            server,
            pool: pool.clone(),
            index,
            auth: ControlAuth::with_static_key("root"),
        });
        Self { root, app, pool }
    }

    async fn send(&self, method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, String) {
        let marker = self.root.path().join("loja/.edger-revision");
        let revision = fs::read_to_string(marker).unwrap_or_default();
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer root")
            .header("x-edger-control-authorization", "Bearer root")
            .header("x-edger-expected-revision", revision.trim())
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn install(&self, query: &str, file: &str, extra: &str) -> (StatusCode, String) {
        let (version, extra) = match extra.strip_prefix("version: ") {
            Some(version) => (version, ""),
            None => ("1.0.0", extra),
        };
        let manifest = format!(
            "name: loja\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nvisibility: internal\n{extra}"
        );
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (name, contents) in [
            ("manifest.yaml", manifest.as_str()),
            ("index.ts", ""),
            (file, ""),
        ] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
        let uri = format!("/api/admin/workers/install{query}");
        self.send("POST", &uri, cursor.into_inner()).await
    }

    async fn visit(&self) -> StatusCode {
        self.send("GET", "/api/admin/workers/loja/invoke", vec![])
            .await
            .0
    }

    fn processes(&self) -> usize {
        let groups = self.pool.get_metrics().worker_groups;
        groups.iter().map(|group| group.total_processes).sum()
    }

    /// The removal failed, or the test proves nothing.
    #[track_caller]
    fn assert_files_are_left(&self) {
        assert!(!testing::still_waiting(), "nothing was removed");
        let left = fs::read_dir(self.root.path().join(".edger-swaps")).unwrap();
        assert_eq!(left.count(), 1);
    }
}

const HEALTH: &str = "healthCheck:\n  path: /health\n  mode: on-deploy\n";

#[tokio::test]
async fn a_delete_whose_files_stay_ends_the_processes() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    assert_eq!(lab.visit().await, StatusCode::OK);
    assert_eq!(lab.processes(), 1);

    hold_swaps(lab.root.path());
    let uri = "/api/admin/workers/loja?version=1.0.0";
    let (status, body) = lab.send("DELETE", uri, vec![]).await;
    lab.assert_files_are_left();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.processes(), 0);
}

#[tokio::test]
async fn a_replacement_whose_old_files_stay_is_a_success() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    let (status, body) = lab.install("?force=true", "b", HEALTH).await;
    lab.assert_files_are_left();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(lab.root.path().join("loja/b").exists());
}

#[tokio::test]
async fn a_replacement_whose_old_files_stay_is_named_removed() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    let (status, body) = lab.install("?force=true", "b", HEALTH).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    lab.assert_files_are_left();
    let left = fs::read_dir(lab.root.path().join(".edger-swaps"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    assert!(
        left.starts_with("removed-loja-"),
        "the confirmed swap is removed-, not previous-: {left}"
    );
}

#[tokio::test]
async fn a_refused_version_whose_files_stay_is_out_of_its_place() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    for replaced in [false, true] {
        let lab = Lab::new();
        if replaced {
            lab.install("", "a", "").await;
        }
        let query = if replaced { "?force=true" } else { "" };
        // The files leave by a rename that the held folder would refuse, so the
        // hold begins when the removal does.
        let (_, body) = lab.install(query, "unhealthy", HEALTH).await;
        lab.assert_files_are_left();
        assert!(body.contains("DEPLOY_HEALTH_CHECK_FAILED"), "{body}");
        assert_eq!(lab.root.path().join("loja").exists(), replaced);
        assert!(!lab.root.path().join("loja/unhealthy").exists());
        assert_eq!(lab.processes(), 0);
    }
}

#[tokio::test]
async fn a_rollback_that_fails_ends_the_processes_of_the_refused_version() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    let extra = format!("{HEALTH}env:\n  HOLD_NOW: \"1\"\n");
    let (status, body) = lab.install("?force=true", "unhealthy", &extra).await;
    assert!(!status.is_success(), "{body}");
    assert!(body.contains("DEPLOY_IO"), "{body}");
    assert_eq!(lab.processes(), 0);
}

const ID: &str = "111122223333444455556666";

impl Lab {
    /// In the way of the last rename of the next operation on `loja`: a swap of an
    /// earlier one, whose new name is taken.
    fn block_the_confirmation(&self) {
        for name in ["previous", "removed"] {
            let dir = self
                .root
                .path()
                .join(format!(".edger-swaps/{name}-loja-{ID}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("stale"), "").unwrap();
        }
    }

    fn next_start(&self) {
        crate::interrupted_swaps::clean_interrupted_swaps(&[self.root.path().to_path_buf()]);
    }

    fn has(&self, file: &str) -> bool {
        self.root.path().join("loja").join(file).exists()
    }
}

/// (EDG-187) The answer and the next start agree, whatever failed.
#[tokio::test]
async fn an_install_that_cannot_be_confirmed_is_refused_and_undone() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    lab.block_the_confirmation();
    let (status, body) = lab.install("?force=true", "b", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("failed to confirm loja@1.0.0"), "{body}");
    assert!(lab.has("a") && !lab.has("b"));
    assert_eq!(lab.visit().await, StatusCode::OK);
}

#[tokio::test]
async fn an_install_whose_folder_fails_at_the_end_goes_back_at_the_next_start() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    let extra = format!("{HEALTH}env:\n  HOLD_NOW: \"1\"\n");
    let (status, body) = lab.install("?force=true", "b", &extra).await;
    assert!(!status.is_success(), "{body}");
    set_mode(&lab.root.path().join(".edger-swaps"), 0o755);
    lab.next_start();
    assert!(lab.has("a") && !lab.has("b"));
}

#[tokio::test]
async fn a_deletion_that_cannot_be_confirmed_puts_the_version_back() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    lab.block_the_confirmation();
    let uri = "/api/admin/workers/loja?version=1.0.0";
    let (status, body) = lab.send("DELETE", uri, vec![]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(lab.has("a"));
    assert_eq!(lab.visit().await, StatusCode::OK);
}

/// After a success, a version that an earlier failure left behind is not put back.
#[tokio::test]
async fn a_success_settles_what_an_earlier_failure_left() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    for operation in ["install", "force", "delete"] {
        let lab = Lab::new();
        if operation != "install" {
            lab.install("", "a", "").await;
        }
        let left = lab
            .root
            .path()
            .join(format!(".edger-swaps/previous-loja-{ID}"));
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("stale"), "").unwrap();
        let (status, body) = match operation {
            "install" => lab.install("", "b", "").await,
            "force" => lab.install("?force=true", "b", "").await,
            _ => {
                let uri = "/api/admin/workers/loja?version=1.0.0";
                lab.send("DELETE", uri, vec![]).await
            }
        };
        assert!(status.is_success(), "{operation}: {body}");
        lab.next_start();
        assert!(!lab.has("stale"), "{operation}");
        assert_eq!(lab.has("b"), operation != "delete", "{operation}");
    }
}

/// The activation comes after the confirmation, and can still refuse.
#[tokio::test]
async fn an_install_refused_after_its_confirmation_puts_the_previous_version_back() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    lab.install("", "a", "").await;
    lab.install("", "other", "version: 2.0.0").await;
    let _busy =
        crate::deploy::claim_worker_mutation_slot(lab.root.path(), "loja", "2.0.0").unwrap();
    let (_, body) = lab.install("?force=true", "b", "").await;
    assert!(body.contains("DEPLOY_IN_PROGRESS"), "{body}");
    assert!(lab.has("a") && !lab.has("b"));
}
