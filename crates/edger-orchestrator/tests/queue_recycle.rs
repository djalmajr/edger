//! EDG-121: a visit that waits in the queue of an app when the version is
//! recycled, replaced, disabled, deleted or retired gets what a visit that
//! arrives now gets. Everything goes through the real router and the real admin
//! routes; the isolate only holds the answers until the test releases them.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, StreamedResponse, WorkerConfig,
    WorkerRef, WorkerResponse,
};
use edger_orchestrator::observability::OperationalEventQuery;
use edger_orchestrator::sse_broker::{SseBroker, SseLimits};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ControlAuth, CronMetrics, CronScheduler,
    CronSchedulerConfig, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const EVENTS: &str = "sse:\n  subscribe: [\"/events\"]\n  publish: [\"/publish\"]\n";

/// Answers `<version> <MODE of the env> <code on disk at the start> <body>`.
#[derive(Clone)]
struct Guests {
    started: Arc<Mutex<Vec<String>>>,
    delivered: Arc<Mutex<Vec<String>>>,
    answers: Arc<Semaphore>,
    /// One permit per start; there are plenty until a test takes them away.
    starts: Arc<Semaphore>,
    /// The end of a process whose socket broke waits for the next start, so the
    /// refill of `minProcesses` has the slot before the transport retry looks.
    refill_first: Arc<AtomicBool>,
}

struct Guest {
    guests: Guests,
    worker: WorkerRef,
    code: String,
    /// Starts so far, when the socket broke.
    broke_at: Option<usize>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        let Some(starts) = self.broke_at else { return };
        if !self.guests.refill_first.load(Ordering::SeqCst) {
            return;
        }
        // `block_in_place`: the refill may be a task of this very thread.
        tokio::task::block_in_place(|| {
            let limit = Instant::now() + Duration::from_secs(5);
            while self.guests.started.lock().unwrap().len() == starts && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    }
}

#[async_trait]
impl Isolate for Guest {
    async fn prepare(&mut self, config: &WorkerConfig) -> Result<(), IsolationError> {
        self.code = fs::read_to_string(self.worker.dir.join("index.ts"))
            .map_err(|err| IsolationError::new("TEST_NO_CODE", err.to_string()))?;
        let mode = config.env.get("MODE").cloned().unwrap_or_default();
        let started = format!("{} {mode} {}", self.worker.version, self.code);
        self.guests.started.lock().unwrap().push(started);
        self.guests.starts.acquire().await.unwrap().forget();
        Ok(())
    }

    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let path = req.uri.split('?').next().unwrap_or_default().to_string();
        let again = self.guests.delivered.lock().unwrap().contains(&req.uri);
        let broken = req.uri.contains("broken") || (req.uri.contains("breaks-once") && !again);
        self.guests.delivered.lock().unwrap().push(req.uri);
        self.guests.answers.acquire().await.unwrap().forget();
        if broken {
            self.broke_at = Some(self.guests.started.lock().unwrap().len());
            return Err(IsolationError::new("UDS_IO", "test: the socket broke"));
        }
        let headers = match path.as_str() {
            "/events" => vec![("x-edger-sse-subscribe".to_string(), "room.1".to_string())],
            _ => vec![],
        };
        let mode = config.env.get("MODE").cloned().unwrap_or_default();
        let body = String::from_utf8(req.body.unwrap_or_default().to_vec()).unwrap();
        let text = format!("{} {mode} {} {body}", self.worker.version, self.code);
        Ok(SerializedResponse {
            status: 200,
            headers,
            body: Some(text.into()),
        })
    }

    async fn execute_fetch_stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        let streamed = req.uri == "/stream";
        let response = self.execute_fetch(req, config).await?;
        if !streamed {
            return Ok(WorkerResponse::Buffered(response));
        }
        let chunk: Result<Bytes, IsolationError> = Ok(response.body.unwrap());
        Ok(WorkerResponse::Streamed(StreamedResponse {
            status: 200,
            headers: response.headers,
            body: Box::pin(futures_util::stream::iter([chunk])),
            completed: None,
            production_complete: None,
            max_duration_elapsed_ms: None,
            frame_timeout_elapsed_ms: None,
        }))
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
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

impl IsolateFactory for Guests {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Guest {
            guests: self.clone(),
            worker: worker_ref.clone(),
            code: String::new(),
            broke_at: None,
        })
    }
}

