//! EDG-141 [E5]: a delete takes the recent errors of what it deleted with it,
//! the ones that the console shows in "Needs attention".

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tower::ServiceExt;

const ROOT_KEY: &str = "errors-root";

/// Every visit fails; one to `/slow` once `gate` lets it.
struct Failing {
    gate: Arc<Semaphore>,
    entered: Arc<Semaphore>,
}

impl IsolateFactory for Failing {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Self {
            gate: Arc::clone(&self.gate),
            entered: Arc::clone(&self.entered),
        })
    }
}

#[async_trait::async_trait]
impl Isolate for Failing {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        if req.uri.contains("slow") {
            self.entered.add_permits(1);
            let _open = self.gate.acquire().await.unwrap();
        }
        Err(IsolationError::new("BOOM", "the app is broken"))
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
    root: tempfile::TempDir,
    app: Router,
    state: OrchestratorState,
    gate: Arc<Semaphore>,
    entered: Arc<Semaphore>,
}

fn write_app(root: &Path, name: &str, version: &str) {
    let dir = root.join(format!("{name}@{version}"));
    fs::create_dir(&dir).unwrap();
    let manifest = format!("name: {name}\nversion: {version}\nkind: fetch\nentrypoint: index.ts\n");
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    fs::write(dir.join("index.ts"), "").unwrap();
}

/// `app` 1.0.0 and 2.0.0, and `other` 1.0.0.
fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    for (name, version) in [("app", "1.0.0"), ("app", "2.0.0"), ("other", "1.0.0")] {
        write_app(root.path(), name, version);
    }
    let index = load_manifests_at_boot(
        &[],
        None,
        &[root.path().to_path_buf()],
        ReservedHosts::default(),
    )
    .unwrap();
    let gate = Arc::new(Semaphore::new(1));
    let entered = Arc::new(Semaphore::new(0));
    let factory = Failing {
        gate: Arc::clone(&gate),
        entered: Arc::clone(&entered),
    };
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(factory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let state = OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    };
    Fixture {
        root,
        app: build_pipeline(state.clone()),
        state,
        gate,
        entered,
    }
}

impl Fixture {
    async fn call(&self, method: &str, uri: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "edger.local")
            .header("authorization", format!("Bearer {ROOT_KEY}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn visits_fail(&self) {
        for path in ["/app@1.0.0/", "/app@2.0.0/", "/app@2.0.0/", "/other/"] {
            assert_eq!(self.call("GET", path).await.0, 500, "{path}");
        }
    }

    /// A visit to `app@2.0.0` that is already in the app.
    async fn slow_visit(&self) -> tokio::task::JoinHandle<StatusCode> {
        let app = self.app.clone();
        let visit = tokio::spawn(async move {
            let request = Request::get("/app@2.0.0/slow")
                .header("host", "edger.local")
                .body(Body::empty())
                .unwrap();
            app.oneshot(request).await.unwrap().status()
        });
        self.entered.acquire().await.unwrap().forget();
        visit
    }

    async fn delete(&self, target: &str) {
        let (status, body) = self
            .call("DELETE", &format!("/api/admin/workers/{target}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// The count of each app in the summary of the console.
    async fn counts(&self) -> Value {
        let (status, body) = self.call("GET", "/api/admin/workers/error-summary").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let apps = body["summary"].as_object().unwrap();
        let counts = apps
            .iter()
            .map(|(name, summary)| (name.clone(), summary["count"].clone()));
        Value::Object(counts.collect())
    }
}

#[tokio::test]
async fn a_deleted_app_leaves_no_recent_error() {
    let fixture = fixture();
    fixture.visits_fail().await;
    assert_eq!(fixture.counts().await, json!({ "app": 3, "other": 1 }));
    fixture.delete("app").await;
    assert_eq!(fixture.counts().await, json!({ "other": 1 }));
    // Nor when the name comes back.
    write_app(fixture.root.path(), "app", "3.0.0");
    edger_orchestrator::deploy::rescan_workers(&fixture.state.index, false).unwrap();
    let (status, body) = fixture.call("GET", "/api/admin/workers/app/errors").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["errors"], json!([]));
}

#[tokio::test]
async fn a_deleted_version_takes_only_its_own_errors() {
    let fixture = fixture();
    fixture.visits_fail().await;
    fixture.delete("app?version=2.0.0").await;
    assert_eq!(fixture.counts().await, json!({ "app": 1, "other": 1 }));
    let (_, body) = fixture.call("GET", "/api/admin/workers/app/errors").await;
    let error = &body["errors"][0];
    assert_eq!(error["code"], "WORKER_ERROR", "{body}");
    assert_eq!(error.get("version"), None, "the answer keeps its shape");
    // The last version is the app.
    fixture.delete("app?version=1.0.0").await;
    assert_eq!(fixture.counts().await, json!({ "other": 1 }));
}

/// [concurrency] A visit that fails after its version is gone does not bring the
/// app back to the console.
#[tokio::test]
async fn a_visit_that_ends_after_the_delete_leaves_nothing() {
    let fixture = fixture();
    let hold = fixture.gate.acquire().await.unwrap();
    let visit = fixture.slow_visit().await;
    fixture.state.index.remove_worker("app", "2.0.0").unwrap();
    drop(hold);
    let status = tokio::time::timeout(Duration::from_secs(10), visit).await;
    assert_eq!(status.unwrap().unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.counts().await, json!({}));
}

/// [concurrency] The version is installed again while the delete still waits for
/// a visit of the old one: the errors of the new one stay, and the late error of
/// the old one is not among them.
#[tokio::test]
async fn an_install_during_the_delete_keeps_its_own_errors() {
    let fixture = fixture();
    fixture.visits_fail().await;
    let hold = fixture.gate.acquire().await.unwrap();
    let visit = fixture.slow_visit().await;
    let request = Request::delete("/api/admin/workers/app?version=2.0.0")
        .header("host", "edger.local")
        .header("authorization", format!("Bearer {ROOT_KEY}"))
        .body(Body::empty())
        .unwrap();
    let delete = tokio::spawn(fixture.app.clone().oneshot(request));
    let old = fixture.root.path().join("app@2.0.0");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while old.exists() {
        assert!(tokio::time::Instant::now() < deadline, "not deleted");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!delete.is_finished(), "it waits for the visit");
    assert_eq!(fixture.counts().await, json!({ "app": 1, "other": 1 }));

    write_app(fixture.root.path(), "app", "2.0.0");
    edger_orchestrator::deploy::rescan_workers(&fixture.state.index, false).unwrap();
    assert_eq!(fixture.call("GET", "/app@2.0.0/").await.0, 500);
    assert_eq!(fixture.counts().await, json!({ "app": 2, "other": 1 }));
    drop(hold);
    let deleted = tokio::time::timeout(Duration::from_secs(20), delete).await;
    assert_eq!(deleted.unwrap().unwrap().unwrap().status(), StatusCode::OK);
    assert_eq!(visit.await.unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.counts().await, json!({ "app": 2, "other": 1 }));
}
