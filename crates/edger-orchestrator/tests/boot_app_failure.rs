//! EDG-105: an app that fails while EdgeR starts does not take EdgeR down.
//!
//! The in-process tests call the two functions the `edger` binary calls at
//! boot (`load_manifests_at_boot` and `release_and_prewarm_at_boot`) with a
//! fake process backend. The `binary_*` tests start the real `edger` binary;
//! the ones that need `deno` are `#[ignore]`d and never skip:
//!
//! `EDGER_DENO_BIN=... cargo test -p edger-orchestrator --test boot_app_failure -- --ignored`

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use bytes::Bytes;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::deploy::{release_and_prewarm_at_boot, BOOT_APPS_BUDGET};
use edger_orchestrator::manifest_loader::load_manifests_at_boot;
use edger_orchestrator::observability::{OperationalEvent, OperationalEventQuery};
use edger_orchestrator::ReservedHosts;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_roots, rescan_workers_and_prewarm_with_events, ControlAuth,
    ManifestIndex, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool, WorkerState};
use http::{Request, StatusCode};
use tower::ServiceExt;

const ROOT_KEY: &str = "boot-failure-root";

/// Fake process backend: `index.ts` decides whether the process starts. It is
/// read at each start, so a test can repair an app.
#[derive(Default)]
struct FakeFactory {
    /// `name@version` of every attempted start, in order.
    starts: Arc<Mutex<Vec<String>>>,
}

struct FakeIsolate {
    key: String,
    entry: PathBuf,
    starts: Arc<Mutex<Vec<String>>>,
}

impl IsolateFactory for FakeFactory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(FakeIsolate {
            key: format!("{}@{}", worker.name, worker.version),
            entry: worker.dir.join("index.ts"),
            starts: Arc::clone(&self.starts),
        })
    }
}

#[async_trait]
impl Isolate for FakeIsolate {
    async fn prepare(&mut self, _config: &WorkerConfig) -> Result<(), IsolationError> {
        self.starts.lock().unwrap().push(self.key.clone());
        match fs::read_to_string(&self.entry).unwrap().as_str() {
            "throw" => Err(IsolationError::new("UDS_WORKER_FAILED", "boom")),
            "hang" => std::future::pending().await,
            _ => Ok(()),
        }
    }

    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: 200,
            headers: vec![],
            body: Some(Bytes::from(self.key.clone())),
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
        unreachable!("no static app in these tests")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no wasm app in these tests")
    }
}

/// `<root>/<name>@<version>` with a process app; `extra` is appended to the
/// manifest.
fn write_app(root: &Path, name: &str, version: &str, entry: &str, extra: &str) -> PathBuf {
    let dir = root.join(format!("{name}@{version}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!(
            "name: {name}\nversion: {version}\nentrypoint: index.ts\nkind: fetch\nttl: 60s\n{extra}"
        ),
    )
    .unwrap();
    fs::write(dir.join("index.ts"), entry).unwrap();
    dir
}

const FLOOR: &str = "minProcesses: 1\n";
const BAD_RELEASE: &str = "minProcesses: 1\nrelease: echo ran >> attempts; exit 3\n";

struct Boot {
    state: OrchestratorState,
    app: axum::Router,
    starts: Arc<Mutex<Vec<String>>>,
}

impl Boot {
    fn starts(&self) -> Vec<String> {
        self.starts.lock().unwrap().clone()
    }

    /// `name@version` of every process that is up.
    fn live(&self) -> BTreeSet<String> {
        self.state
            .pool
            .worker_stats()
            .into_iter()
            .filter(|worker| worker.state == WorkerState::Idle)
            .map(|worker| format!("{}@{}", worker.name, worker.version))
            .collect()
    }

    fn events(&self, kind: &str) -> Vec<OperationalEvent> {
        self.state
            .server
            .operational_events()
            .query(OperationalEventQuery::default())
            .events
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        let response = self
            .app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }
}

/// The boot of `bin/edger.rs`, from the index load to the prewarm.
async fn boot_index(index: ManifestIndex) -> Boot {
    let factory = FakeFactory::default();
    let starts = Arc::clone(&factory.starts);
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(factory));
    let live = index.clone();
    pool.set_enabled_predicate(move |worker| live.is_worker_enabled(&worker.name, &worker.version));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    release_and_prewarm_at_boot(&index, &pool, &server.operational_events(), Duration::ZERO).await;
    let state = OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    };
    Boot {
        app: build_pipeline(state.clone()),
        state,
        starts,
    }
}

async fn boot(root: &Path) -> Boot {
    boot_index(
        load_manifests_at_boot(&[], None, &[root.to_path_buf()], ReservedHosts::default()).unwrap(),
    )
    .await
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| item.to_string()).collect()
}

// [A1] [boundary] The broken app first, in the middle, last, everywhere and
// nowhere: every app is attempted exactly once and the healthy ones are up.
#[tokio::test]
async fn a_failed_prewarm_stays_in_its_app() {
    let cases: [&[&str]; 6] = [&["a"], &["b"], &["c"], &["a", "c"], &["a", "b", "c"], &[]];
    for broken in cases {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            let entry = if broken.contains(&name) {
                "throw"
            } else {
                "ok"
            };
            write_app(root.path(), name, "1.0.0", entry, FLOOR);
        }
        let boot = boot(root.path()).await;

        assert_eq!(
            boot.starts(),
            ["a@1.0.0", "b@1.0.0", "c@1.0.0"],
            "{broken:?}"
        );
        for name in ["a", "b", "c"] {
            let is_broken = broken.contains(&name);
            let key = format!("{name}@1.0.0");
            assert_eq!(boot.live().contains(&key), !is_broken, "{broken:?} {name}");
            assert!(boot.state.index.is_worker_enabled(name, "1.0.0"), "{name}");
        }
        let mut reported = boot.events("worker.prewarm");
        reported.reverse();
        assert_eq!(
            reported
                .iter()
                .map(|event| event.worker.as_deref().unwrap())
                .collect::<Vec<_>>(),
            broken,
        );
        for event in reported {
            assert_eq!(serde_json::to_value(event.level).unwrap(), "warn");
            assert_eq!(event.version.as_deref(), Some("1.0.0"));
            assert_eq!(event.outcome.as_deref(), Some("failed"));
            assert_eq!(event.code.as_deref(), Some("WORKER_PREWARM_FAILED"));
        }
    }
}