fn manifest(name: &str, version: &str, mode: &str, extra: &str) -> String {
    format!(
        "name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nttl: 300s\nmaxProcesses: 1\nenv:\n  MODE: {mode}\n{extra}"
    )
}

fn zip_of(manifest: &str, code: &str) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    let options = zip::write::SimpleFileOptions::default();
    for (name, text) in [("manifest.yaml", manifest), ("index.ts", code)] {
        writer.start_file(name, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    cursor.into_inner()
}

type Reply = JoinHandle<(StatusCode, String)>;

struct Scene {
    root: tempfile::TempDir,
    guests: Guests,
    state: OrchestratorState,
    app: axum::Router,
}

impl Scene {
    /// Each app is `(name, version, manifest lines)`, with the code `one`.
    fn new(apps: &[(&str, &str, &str)]) -> Self {
        Self::with_capacity(PoolConfig::default().max_size, apps)
    }

    fn with_capacity(max_size: usize, apps: &[(&str, &str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        for (name, version, extra) in apps {
            let dir_name = name.trim_start_matches('@').replace('/', "-");
            let dir = root.path().join(format!("{dir_name}@{version}"));
            write_app(&dir, &manifest(name, version, "one", extra));
        }
        let guests = Guests {
            started: Arc::default(),
            delivered: Arc::default(),
            answers: Arc::new(Semaphore::new(0)),
            starts: Arc::new(Semaphore::new(1_000_000)),
            refill_first: Arc::default(),
        };
        let server = ServerState::new_unready();
        let config = PoolConfig {
            max_size,
            ..PoolConfig::default()
        };
        let pool = WorkerPool::with_factory(config, Arc::new(guests.clone()));
        server.mark_ready(pool.clone());
        server.set_sse_broker(SseBroker::new(SseLimits {
            max_connections: 8,
            max_connections_per_app: 8,
            heartbeat: Duration::from_secs(3_600),
        }));
        let state = OrchestratorState {
            server,
            pool,
            index: load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap(),
            auth: ControlAuth::with_static_key(ROOT_KEY),
        };
        Self {
            root,
            guests,
            app: build_pipeline(state.clone()),
            state,
        }
    }

    fn send(&self, method: &str, uri: &str, body: impl Into<Body>) -> Reply {
        self.send_with(method, uri, &[], body)
    }

    /// With the root credential and other headers.
    fn send_with(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> Reply {
        let bearer = format!("Bearer {ROOT_KEY}");
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-edger-control-authorization", &bearer)
            .header("authorization", bearer);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(body.into()).unwrap();
        let app = self.app.clone();
        tokio::spawn(async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let content_type = response.headers().get("content-type").cloned();
            if content_type.is_some_and(|value| value == "text/event-stream") {
                // The subscription stays open: its head is the answer.
                return (status, "subscribed".into());
            }
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        })
    }

    async fn queued(&self, count: u64) {
        self.until(&format!("{count} in the queue"), || {
            self.state.pool.get_metrics().worker_queue_queued == count
        })
        .await;
    }

    async fn delivered(&self, count: usize) {
        self.until(&format!("{count} delivered"), || {
            self.guests.delivered.lock().unwrap().len() == count
        })
        .await;
    }

    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        for _ in 0..5_000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!(
            "never: {what}; delivered {:?}",
            self.guests.delivered.lock().unwrap()
        );
    }

    /// One request inside the only process, and `visits` behind it.
    async fn crowd(&self, holder: &str, visits: &[(&str, &str)]) -> (Reply, Vec<Reply>) {
        let holder = self.send("POST", holder, "holder");
        self.delivered(1).await;
        let mut waiting = Vec::new();
        for (n, (method, uri)) in visits.iter().enumerate() {
            waiting.push(self.send(method, uri, format!("body-{n}")));
            self.queued(n as u64 + 1).await;
        }
        (holder, waiting)
    }

    fn release(&self) {
        self.guests.answers.add_permits(1_000);
    }

    fn started(&self) -> Vec<String> {
        self.guests.started.lock().unwrap().clone()
    }

    fn times_delivered(&self, uri: &str) -> usize {
        let delivered = self.guests.delivered.lock().unwrap();
        delivered.iter().filter(|seen| *seen == uri).count()
    }
}

fn write_app(dir: &Path, manifest: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    fs::write(dir.join("index.ts"), "one").unwrap();
}

const RECYCLE: &str = "/api/admin/workers/shop/recycle?version=1.0.0";

#[tokio::test]
async fn eight_visits_in_the_queue_survive_two_recycles_and_run_once() {
    let scene = Scene::new(&[("shop", "1.0.0", "")]);
    let uris: Vec<String> = (0..8).map(|n| format!("/shop/v{n}")).collect();
    let visits: Vec<_> = uris.iter().map(|uri| ("POST", uri.as_str())).collect();
    let (holder, waiting) = scene.crowd("/shop/holder", &visits).await;

    let first = scene.send("POST", RECYCLE, "");
    // One of the eight has the new process, the other seven wait for it.
    scene.delivered(2).await;
    scene.queued(7).await;
    let second = scene.send("POST", RECYCLE, "");
    scene.delivered(3).await;
    scene.queued(6).await;
    scene.release();

    assert_eq!(holder.await.unwrap().1, "1.0.0 one one holder");
    for (n, visit) in waiting.into_iter().enumerate() {
        let expected = (StatusCode::OK, format!("1.0.0 one one body-{n}"));
        assert_eq!(visit.await.unwrap(), expected);
        assert_eq!(scene.times_delivered(&format!("/v{n}")), 1);
    }
    assert_eq!(scene.times_delivered("/holder"), 1);
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    assert_eq!(second.await.unwrap().0, StatusCode::OK);
    assert_eq!(scene.started().len(), 3);
    assert_eq!(scene.state.pool.get_metrics().worker_queue_queued, 0);
}

#[tokio::test]
async fn a_replacement_in_place_serves_the_queue_with_the_new_code_and_configuration() {
    let internal = "visibility: internal\n";
    let scene = Scene::new(&[]);
    let install = |mode: &str, force: bool, revision: &str| {
        let zip = zip_of(&manifest("shop", "1.0.0", mode, internal), mode);
        let uri = format!("/api/admin/workers/install?force={force}");
        let headers = [("x-edger-expected-revision", revision)];
        scene.send_with("POST", &uri, &headers, zip)
    };
    let (status, installed) = install("one", false, "").await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{installed}");
    let installed: serde_json::Value = serde_json::from_str(&installed).unwrap();
    let revision = installed["revision"].as_str().unwrap();

    // Only an internal call reaches this version, as the cron does.
    let visit = |uri: &str| scene.send_with("GET", uri, &[("x-edger-internal", "true")], "");
    let holder = visit("/shop/holder");
    scene.delivered(1).await;
    let waiting = [visit("/shop/a"), visit("/shop/b"), visit("/shop/c")];
    scene.queued(3).await;
    let replace = install("two", true, revision);
    scene.delivered(2).await;
    scene.release();
    let replace = replace.await.unwrap();
    assert_eq!(replace.0, StatusCode::OK, "{}", replace.1);
    assert_eq!(holder.await.unwrap().1, "1.0.0 one one ");
    for visit in waiting {
        let expected = (StatusCode::OK, "1.0.0 two two ".into());
        assert_eq!(visit.await.unwrap(), expected);
    }
    // Nothing of the old configuration came back to the cache.
    assert_eq!(scene.started(), ["1.0.0 one one", "1.0.0 two two"]);
    assert_eq!(visit("/shop/now").await.unwrap().1, "1.0.0 two two ");
}

#[tokio::test]
async fn an_upload_of_files_serves_the_queue_with_the_new_code() {
    let scene = Scene::new(&[("shop", "1.0.0", "")]);
    let visits = [("GET", "/shop/a"), ("GET", "/shop/b")];
    let (holder, waiting) = scene.crowd("/shop/holder", &visits).await;
    let zip = zip_of(&manifest("shop", "1.0.0", "one", ""), "two");
    let upload = scene.send("POST", "/api/admin/workers/shop/files?version=1.0.0", zip);
    scene.delivered(2).await;
    scene.release();
    assert_eq!(upload.await.unwrap().0, StatusCode::OK);
    assert_eq!(holder.await.unwrap().1, "1.0.0 one one holder");
    for (n, visit) in waiting.into_iter().enumerate() {
        let expected = (StatusCode::OK, format!("1.0.0 one two body-{n}"));
        assert_eq!(visit.await.unwrap(), expected);
    }
}

#[tokio::test]
async fn a_version_that_left_answers_the_queue_as_it_answers_a_new_visit() {
    for (method, uri) in [
        ("POST", "/api/admin/workers/shop/disable?version=1.0.0"),
        ("DELETE", "/api/admin/workers/shop?version=1.0.0"),
    ] {
        for older in [false, true] {
            let mut apps = vec![("shop", "1.0.0", "")];
            if older {
                apps.push(("shop", "0.9.0", ""));
            }
            let scene = Scene::new(&apps);
            let visits = [("GET", "/shop/x"), ("GET", "/shop@1.0.0/x")];
            let (holder, waiting) = scene.crowd("/shop/holder", &visits).await;
            let change = scene.send(method, uri, "");
            scene.queued(0).await;
            scene.release();
            assert_eq!(holder.await.unwrap().0, StatusCode::OK);
            let change = change.await.unwrap();
            assert_eq!(change.0, StatusCode::OK, "{uri}: {}", change.1);

            let mut statuses = Vec::new();
            for (visit, (_, uri)) in waiting.into_iter().zip(visits) {
                let (status, body) = visit.await.unwrap();
                let fresh = scene.send("GET", uri, "").await.unwrap();
                assert_eq!(status, fresh.0, "{uri}: {body}");
                if status == StatusCode::OK {
                    assert_eq!(body, "0.9.0 one one body-0");
                } else {
                    assert_eq!(body, fresh.1);
                }
                statuses.push(status);
            }
            // The pin never moves to another version.
            let unpinned = if older {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(statuses, [unpinned, StatusCode::NOT_FOUND]);
            let again = scene
                .started()
                .iter()
                .filter(|started| started.starts_with("1.0.0"))
                .count();
            assert_eq!(again, 1, "no process for the version that left");
        }
    }
}

#[tokio::test]
async fn a_promote_that_retires_the_version_moves_its_queue_to_the_new_default() {
    let scene = Scene::new(&[
        ("shop", "1.0.0", ""),
        ("shop", "2.0.0", ""),
        ("shop", "3.0.0", ""),
    ]);
    let promote = |version: &str| {
        let uri = format!("/api/admin/workers/shop/promote?version={version}");
        scene.send("POST", &uri, "")
    };
    assert_eq!(promote("1.0.0").await.unwrap().0, StatusCode::OK);
    let visits = [("GET", "/shop/a"), ("GET", "/shop/b")];
    let (holder, waiting) = scene.crowd("/shop/holder", &visits).await;
    // 1.0.0 is the previous default and stays; the next promote retires it.
    assert_eq!(promote("2.0.0").await.unwrap().0, StatusCode::OK);
    scene.queued(2).await;
    assert_eq!(promote("3.0.0").await.unwrap().0, StatusCode::OK);
    scene.delivered(2).await;
    scene.release();
    assert_eq!(holder.await.unwrap().1, "1.0.0 one one holder");
    for (n, visit) in waiting.into_iter().enumerate() {
        let expected = (StatusCode::OK, format!("3.0.0 one one body-{n}"));
        assert_eq!(visit.await.unwrap(), expected);
    }
}

/// A recycle with one visit of the given kind in the queue.
async fn recycled_visit(extra: &str, method: &str, uri: &str) -> (StatusCode, String) {
    let scene = Scene::new(&[("shop", "1.0.0", extra)]);
    let (holder, mut waiting) = scene.crowd("/shop/holder", &[(method, uri)]).await;
    let recycle = scene.send("POST", RECYCLE, "");
    scene.delivered(2).await;
    scene.release();
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
    assert_eq!(recycle.await.unwrap().0, StatusCode::OK);
    assert_eq!(scene.guests.delivered.lock().unwrap().len(), 2, "{uri}");
    waiting.remove(0).await.unwrap()
}

#[tokio::test]
async fn a_streamed_answer_survives_a_recycle() {
    let reply = recycled_visit("", "POST", "/shop/stream").await;
    assert_eq!(reply, (StatusCode::OK, "1.0.0 one one body-0".into()));
}

#[tokio::test]
async fn an_sse_subscription_survives_a_recycle() {
    let reply = recycled_visit(EVENTS, "GET", "/shop/events").await;
    assert_eq!(reply, (StatusCode::OK, "subscribed".into()));
}

#[tokio::test]
async fn an_sse_publication_survives_a_recycle() {
    let reply = recycled_visit(EVENTS, "POST", "/shop/publish").await;
    assert_eq!(reply, (StatusCode::OK, "1.0.0 one one body-0".into()));
}

#[tokio::test]
async fn an_invoke_survives_a_recycle() {
    let reply = recycled_visit("", "POST", "/api/admin/workers/shop/invoke/x").await;
    assert_eq!(reply, (StatusCode::OK, "1.0.0 one one body-0".into()));
}

#[tokio::test]
async fn a_visit_by_plugin_base_survives_a_recycle() {
    let reply = recycled_visit("base: /store\n", "POST", "/store/x").await;
    assert_eq!(reply, (StatusCode::OK, "1.0.0 one one body-0".into()));
}

#[tokio::test]
async fn a_cron_job_survives_a_recycle() {
    let cron = "cron:\n  - schedule: \"@every 1s\"\n    path: /tick\n    method: POST\n";
    let scene = Scene::new(&[("shop", "1.0.0", cron)]);
    let (holder, _) = scene.crowd("/shop/holder", &[]).await;
    let metrics = CronMetrics::default();
    let mut scheduler = CronScheduler::start(
        CronSchedulerConfig::new(Some(ROOT_KEY.into())),
        scene.state.index.clone(),
        scene.app.clone(),
        metrics.clone(),
    )
    .await;
    scene.queued(1).await;
    let recycle = scene.send("POST", RECYCLE, "");
    scene.delivered(2).await;
    scene.release();
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
    assert_eq!(recycle.await.unwrap().0, StatusCode::OK);
    assert_eq!(scene.guests.delivered.lock().unwrap()[1], "/tick");
    scheduler.shutdown().await;
    assert_eq!(metrics.failures_total(), 0);
}

/// The transport retry of a `GET` exists without any recycle; a recycle between
/// its two executions does not give it a third one.
#[tokio::test]
async fn a_recycle_does_not_renew_the_transport_retry() {
    // An ordinary visit, and one that goes through the SSE execution.
    for uri in ["/broken", "/events?broken"] {
        let scene = Scene::new(&[("shop", "1.0.0", EVENTS)]);
        let visit = scene.send("GET", &format!("/shop{uri}"), "");
        scene.delivered(1).await;
        let recycle = scene.send("POST", RECYCLE, "");
        let group_left = || scene.state.pool.worker_stats().is_empty();
        scene.until("the recycle", group_left).await;
        scene.release();
        let (status, body) = visit.await.unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("UDS_IO"), "{body}");
        assert_eq!(scene.times_delivered(uri), 2, "{uri}");
        assert_eq!(recycle.await.unwrap().0, StatusCode::OK);
    }
}

/// A `GET` waits a little, a process receives it and breaks after the deadline
/// of the queue, and the refill of the floor takes the slot before the retry.
/// `meanwhile` is an admin call while that retry waits.
async fn retry_behind_the_refill(uri: &str, meanwhile: Option<&str>) -> (StatusCode, String) {
    let extra = format!("minProcesses: 1\nqueueTimeout: 500ms\n{EVENTS}");
    let scene = Scene::new(&[("shop", "1.0.0", &extra), ("shop", "0.9.0", "")]);
    scene.guests.refill_first.store(true, Ordering::SeqCst);
    let (holder, mut waiting) = scene
        .crowd("/shop/holder", &[("GET", &format!("/shop{uri}"))])
        .await;
    scene.guests.answers.add_permits(1);
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
    scene.delivered(2).await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    scene.guests.starts.forget_permits(1_000_000);
    scene.release();
    let visit = waiting.remove(0);
    let queue = || scene.state.pool.get_metrics().worker_queue_queued;
    let retried = || queue() == 1 || visit.is_finished();
    scene.until("the retry in the queue", retried).await;
    assert_eq!(scene.started().len(), 2, "the refill has the only slot");
    let call = meanwhile.map(|uri| scene.send("POST", uri, ""));
    if call.is_some() {
        scene.until("the retry left", || queue() == 0).await;
    }
    scene.guests.starts.add_permits(9);
    let reply = visit.await.unwrap();
    if let Some(call) = call {
        assert_eq!(call.await.unwrap().0, StatusCode::OK);
    } else {
        assert_eq!(scene.times_delivered(uri), 2);
    }
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transport_retry_waits_with_its_own_deadline() {
    let reply = retry_behind_the_refill("/breaks-once", None).await;
    assert_eq!(reply, (StatusCode::OK, "1.0.0 one one body-0".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transport_retry_of_an_sse_route_waits_with_its_own_deadline() {
    let reply = retry_behind_the_refill("/events?breaks-once", None).await;
    assert_eq!(reply, (StatusCode::OK, "subscribed".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transport_retry_in_the_queue_leaves_a_version_that_is_disabled() {
    let disable = "/api/admin/workers/shop/disable?version=1.0.0";
    let reply = retry_behind_the_refill("/breaks-once", Some(disable)).await;
    assert_eq!(reply, (StatusCode::OK, "0.9.0 one one body-0".into()));
}

#[tokio::test]
async fn a_transport_retry_notices_a_recycle_during_the_first_run() {
    for (uri, expected) in [
        ("/breaks-once", "0.9.0 one one "),
        ("/events?breaks-once", "subscribed"),
    ] {
        let scene = Scene::new(&[("shop", "1.0.0", EVENTS), ("shop", "0.9.0", EVENTS)]);
        let visit = scene.send("GET", &format!("/shop{uri}"), "");
        scene.delivered(1).await;
        let disable = scene.send("POST", "/api/admin/workers/shop/disable?version=1.0.0", "");
        let group_left = || scene.state.pool.worker_stats().is_empty();
        scene.until("the recycle", group_left).await;
        scene.release();
        assert_eq!(visit.await.unwrap(), (StatusCode::OK, expected.into()));
        assert_eq!(disable.await.unwrap().0, StatusCode::OK);
        assert_eq!(scene.started(), ["1.0.0 one one", "0.9.0 one one"]);
    }
}

/// The visit leaves an app for another one, which has its own limit.
#[tokio::test]
async fn the_rate_limit_of_the_app_that_serves_counts_a_visit_of_another_app() {
    let second = || {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    // The limit counts by clock second: a scene that crosses one says nothing.
    for _ in 0..10 {
        let scene = Scene::new(&[
            ("inner", "1.0.0", "base: /store/sub\nrateLimitRps: 9\n"),
            ("outer", "1.0.0", "base: /store\nrateLimitRps: 1\n"),
        ]);
        let (holder, mut waiting) = scene
            .crowd("/store/sub/holder", &[("GET", "/store/sub/x")])
            .await;
        let begin = second();
        let disable = "/api/admin/workers/inner/disable?version=1.0.0";
        let disable = scene.send("POST", disable, "");
        scene.delivered(2).await;
        scene.release();
        let next = scene.send("GET", "/store/next", "").await.unwrap();
        let same_second = begin == second();
        // The visit itself needs a free place in that second.
        let visit = waiting.remove(0).await.unwrap();
        assert_eq!(visit.0, StatusCode::OK, "{}", visit.1);
        assert_eq!(scene.times_delivered("/sub/x"), 1, "the outer app has it");
        assert_eq!(holder.await.unwrap().0, StatusCode::OK);
        assert_eq!(disable.await.unwrap().0, StatusCode::OK);
        if same_second {
            assert_eq!(next.0, StatusCode::TOO_MANY_REQUESTS, "{}", next.1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(1_050)).await;
    }
    panic!("every scene crossed a second");
}

#[tokio::test]
async fn the_duration_of_a_dispatch_counts_the_wait_before_the_recycle() {
    let scene = Scene::new(&[("shop", "1.0.0", "queueTimeout: 30s\n")]);
    let (holder, mut waiting) = scene.crowd("/shop/holder", &[("GET", "/shop/x")]).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let recycle = scene.send("POST", RECYCLE, "");
    scene.delivered(2).await;
    let after = Instant::now();
    scene.release();
    assert_eq!(waiting.remove(0).await.unwrap().0, StatusCode::OK);
    let after = after.elapsed();
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
    assert_eq!(recycle.await.unwrap().0, StatusCode::OK);
    let events = scene
        .state
        .server
        .operational_events()
        .query(OperationalEventQuery {
            kind: Some("dispatch".into()),
            limit: Some(100),
            ..Default::default()
        })
        .events;
    let of_visit: Vec<_> = events
        .iter()
        .filter(|event| event.path.as_deref() == Some("/x"))
        .collect();
    assert_eq!(of_visit.len(), 1, "one event for the whole visit");
    let duration = of_visit[0].duration_ms.unwrap();
    assert!(duration >= 400, "{duration} ms, {after:?} after the wait");
}

#[tokio::test]
async fn the_rate_limit_counts_a_visit_once() {
    // Two per second: the holder and the visit, and nothing left for a third.
    let scene = Scene::new(&[("limited", "1.0.0", "rateLimitRps: 2\n")]);
    let (_, mut waiting) = scene
        .crowd("/limited/holder", &[("GET", "/limited/a")])
        .await;
    let recycle = scene.send(
        "POST",
        "/api/admin/workers/limited/recycle?version=1.0.0",
        "",
    );
    scene.delivered(2).await;
    scene.release();
    assert_eq!(waiting.remove(0).await.unwrap().0, StatusCode::OK);
    assert_eq!(recycle.await.unwrap().0, StatusCode::OK);
}

#[tokio::test]
async fn the_same_name_in_another_namespace_keeps_its_queue() {
    let scene = Scene::new(&[("@a/shop", "1.0.0", ""), ("@b/shop", "1.0.0", "")]);
    let visits = [("GET", "/@b/shop/x"), ("GET", "/@b/shop/y")];
    let (holder, waiting) = scene.crowd("/@b/shop/holder", &visits).await;
    let uri = "/api/admin/workers/%40a%2Fshop/recycle?version=1.0.0";
    assert_eq!(scene.send("POST", uri, "").await.unwrap().0, StatusCode::OK);
    scene.queued(2).await;
    scene.release();
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
    for visit in waiting {
        assert_eq!(visit.await.unwrap().0, StatusCode::OK);
    }
    assert_eq!(scene.started().len(), 1);
}

#[tokio::test]
async fn a_pool_that_ends_answers_the_queue_as_before() {
    let scene = Scene::new(&[("shop", "1.0.0", "")]);
    let (holder, mut waiting) = scene.crowd("/shop/holder", &[("GET", "/shop/x")]).await;
    scene.state.pool.shutdown();
    let (status, body) = waiting.remove(0).await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("WORKER_ERROR") && body.contains("pool is shut down"));
    scene.release();
    assert_eq!(holder.await.unwrap().0, StatusCode::OK);
}

/// Everything at once on real threads: visits without a pause, a floor that is
/// refilled, new code followed by a recycle and evictions by capacity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recycles_refills_and_evictions_at_the_same_time_give_no_error() {
    let floor = "minProcesses: 1\nmaxRequests: 7\n";
    let scene = Scene::with_capacity(1, &[("shop", "1.0.0", floor), ("other", "1.0.0", "")]);
    scene.guests.answers.add_permits(1_000_000);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let visitors: Vec<_> = (0..8)
        .map(|n| {
            let (app, stop) = (scene.app.clone(), stop.clone());
            tokio::spawn(async move {
                let mut served = 0;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let uri = if n == 7 { "/other/x" } else { "/shop/x" };
                    let request = Request::get(uri).body(Body::empty()).unwrap();
                    let response = app.clone().oneshot(request).await.unwrap();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
                    assert_eq!(status, StatusCode::OK, "{:?}", body.unwrap());
                    served += 1;
                }
                served
            })
        })
        .collect();
    let code = scene.root.path().join("shop@1.0.0/index.ts");
    for round in 0..200 {
        let text = format!("code-{round}");
        fs::write(code.with_extension("new"), &text).unwrap();
        fs::rename(code.with_extension("new"), &code).unwrap();
        let recycle = scene.send("POST", RECYCLE, "").await.unwrap();
        assert_eq!(recycle.0, StatusCode::OK);
        // After the answer of the recycle, nobody sees the old code.
        let now = scene.send("GET", "/shop/now", "").await.unwrap();
        assert_eq!(now, (StatusCode::OK, format!("1.0.0 one {text} ")));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    for visitor in visitors {
        assert!(visitor.await.unwrap() > 0);
    }
    assert_eq!(scene.state.pool.get_metrics().worker_queue_queued, 0);
}