#[tokio::test]
async fn a_boot_without_apps_is_quiet() {
    let root = tempfile::tempdir().unwrap();
    let boot = boot(root.path()).await;
    assert!(boot.starts().is_empty());
    assert!(boot.events("worker.prewarm").is_empty());
}

// [A1] [lifetime] The floor does not retry by itself; a request does, through
// the ordinary path, and it works once the app is repaired. With a floor of
// two, the process that was never started does not block that request.
#[tokio::test]
async fn the_next_request_tries_a_failed_app_again() {
    for floor in ["minProcesses: 1\n", "minProcesses: 2\nmaxProcesses: 2\n"] {
        let root = tempfile::tempdir().unwrap();
        let dir = write_app(root.path(), "a", "1.0.0", "throw", floor);
        let boot = boot(root.path()).await;
        assert_eq!(boot.starts().len(), 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(boot.starts().len(), 1, "the floor retried by itself");

        let (status, body) = boot.get("/a/").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.contains("WORKER_ERROR"), "{body}");
        assert_eq!(boot.starts().len(), 2);

        fs::write(dir.join("index.ts"), "ok").unwrap();
        let (status, body) = boot.get("/a/").await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, "a@1.0.0"),
            "{floor}"
        );
    }
}

// [A6] A start that never ends holds the boot for the worker `timeout` per
// floor process, not longer, and the others are still prewarmed.
#[tokio::test(start_paused = true)]
async fn a_start_that_hangs_holds_the_boot_for_its_own_timeout() {
    let root = tempfile::tempdir().unwrap();
    for (name, extra) in [
        ("a", "timeout: 4s\nminProcesses: 1\n"),
        ("b", "timeout: 4s\nminProcesses: 2\nmaxProcesses: 2\n"),
        // The warmup adds its own budget, never more than the `timeout`.
        (
            "b1",
            "timeout: 4s\nminProcesses: 1\nwarmup: {path: /, timeout: 3s}\n",
        ),
        (
            "b2",
            "timeout: 4s\nminProcesses: 1\nwarmup: {path: /, timeout: 9s}\n",
        ),
    ] {
        write_app(root.path(), name, "1.0.0", "hang", extra);
    }
    write_app(root.path(), "c", "1.0.0", "ok", FLOOR);
    let started = tokio::time::Instant::now();
    let boot = tokio::time::timeout(Duration::from_secs(3600), boot(root.path()))
        .await
        .expect("the boot waited without a limit");
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(27)..Duration::from_secs(28)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(boot.live(), set(&["c@1.0.0"]));
}

// [A2] [identity] [shared] The version whose release failed is off in memory
// only; the other version of the same app and the other apps go on.
#[tokio::test]
async fn a_failed_release_takes_only_its_version_out() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "app", "1.0.0", "ok", FLOOR);
    let failed = write_app(root.path(), "app", "2.0.0", "ok", BAD_RELEASE);
    let released = write_app(
        root.path(),
        "other",
        "1.0.0",
        "ok",
        "minProcesses: 1\nrelease: 'true'\n",
    );
    // The operator promoted the version that fails.
    let pointer = {
        let boot = boot(root.path()).await;
        let response = boot
            .app
            .clone()
            .oneshot(
                Request::post("/api/admin/workers/app/promote?version=2.0.0")
                    .header("authorization", format!("Bearer {ROOT_KEY}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"version":"2.0.0"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // The promote rewrote no marker of its own here; clear the retention
        // and toggle state so the next boot starts from the pointer only.
        let _ = fs::remove_file(failed.join(".edger-enabled"));
        fs::read_dir(root.path().join(".edger-defaults"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    };
    let pointer_before = fs::read(&pointer).unwrap();
    fs::remove_file(released.join(".edger-release")).unwrap();
    fs::remove_file(failed.join("attempts")).unwrap();

    for attempt in 1..=2 {
        let boot = boot(root.path()).await;
        // Tried once per boot: the previous boot left nothing that stops it.
        assert_eq!(
            fs::read_to_string(failed.join("attempts")).unwrap(),
            "ran\n".repeat(attempt)
        );
        assert!(!failed.join(".edger-release").exists());
        assert!(!failed.join(".edger-enabled").exists());
        assert_eq!(fs::read(&pointer).unwrap(), pointer_before);
        assert!(released.join(".edger-release").exists());

        assert_eq!(boot.starts(), ["app@1.0.0", "other@1.0.0"]);
        assert_eq!(boot.live(), set(&["app@1.0.0", "other@1.0.0"]));
        assert_eq!(boot.get("/app@2.0.0/").await.0, StatusCode::NOT_FOUND);
        // The rule for an unavailable default: the highest enabled semver.
        assert_eq!(
            boot.get("/app/").await,
            (StatusCode::OK, "app@1.0.0".into())
        );
        assert_eq!(
            boot.get("/other/").await,
            (StatusCode::OK, "other@1.0.0".into())
        );
        let events = boot.events("release.failed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].worker.as_deref(), Some("app"));
        assert_eq!(events[0].version.as_deref(), Some("2.0.0"));
        assert_eq!(events[0].code.as_deref(), Some("RELEASE_FAILED"));

        // The mutation slot is free, and a rescan (which reapplies the
        // pointer) neither serves nor warms the version again.
        rescan_workers_and_prewarm_with_events(
            &boot.state.index,
            &boot.state.pool,
            &boot.state.server.operational_events(),
            false,
        )
        .await
        .unwrap();
        assert!(!boot.state.index.is_worker_enabled("app", "2.0.0"));
        assert_eq!(boot.get("/app/").await.1, "app@1.0.0");
        assert_eq!(
            fs::read_to_string(failed.join("attempts")).unwrap(),
            "ran\n".repeat(attempt)
        );
        let toggled = boot
            .app
            .clone()
            .oneshot(
                Request::post("/api/admin/workers/app/disable?version=2.0.0")
                    .header("authorization", format!("Bearer {ROOT_KEY}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(toggled.status(), StatusCode::OK, "slot still held");
        let _ = fs::remove_file(failed.join(".edger-enabled"));
        fs::write(&pointer, &pointer_before).unwrap();
    }

    // The migration works again: the promoted version is back.
    fs::write(
        failed.join("manifest.yaml"),
        fs::read_to_string(failed.join("manifest.yaml"))
            .unwrap()
            .replace("exit 3", "exit 0"),
    )
    .unwrap();
    let boot = boot(root.path()).await;
    assert!(failed.join(".edger-release").exists());
    assert_eq!(boot.get("/app/").await.1, "app@2.0.0");
}

// [A2] [boundary] No other version to fall back to: not found, not served.
#[tokio::test]
async fn an_app_whose_only_version_failed_its_release_is_not_served() {
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "app", "1.0.0", "ok", BAD_RELEASE);
    write_app(root.path(), "other", "1.0.0", "ok", FLOOR);
    let boot = boot(root.path()).await;
    assert_eq!(boot.get("/app/").await.0, StatusCode::NOT_FOUND);
    assert_eq!(boot.get("/other/").await.0, StatusCode::OK);
    assert_eq!(boot.starts(), ["other@1.0.0"]);
}

// [A2] The active cPanel turned the bundled one off at load; when its release
// fails, the bundled one is what the core floor brings back.
#[tokio::test]
async fn a_core_overlay_that_fails_its_release_gives_way_to_the_bundled_version() {
    let root = tempfile::tempdir().unwrap();
    let (core, overlay) = (root.path().join("core"), root.path().join("overlay"));
    write_app(&core, "cpanel", "1.0.0", "ok", FLOOR);
    let failed = write_app(&overlay, "cpanel", "2.0.0", "ok", BAD_RELEASE);
    let index =
        load_manifests_at_boot(&[core], Some(&overlay), &[], ReservedHosts::default()).unwrap();
    assert_eq!(
        index.resolve_default_version("cpanel").as_deref(),
        Some("2.0.0")
    );
    let boot = boot_index(index).await;
    assert!(!boot.state.index.is_worker_enabled("cpanel", "2.0.0"));
    assert_eq!(boot.live(), set(&["cpanel@1.0.0"]));
    assert!(!failed.join(".edger-enabled").exists());
}

// [F2] A core app does not go back to a version whose release never ran while
// there is one that needs none; without such a version, not to the one that
// just failed.
#[tokio::test]
async fn a_core_app_goes_back_to_a_released_version_first() {
    const PENDING: &str = "minProcesses: 1\nrelease: 'true'\n";
    for (bundled, expected) in [(true, "1.0.0"), (false, "2.0.0")] {
        let root = tempfile::tempdir().unwrap();
        let (core, overlay) = (root.path().join("core"), root.path().join("overlay"));
        fs::create_dir(&core).unwrap();
        if bundled {
            write_app(&core, "cpanel", "1.0.0", "ok", FLOOR);
        }
        write_app(&overlay, "cpanel", "2.0.0", "ok", PENDING);
        write_app(&overlay, "cpanel", "3.0.0", "ok", BAD_RELEASE);
        let index =
            load_manifests_at_boot(&[core], Some(&overlay), &[], ReservedHosts::default()).unwrap();
        let boot = boot_index(index).await;
        assert_eq!(
            boot.live(),
            set(&[&format!("cpanel@{expected}")]),
            "bundled: {bundled}"
        );
        assert!(!boot.state.index.is_worker_enabled("cpanel", "3.0.0"));
    }

    // Two failures in the same boot, the operator having turned 1.0.0 off:
    // the second one does not bring the first back.
    let root = tempfile::tempdir().unwrap();
    let (core, overlay) = (root.path().join("core"), root.path().join("overlay"));
    write_app(&core, "webide", "1.0.0", "ok", FLOOR);
    for version in ["2.0.0", "3.0.0"] {
        write_app(&overlay, "webide", version, "ok", BAD_RELEASE);
    }
    let index =
        load_manifests_at_boot(&[core], Some(&overlay), &[], ReservedHosts::default()).unwrap();
    index
        .set_worker_enabled("webide", Some("1.0.0"), false)
        .unwrap();
    let boot = boot_index(index).await;
    assert_eq!(boot.live(), set(&["webide@1.0.0"]));
    for version in ["2.0.0", "3.0.0"] {
        assert!(!boot.state.index.is_worker_enabled("webide", version));
    }
}

const HUNG_RELEASE: &str = "minProcesses: 1\nrelease: echo $$ >> pid; exec sleep 1000\n";

/// The command is gone (or is a zombie that nobody has collected yet).
#[cfg(target_os = "linux")]
fn is_dead(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z'))
    })
}

// [F1] [boundary] [shared] [identity] Three hung releases: 120 s each, and the
// third finds the budget spent exactly at the end of the second. It does not
// start, its version is off like the other two, and the healthy apps answer.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn hung_releases_take_no_more_than_the_boot_budget() {
    let root = tempfile::tempdir().unwrap();
    let a = write_app(root.path(), "a", "1.0.0", "ok", HUNG_RELEASE);
    let b = write_app(root.path(), "b", "1.0.0", "ok", HUNG_RELEASE);
    write_app(root.path(), "c", "1.0.0", "ok", FLOOR);
    let c = write_app(root.path(), "c", "2.0.0", "ok", HUNG_RELEASE);
    // Already released: it needs no time and stays in service.
    let d = write_app(root.path(), "d", "1.0.0", "ok", HUNG_RELEASE);
    fs::write(d.join(".edger-release"), "released\n").unwrap();

    let started = tokio::time::Instant::now();
    // The commands are real processes: a blocking task holds the paused clock
    // until each one is running.
    let until_running = async {
        for (dir, start) in [(a.clone(), 0), (b.clone(), 120_001)] {
            tokio::time::sleep_until(started + Duration::from_millis(start)).await;
            tokio::task::spawn_blocking(move || {
                let limit = std::time::Instant::now() + Duration::from_secs(10);
                while !fs::read_to_string(dir.join("pid")).is_ok_and(|pid| pid.ends_with('\n')) {
                    assert!(std::time::Instant::now() < limit, "{dir:?} did not start");
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .await
            .unwrap();
        }
    };
    let ((boot, waited), ()) = tokio::join!(
        async { (boot(root.path()).await, started.elapsed()) },
        until_running
    );
    assert!(
        (Duration::from_secs(240)..Duration::from_secs(241)).contains(&waited),
        "{waited:?}"
    );
    assert!(!c.join("pid").exists(), "started without time left");
    let mut failed = boot.events("release.failed");
    failed.reverse();
    assert_eq!(
        failed
            .iter()
            .map(|event| (event.worker.as_deref(), event.code.as_deref()))
            .collect::<Vec<_>>(),
        ["a", "b", "c"].map(|name| (Some(name), Some("RELEASE_TIMEOUT")))
    );
    assert!(boot
        .events("release.started")
        .iter()
        .all(|event| event.worker.as_deref() != Some("c")));
    assert!(!boot.state.index.is_worker_enabled("c", "2.0.0"));
    assert!(!c.join(".edger-enabled").exists());
    assert_eq!(boot.get("/a/").await.0, StatusCode::NOT_FOUND);
    assert_eq!(boot.get("/c@2.0.0/").await.0, StatusCode::NOT_FOUND);
    assert_eq!(boot.get("/c/").await.1, "c@1.0.0");
    assert_eq!(boot.get("/d/").await.1, "d@1.0.0");
    // The slot of the version that did not start is free.
    let disabled = boot
        .app
        .clone()
        .oneshot(
            Request::post("/api/admin/workers/c/disable?version=2.0.0")
                .header("authorization", format!("Bearer {ROOT_KEY}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);

    tokio::time::resume();
    for dir in [a, b] {
        let pid = fs::read_to_string(dir.join("pid")).unwrap();
        let limit = std::time::Instant::now() + Duration::from_secs(5);
        while !is_dead(pid.trim()) {
            assert!(std::time::Instant::now() < limit, "{pid} still runs");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

// [F1] A release that needs 100 s at boot is within the limit.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_release_of_100_seconds_completes_at_boot() {
    let root = tempfile::tempdir().unwrap();
    let dir = write_app(
        root.path(),
        "a",
        "1.0.0",
        "ok",
        "minProcesses: 1\nrelease: until [ -e go ] || [ ! -e manifest.yaml ]; do sleep 0.01; done\n",
    );
    let started = tokio::time::Instant::now();
    let finish = async {
        tokio::time::sleep(Duration::from_secs(100)).await;
        // The command is a real process: let it end in real time.
        tokio::time::resume();
        fs::write(dir.join("go"), "").unwrap();
    };
    let (boot, ()) = tokio::join!(boot(root.path()), finish);
    assert!(started.elapsed() >= Duration::from_secs(100));
    assert!(dir.join(".edger-release").exists());
    assert_eq!(
        boot.get("/a/").await,
        (StatusCode::OK, "a@1.0.0".to_string())
    );
}

// [F1] [boundary] [lifetime] Many hung starts, with and without warmup: the
// boot leaves at the budget, the rest goes on one version at a time, and the
// shutdown ends the queue.
#[tokio::test(start_paused = true)]
async fn prewarms_past_the_boot_budget_go_on_one_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    // 35 s each, so the budget ends in the middle of the seventh.
    for number in 0..10 {
        let extra = if number % 2 == 0 {
            "timeout: 35s\nminProcesses: 1\n"
        } else {
            "timeout: 20s\nminProcesses: 1\nwarmup: {path: /, timeout: 15s}\n"
        };
        write_app(root.path(), &format!("a{number}"), "1.0.0", "hang", extra);
    }
    write_app(root.path(), "b", "1.0.0", "ok", FLOOR);
    let gone = write_app(root.path(), "a8", "1.0.0", "hang", FLOOR);
    let started = tokio::time::Instant::now();
    let boot = boot(root.path()).await;
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(240)..Duration::from_secs(241)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(boot.starts().len(), 7);
    assert_eq!(boot.get("/health").await.0, StatusCode::OK);

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(boot.starts().len(), 8);
    // Turned off while it waits for its turn: skipped.
    boot.state
        .index
        .set_worker_enabled("a8", Some("1.0.0"), false)
        .unwrap();
    assert!(gone.exists());
    tokio::time::sleep(Duration::from_secs(35)).await;
    assert_eq!(boot.starts().last().unwrap(), "a9@1.0.0");
    assert_eq!(boot.starts().len(), 9);

    let _ = boot.state.server.shutdown_pool();
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(boot.starts().len(), 9, "started after the shutdown");
}

// [F1] The kubelet gives the boot more time than the apps can take from it.
#[test]
fn the_startup_probe_allows_more_than_the_boot_budget() {
    let values = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../charts/edger/values.yaml"),
    )
    .unwrap();
    let values: serde_json::Value = serde_saphyr::from_str(&values).unwrap();
    let probe = &values["probes"]["startup"];
    let allowed =
        probe["periodSeconds"].as_u64().unwrap() * probe["failureThreshold"].as_u64().unwrap();
    assert!(
        Duration::from_secs(allowed) > BOOT_APPS_BUDGET,
        "startupProbe allows {allowed} s"
    );
}

thread_local! {
    static CAPTURED: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `work` and returns what `tracing` wrote on this thread meanwhile. One
/// subscriber for the whole test binary: one per test would race with the
/// other tests on the interest `tracing` caches for each call site.
async fn logged<T>(work: impl std::future::Future<Output = T>) -> (T, String) {
    struct ToThread;
    impl std::io::Write for ToThread {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            CAPTURED.with_borrow_mut(|log| log.extend_from_slice(bytes));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static SUBSCRIBER: std::sync::Once = std::sync::Once::new();
    SUBSCRIBER.call_once(|| {
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(|| ToThread)
            .init();
    });
    CAPTURED.take();
    let output = work.await;
    (output, String::from_utf8(CAPTURED.take()).unwrap())
}

// [D1] What the release command printed is in the log of a boot, and only in
// the HTTP answer of a rescan.
#[tokio::test]
async fn the_text_of_a_failed_release_is_logged_at_boot_only() {
    const LOUD: &str = "release: echo release-said-this >&2; exit 3\n";
    let root = tempfile::tempdir().unwrap();
    let empty = boot(root.path()).await;
    write_app(root.path(), "a", "1.0.0", "ok", LOUD);

    let (response, text) = logged(
        empty.app.clone().oneshot(
            Request::post("/api/admin/workers/rescan")
                .header("authorization", format!("Bearer {ROOT_KEY}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"dryRun":false}"#))
                .unwrap(),
        ),
    )
    .await;
    let body = axum::body::to_bytes(response.unwrap().into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("release-said-this"));
    assert!(text.contains("release command failed"), "{text}");
    assert!(text.contains("RELEASE_FAILED"), "{text}");
    assert!(!text.contains("release-said-this"), "{text}");

    let (_, text) = logged(boot(root.path())).await;
    assert!(text.contains("release-said-this"), "{text}");
}

// [F3] The warning of a host conflict names the host and both apps.
#[tokio::test]
async fn a_host_conflict_at_boot_names_both_apps() {
    let root = tempfile::tempdir().unwrap();
    write_app(
        root.path(),
        "owner",
        "1.0.0",
        "ok",
        "hosts: [x.example.com]\n",
    );
    write_app(
        root.path(),
        "refused",
        "2.0.0",
        "ok",
        "hosts: [free.example.com, x.example.com]\n",
    );
    let (boot, text) = logged(boot(root.path())).await;
    let line = text
        .lines()
        .find(|line| line.contains("left out of this boot"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(
        line.contains("x.example.com belongs to owner, refused to refused@2.0.0"),
        "{line}"
    );
    assert_eq!(boot.state.index.host_owner("free.example.com"), None);
}

// [A3] The rescan warms every app and still answers the first error.
#[tokio::test]
async fn a_rescan_attempts_every_app_and_still_answers_an_error() {
    let root = tempfile::tempdir().unwrap();
    let boot = boot(root.path()).await;
    write_app(root.path(), "a", "1.0.0", "ok", BAD_RELEASE);
    write_app(root.path(), "b", "1.0.0", "throw", FLOOR);
    let last = write_app(
        root.path(),
        "c",
        "1.0.0",
        "ok",
        "minProcesses: 1\nrelease: 'true'\n",
    );
    let response = boot
        .app
        .clone()
        .oneshot(
            Request::post("/api/admin/workers/rescan")
                .header("authorization", format!("Bearer {ROOT_KEY}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"dryRun":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("RELEASE_FAILED"), "{body}");
    assert!(body.contains("b@1.0.0 [WORKER_PREWARM_FAILED]"), "{body}");
    assert!(last.join(".edger-release").exists());
    assert_eq!(boot.starts(), ["b@1.0.0", "c@1.0.0"]);
    assert_eq!(boot.live(), set(&["c@1.0.0"]));
}

// [A5] Each way one directory can fail to load leaves only that directory
// out at boot; the strict loader keeps refusing the whole set.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_loaded_is_left_out_of_the_boot() {
    use std::os::unix::fs::symlink;
    type Break = fn(&Path);
    let break_it: [(&str, Break); 5] = [
        ("PARSE_ERROR", |dir| {
            fs::write(dir.join("manifest.yaml"), "name: [").unwrap()
        }),
        ("MANIFEST_IO", |dir| {
            fs::write(dir.join("manifest.yaml"), [0xff, 0xfe]).unwrap()
        }),
        // Unreadable for any user, root included: a directory in its place.
        ("DEPLOY_IO", |dir| {
            fs::create_dir(dir.join(".edger-enabled")).unwrap()
        }),
        ("COLLISION", |dir| {
            fs::write(
                dir.join("manifest.yaml"),
                "name: a\nversion: 1.0.0\nentrypoint: index.ts\n",
            )
            .unwrap()
        }),
        ("COLLISION", |dir| {
            fs::write(
                dir.join("manifest.yaml"),
                "name: b\nversion: 1.0.0\nentrypoint: index.ts\nhosts: [a.example.com]\n",
            )
            .unwrap()
        }),
    ];
    for (code, break_it) in break_it {
        let root = tempfile::tempdir().unwrap();
        let first = write_app(root.path(), "a", "1.0.0", "ok", "hosts: [a.example.com]\n");
        break_it(&write_app(root.path(), "b", "1.0.0", "ok", ""));
        write_app(root.path(), "c", "1.0.0", "ok", "");
        let roots = [root.path().to_path_buf()];

        let strict = load_manifests_from_roots(&[], None, &roots).unwrap_err();
        assert_eq!(strict.code, code, "{strict}");
        let index = load_manifests_at_boot(&[], None, &roots, ReservedHosts::default()).unwrap();
        assert_eq!(
            index
                .worker_refs()
                .iter()
                .map(|worker| worker.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "c"],
            "{code}"
        );
        assert_eq!(index.resolve_worker("a", None).unwrap().dir, first);
        assert_eq!(index.host_owner("a.example.com").as_deref(), Some("a"));
    }

    // Not the failure of one app: the boot still stops.
    let root = tempfile::tempdir().unwrap();
    write_app(root.path(), "a", "1.0.0", "ok", "");
    let missing = root.path().join("missing");
    let error =
        load_manifests_at_boot(&[], None, &[missing], ReservedHosts::default()).unwrap_err();
    assert_eq!(error.code, "MANIFEST_IO");
    let routing = root.path().join(".edger-routing");
    fs::create_dir(&routing).unwrap();
    symlink("/dev/null", routing.join("61.json")).unwrap();
    let error = load_manifests_at_boot(
        &[],
        None,
        &[root.path().to_path_buf()],
        ReservedHosts::default(),
    )
    .unwrap_err();
    assert_eq!(error.code, "VALIDATION_ERROR");
}

// [A5] [hostile] The manifest of an app on disk has a name the next index load
// refuses (a files upload no longer writes one, EDG-107). Only that app is left
// out, and it does not take the place of the app whose `name@version` it
// copied, although its directory comes first in path order.
#[tokio::test]
async fn an_edited_manifest_with_a_refused_identity_leaves_out_only_its_app() {
    // The first install of an app uses `<name>`, the next ones
    // `<name>@<version>`.
    for (name, code, victim_dir) in [
        ("cpanel", "CORE_NAME_RESERVED", "victim@1.0.0"),
        ("webide", "CORE_NAME_RESERVED", "victim@1.0.0"),
        ("'  '", "VALIDATION_ERROR", "victim@1.0.0"),
        ("victim", "COLLISION", "victim@1.0.0"),
        ("victim", "COLLISION", "victim"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let edited = write_app(root.path(), "aaa", "1.0.0", "ok", FLOOR);
        let victim = root.path().join(victim_dir);
        fs::rename(
            write_app(root.path(), "victim", "1.0.0", "ok", FLOOR),
            &victim,
        )
        .unwrap();
        fs::write(
            edited.join("manifest.yaml"),
            format!("name: {name}\nversion: 1.0.0\nentrypoint: index.ts\nkind: fetch\n"),
        )
        .unwrap();

        let roots = [root.path().to_path_buf()];
        let strict = load_manifests_from_roots(&[], None, &roots).unwrap_err();
        assert_eq!(strict.code, code, "{strict}");
        let next = boot(root.path()).await;
        assert_eq!(next.starts(), ["victim@1.0.0"], "{name}");
        let served = next.state.index.resolve_worker("victim", None).unwrap();
        assert_eq!(served.dir, victim, "{name}");
        assert_eq!(next.state.index.worker_refs().len(), 1, "{name}");
        assert_eq!(next.get("/victim/").await.0, StatusCode::OK);
        assert_eq!(next.get("/aaa/").await.0, StatusCode::NOT_FOUND);
    }
}

/// (EDG-108) After the signal the boot stays where it is until the process
/// exits: no release, no prewarm and no serving. The signal is for good, so
/// this runs in a process of its own.
#[tokio::test]
async fn a_boot_that_got_the_signal_goes_no_further() {
    const CHILD: &str = "EDGER_TEST_STOPPED_BOOT";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_boot_that_got_the_signal_goes_no_further"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    assert!(edger_orchestrator::deploy::stop_boot());
    let wait = Duration::from_secs(1);
    let releases = tempfile::tempdir().unwrap();
    let app = write_app(releases.path(), "a", "1.0.0", "", "release: touch ran\n");
    let held = tokio::time::timeout(wait, boot(releases.path())).await;
    assert!(held.is_err(), "the boot went past the release");
    assert!(!app.join("ran").exists());

    let floored = tempfile::tempdir().unwrap();
    write_app(floored.path(), "a", "1.0.0", "", FLOOR);
    let held = tokio::time::timeout(wait, boot(floored.path())).await;
    assert!(held.is_err(), "the boot went past the prewarm");

    let serving = edger_orchestrator::deploy::finish_boot();
    assert!(tokio::time::timeout(wait, serving).await.is_err());
    let ended = edger_orchestrator::deploy::boot_release_ended();
    tokio::time::timeout(wait, ended)
        .await
        .expect("no release in progress to wait for");
}

#[cfg(target_os = "linux")]
mod binary {
    use super::clean_env::CleanEnv;
    use super::edger_port::{self, Port};
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    struct Edger {
        child: Child,
        port: u16,
        log: PathBuf,
        _held: Port,
        _state: tempfile::TempDir,
    }

    impl Drop for Edger {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Edger {
        /// Starts the binary on `workers` and waits until it answers.
        fn start(workers: &Path, deno: &str) -> Self {
            let limit = Duration::from_secs(60);
            let deadline = Instant::now() + limit;
            let edger = edger_port::start(
                &mut Port::free(),
                limit,
                |port| Self::spawn_on(port, workers, deno),
                |edger| Some(edger.child.try_wait().unwrap()?.to_string()),
                Self::log,
            );
            while edger.try_get("/health").is_none() {
                assert!(Instant::now() < deadline, "no answer:\n{}", edger.log());
                std::thread::sleep(Duration::from_millis(50));
            }
            edger
        }

        /// Starts the binary on `workers` without waiting for the boot.
        fn spawn(workers: &Path, deno: &str) -> Self {
            Self::spawn_on(&Port::free(), workers, deno)
        }

        fn spawn_on(held: &Port, workers: &Path, deno: &str) -> Self {
            let state = tempfile::tempdir().unwrap();
            let core = state.path().join("core");
            fs::create_dir(&core).unwrap();
            let log = state.path().join("edger.log");
            let output = fs::File::create(&log).unwrap();
            let port = held.number();
            let child = Command::new(env!("CARGO_BIN_EXE_edger"))
                .clean_env()
                .env("PATH", std::env::var("PATH").unwrap())
                .env("HOME", state.path())
                .env("TMPDIR", state.path())
                .env("NO_COLOR", "1")
                .env("ROOT_API_KEY", ROOT_KEY)
                .env("EDGER_BIND", "127.0.0.1")
                .env("PORT", port.to_string())
                .env("RUNTIME_WORKER_DIRS", workers)
                .env("EDGER_CORE_WORKER_DIR", &core)
                .env("EDGER_CORE_WORKER_OVERLAY_DIR", state.path().join("ov"))
                .env("EDGER_API_KEYS_DB", state.path().join("keys.db"))
                .env("EDGER_DENO_BIN", deno)
                .current_dir(state.path())
                .stdin(Stdio::null())
                .stdout(output.try_clone().unwrap())
                .stderr(output)
                .spawn()
                .unwrap();
            Self {
                child,
                port,
                log,
                _held: held.clone(),
                _state: state,
            }
        }

        /// Waits for a file the boot writes, while it is still booting.
        fn wait_for(&mut self, file: &Path) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !file.exists() {
                assert!(self.child.try_wait().unwrap().is_none(), "{}", self.log());
                assert!(Instant::now() < deadline, "no {file:?}:\n{}", self.log());
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(self.try_get("/health").is_none(), "still booting");
        }

        /// Sends the signal and returns the exit code and the time it took.
        fn signal(&mut self, signal: &str) -> (Option<i32>, Duration) {
            let sent = Instant::now();
            let kill = Command::new("kill")
                .args([signal, &self.child.id().to_string()])
                .status()
                .unwrap();
            assert!(kill.success());
            while sent.elapsed() < Duration::from_secs(60) {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return (status.code(), sent.elapsed());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("edger did not exit:\n{}", self.log());
        }

        fn log(&self) -> String {
            fs::read_to_string(&self.log).unwrap()
        }

        fn try_get(&self, path: &str) -> Option<(u16, String)> {
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
            let mut stream = TcpStream::connect(address).ok()?;
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\naccept-encoding: identity\r\nconnection: close\r\n\r\n"
            )
            .ok()?;
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).ok()?;
            let text = String::from_utf8_lossy(&raw).into_owned();
            let status = text.split(' ').nth(1)?.parse().ok()?;
            Some((status, text))
        }

        fn get(&self, path: &str) -> (u16, String) {
            self.try_get(path)
                .unwrap_or_else(|| panic!("no answer for {path}:\n{}", self.log()))
        }

        /// Command lines of the direct children that are not zombies.
        fn children(&self) -> Vec<String> {
            let mut found = Vec::new();
            for task in fs::read_dir(format!("/proc/{}/task", self.child.id())).unwrap() {
                let Ok(list) = fs::read_to_string(task.unwrap().path().join("children")) else {
                    continue;
                };
                for pid in list.split_whitespace() {
                    let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                    if !command.is_empty() {
                        found.push(String::from_utf8_lossy(&command).replace('\0', " "));
                    }
                }
            }
            found
        }
    }

    fn write_site(root: &Path, name: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.yaml"),
            format!("name: {name}\nversion: 1.0.0\nkind: spa\nentrypoint: index.html\n"),
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            "<!doctype html><html><head></head><body>site-ok</body></html>",
        )
        .unwrap();
    }

    // [A1] [A2] [A5] [hostile] One app for each failure, no `deno` needed: the
    // process backend cannot start, so the prewarm fails for that reason.
    #[test]
    fn binary_boots_with_one_broken_app_of_each_kind() {
        let root = tempfile::tempdir().unwrap();
        write_app(root.path(), "a-prewarm", "1.0.0", "", FLOOR);
        let release = write_app(
            root.path(),
            "b-release",
            "1.0.0",
            "",
            "release: \"printf 'x\\\\nFORGED line\\\\n' >&2; exit 3\"\n",
        );
        let manifest = write_app(root.path(), "c-manifest", "1.0.0", "", "");
        fs::write(manifest.join("manifest.yaml"), "name: [").unwrap();
        let reserved = write_app(root.path(), "c-reserved", "1.0.0", "", "");
        fs::write(reserved.join("manifest.yaml"), "name: cpanel\n").unwrap();
        write_site(root.path(), "d-site");

        let edger = Edger::start(root.path(), "/nonexistent/deno");
        assert_eq!(edger.get("/health").0, 200);
        let (status, body) = edger.get("/d-site/");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("site-ok"), "{body}");
        assert_eq!(edger.get("/a-prewarm/").0, 500);
        assert_eq!(edger.get("/b-release/").0, 404);
        assert_eq!(edger.get("/c-manifest/").0, 404);
        assert!(!release.join(".edger-release").exists());
        assert!(!release.join(".edger-enabled").exists());

        let log = edger.log();
        for code in [
            "WORKER_PREWARM_FAILED",
            "RELEASE_FAILED",
            "PARSE_ERROR",
            "CORE_NAME_RESERVED",
        ] {
            assert!(
                log.lines()
                    .any(|line| line.contains("WARN") && line.contains(code)),
                "{code} missing:\n{log}"
            );
        }
        assert!(log.contains("FORGED line"), "{log}");
        assert!(
            !log.lines()
                .any(|line| line.trim_start().starts_with("FORGED")),
            "{log}"
        );
    }

    /// A `deno` that records its start and hangs on `bundle`.
    fn hanging_deno(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let deno = root.join("fake-deno");
        let script = r#"#!/bin/sh
case "$1" in
  --version) echo fake; exit 0 ;;
  info) printf '{"roots":[],"modules":[]}'; exit 0 ;;
esac
echo "$$" > ROOT/deno-pid.tmp; mv ROOT/deno-pid.tmp ROOT/deno-pid
exec sleep 300
"#;
        fs::write(&deno, script.replace("ROOT", &root.display().to_string())).unwrap();
        fs::set_permissions(&deno, fs::Permissions::from_mode(0o755)).unwrap();
        deno
    }

    /// (EDG-108) The release in progress ends and is recorded; the release and
    /// the prewarm that come after it never start.
    #[test]
    fn a_signal_at_boot_waits_for_the_release_in_progress_and_starts_nothing_new() {
        let root = tempfile::tempdir().unwrap();
        let deno = hanging_deno(root.path());
        let workers = root.path().join("workers");
        let running = "release: touch started; sleep 3; touch finished\n";
        let first = write_app(&workers, "a", "1.0.0", "", running);
        let next = write_app(&workers, "b", "1.0.0", "", "release: touch started\n");
        let floored = write_app(&workers, "c", "1.0.0", "import './lib.ts';", FLOOR);
        fs::write(floored.join("lib.ts"), "export {};").unwrap();

        let mut edger = Edger::spawn(&workers, deno.to_str().unwrap());
        edger.wait_for(&first.join("started"));
        let (code, took) = edger.signal("-TERM");
        assert_eq!(code, Some(143), "{}", edger.log());
        assert!(took > Duration::from_secs(1), "{took:?}");
        assert!(took < Duration::from_secs(8), "{took:?}");
        assert!(first.join("finished").exists());
        assert!(first.join(".edger-release").exists());
        assert!(!next.join("started").exists());
        assert!(!root.path().join("deno-pid").exists());
    }

    /// (EDG-108) 30 s, below the 45 s the Pod has, and nothing is left behind.
    #[test]
    fn a_signal_at_boot_cuts_a_release_that_does_not_end() {
        let root = tempfile::tempdir().unwrap();
        let hung = "release: echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 300\n";
        let app = write_app(root.path(), "a", "1.0.0", "", hung);
        let mut edger = Edger::spawn(root.path(), "/nonexistent/deno");
        edger.wait_for(&app.join("pid"));
        let (code, took) = edger.signal("-INT");
        assert_eq!(code, Some(130), "{}", edger.log());
        assert!((30..40).contains(&took.as_secs()), "{took:?}");
        assert!(!app.join(".edger-release").exists());
        assert!(is_dead(fs::read_to_string(app.join("pid")).unwrap().trim()));
    }

    /// (EDG-108) With no release in progress there is nothing to wait for: the
    /// bundler is killed and the process exits.
    #[test]
    fn a_signal_at_boot_kills_the_bundler_and_exits_at_once() {
        for (signal, expected) in [("-TERM", 143), ("-INT", 130)] {
            let root = tempfile::tempdir().unwrap();
            let deno = hanging_deno(root.path());
            let workers = root.path().join("workers");
            let app = write_app(&workers, "a", "1.0.0", "import './lib.ts';", FLOOR);
            fs::write(app.join("lib.ts"), "export {};").unwrap();
            let mut edger = Edger::spawn(&workers, deno.to_str().unwrap());
            let pid = root.path().join("deno-pid");
            edger.wait_for(&pid);
            let (code, took) = edger.signal(signal);
            assert_eq!(code, Some(expected), "{}", edger.log());
            assert!(took < Duration::from_secs(5), "{took:?}");
            assert!(is_dead(fs::read_to_string(&pid).unwrap().trim()));
        }
    }

    // [A1] [lifetime] [hostile] The reproduction of the card, with the real
    // Deno: `throw` at the top of the module and `minProcesses: 1`.
    #[test]
    #[ignore = "needs a real deno (EDGER_DENO_BIN)"]
    fn binary_boots_with_a_real_app_that_throws_on_import() {
        let deno = std::env::var("EDGER_DENO_BIN").expect("EDGER_DENO_BIN is required");
        let root = tempfile::tempdir().unwrap();
        let broken = write_app(
            root.path(),
            "a-broken",
            "1.0.0",
            "throw new Error(\"boom\\nFORGED line\");",
            FLOOR,
        );
        let healthy = "Deno.serve(() => new Response('healthy'));";
        write_app(root.path(), "b-healthy", "1.0.0", healthy, FLOOR);
        let edger = Edger::start(root.path(), &deno);

        assert_eq!(edger.get("/health").0, 200);
        let (status, body) = edger.get("/b-healthy/");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("healthy"), "{body}");
        // Time for a retry of the floor, if there were one.
        std::thread::sleep(Duration::from_secs(2));
        let children = edger.children();
        assert_eq!(children.len(), 1, "{children:?}");
        assert!(children[0].contains("b-healthy"), "{children:?}");
        let log = edger.log();
        assert_eq!(
            log.matches("min-processes prewarm failed; the version")
                .count(),
            1,
            "{log}"
        );
        assert!(log.contains("boom") && log.contains("FORGED line"), "{log}");
        assert!(
            !log.lines()
                .any(|line| line.trim_start().starts_with("FORGED")),
            "{log}"
        );

        let (status, body) = edger.get("/a-broken/");
        assert_eq!(status, 500, "{body}");
        assert!(body.contains("WORKER_ERROR"), "{body}");
        assert_eq!(edger.children().len(), 1);
        fs::write(broken.join("index.ts"), healthy).unwrap();
        let (status, body) = edger.get("/a-broken/");
        assert_eq!(status, 200, "{body}");
    }
}
