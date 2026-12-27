//! EDG-153: when the data of an app count as given back, with a real workerd
//! (`EDGER_WORKERD_BIN`). Each test ends with the same proof: the lock of the
//! data can be taken at once.
#![cfg(all(target_os = "linux", feature = "multiproc"))]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use edger_core::{create_worker_ref, Isolate, SerializedRequest, WorkerManifest, WorkerRef};
use edger_isolation::workerd::{
    DataAccess, DataOwner, KeptProcess, ProcessEnd, WorkerdData, WorkerdIsolate, WorkerdRuntime,
    WorkerdStreams,
};
use rustix::fs::{flock, FlockOperation};
use serde_json::json;

const APP: &str = r#"export default { async fetch(request, env, ctx) {
  const { pathname, searchParams } = new URL(request.url);
  await env.KV.put("a", "1");
  if (pathname === "/loop") for (;;) {}
  if (pathname === "/loop-later") {
    ctx.waitUntil(scheduler.wait(100).then(() => { for (;;) {} }));
  }
  await scheduler.wait(Number(searchParams.get("ms") ?? 0));
  return new Response("ok");
} };"#;

/// Whether this EdgeR still leads.
struct Leads(AtomicBool);

impl DataOwner for Leads {
    fn access(&self, _name: &str, _version: &str) -> DataAccess {
        if self.0.load(Ordering::SeqCst) {
            DataAccess::Open
        } else {
            DataAccess::Never
        }
    }
}

struct Fixture {
    root: tempfile::TempDir,
    leads: Arc<Leads>,
    runtime: Arc<WorkerdRuntime>,
    worker: WorkerRef,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("w");
        fs::create_dir_all(dir.join("dist")).unwrap();
        fs::write(dir.join("dist/worker.js"), APP).unwrap();
        let config = json!({
            "main": "dist/worker.js",
            "compatibility_date": "2026-12-01",
            "no_bundle": true,
            "kv_namespaces": [{ "binding": "KV", "id": "one" }],
        });
        fs::write(dir.join("wrangler.json"), config.to_string()).unwrap();
        let manifest = json!({ "name": "w", "version": "1.0.0" });
        let manifest: WorkerManifest = serde_json::from_value(manifest).unwrap();
        let mut worker = create_worker_ref(dir, manifest).unwrap();
        worker.config.worker_dir = Some(worker.dir.clone());
        let binary = std::env::var("EDGER_WORKERD_BIN").expect("EDGER_WORKERD_BIN");
        let leads = Arc::new(Leads(AtomicBool::new(true)));
        let owner = Arc::clone(&leads) as Arc<dyn DataOwner>;
        let runtime = WorkerdRuntime::new(binary, WorkerdStreams::default())
            .with_data(WorkerdData::new(root.path(), owner, true));
        Self {
            root,
            leads,
            runtime: Arc::new(runtime),
            worker,
        }
    }

    /// A slot after one visit.
    async fn visited(&self) -> WorkerdIsolate {
        let mut slot = self.runtime.isolate(&self.worker);
        let answer = slot.execute_fetch(get("/"), &self.worker.config).await;
        assert_eq!(answer.unwrap().status, 200);
        slot
    }

    fn process(&self) -> KeptProcess {
        let running = self
            .runtime
            .running(&self.worker.name, &self.worker.version);
        running.unwrap()
    }

    /// A visit of its own that fails, or not, after `timeout_ms`.
    fn visit(&self, uri: &str, timeout_ms: u64) -> tokio::task::JoinHandle<Result<u16, String>> {
        let mut slot = self.runtime.isolate(&self.worker);
        let (mut config, request) = (self.worker.config.clone(), get(uri));
        config.timeout_ms = timeout_ms;
        tokio::spawn(async move {
            let answer = slot.execute_fetch(request, &config).await;
            answer.map(|it| it.status).map_err(|err| err.code)
        })
    }

    fn lock(&self) -> PathBuf {
        self.root.path().join(".edger/workerd-data/w/.edger-lock")
    }

    fn is_free(&self) -> bool {
        let lock = fs::File::open(self.lock()).unwrap();
        flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok()
    }

    /// EdgeR stops leading: how long the data take to be given back.
    async fn give_back(&self) -> Duration {
        assert!(!self.is_free());
        let started = Instant::now();
        self.leads.0.store(false, Ordering::SeqCst);
        self.runtime.close_stale_data();
        assert!(self.runtime.data_given_back(Duration::from_secs(20)).await);
        let took = started.elapsed();
        assert!(
            self.is_free(),
            "given back after {took:?}, and still locked"
        );
        took
    }
}

fn get(uri: &str) -> SerializedRequest {
    SerializedRequest {
        method: "GET".into(),
        uri: uri.into(),
        headers: Vec::new(),
        body: None,
        request_id: "test".into(),
        base_href: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_slot_that_nobody_uses_does_not_keep_the_data() {
    let fixture = Fixture::new();
    let slot = fixture.visited().await;
    let took = fixture.give_back().await;
    assert!(took < Duration::from_secs(1), "{took:?}");
    drop(slot);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_are_not_given_back_before_the_visits_end() {
    let fixture = Fixture::new();
    let mut slot = fixture.visited().await;
    let config = fixture.worker.config.clone();
    let visit = tokio::spawn(async move { slot.execute_fetch(get("/?ms=1500"), &config).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let took = fixture.give_back().await;
    assert!(took > Duration::from_millis(900), "{took:?}");
    assert_eq!(visit.await.unwrap().unwrap().status, 200);
}

/// The loop ignores the signal to end, so the process is killed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_are_not_given_back_before_a_killed_process_is_gone() {
    for slot_is_dropped in [false, true] {
        let fixture = Fixture::new();
        let mut slot = fixture.visited().await;
        let mut config = fixture.worker.config.clone();
        config.timeout_ms = 300;
        let error = slot.execute_fetch(get("/loop"), &config).await;
        assert_eq!(error.unwrap_err().code, "UDS_TIMEOUT");
        if slot_is_dropped {
            // Its end is then the one of a version without slots.
            slot.terminate().await.unwrap();
            drop(slot);
            let given_back = fixture.runtime.data_given_back(Duration::from_secs(5));
            assert!(given_back.await);
            assert!(fixture.is_free());
        } else {
            let took = fixture.give_back().await;
            assert!(took < Duration::from_secs(6), "{took:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_process_that_ended_by_itself_does_not_keep_the_data() {
    let fixture = Fixture::new();
    let slot = fixture.visited().await;
    let pid = fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .find(|entry| {
            let folder = fixture.lock();
            fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| Some(&*cwd) == folder.parent())
        })
        .and_then(|entry| entry.file_name().to_str()?.parse().ok())
        .and_then(rustix::process::Pid::from_raw)
        .unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    while !fixture.is_free() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fixture.leads.0.store(false, Ordering::SeqCst);
    fixture.runtime.close_stale_data();
    let limit = Duration::from_secs(1);
    assert!(fixture.runtime.data_given_back(limit).await);
    drop(slot);
}

async fn seconds(seconds: f64) {
    tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
}

/// How long the process went without an answer, and whether a visit noticed it.
async fn hung(process: &KeptProcess, limit: Duration) -> (Duration, bool) {
    let deadline = Instant::now() + limit;
    loop {
        match process.end() {
            Some(ProcessEnd::Hung { silent, visited }) => return (silent, visited),
            Some(other) => panic!("{other:?}"),
            None => assert!(Instant::now() < deadline, "it still runs"),
        }
        seconds(0.01).await;
    }
}

/// A visit may compute for longer than an answer takes: its own time limit is
/// the one that counts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_process_with_a_visit_open_is_not_asked() {
    let fixture = Fixture::new();
    let _slot = fixture.visited().await;
    let process = fixture.process();
    let visit = fixture.visit("/loop", 8000);
    seconds(0.5).await;
    for _ in 0..70 {
        assert!(!process.ask());
        assert_eq!(process.end(), None);
        seconds(0.1).await;
    }
    assert_eq!(visit.await.unwrap(), Err("UDS_TIMEOUT".into()));
    // Now it is asked, because of the visit.
    let (silent, visited) = hung(&process, Duration::from_secs(8)).await;
    assert!(visited);
    assert!((12..16).contains(&silent.as_secs()), "{silent:?}");
}

/// The visit does not wait for the answer either: the question is over.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_visit_that_begins_during_the_question_ends_it() {
    let fixture = Fixture::new();
    let _slot = fixture.visited().await;
    let process = fixture.process();
    fixture.visit("/loop-later", 5000).await.unwrap().unwrap();
    seconds(0.5).await;
    assert!(process.ask());
    seconds(2.0).await;
    let visit = fixture.visit("/", 6000);
    // The answer would have been due after 5 s.
    seconds(5.0).await;
    assert_eq!(process.end(), None);
    assert_eq!(visit.await.unwrap(), Err("UDS_TIMEOUT".into()));
    let (_, visited) = hung(&process, Duration::from_secs(8)).await;
    assert!(visited);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_process_at_rest_that_gives_no_answer_is_killed() {
    let fixture = Fixture::new();
    let _slot = fixture.visited().await;
    let process = fixture.process();
    assert!(process.ask());
    // It answers, for longer than a question may take.
    for _ in 0..60 {
        assert_eq!(fixture.visit("/", 5000).await.unwrap(), Ok(200));
        seconds(0.1).await;
    }
    fixture.visit("/loop-later", 5000).await.unwrap().unwrap();
    seconds(0.5).await;
    assert!(process.ask());
    assert!(!process.ask(), "one question at a time");
    let (silent, visited) = hung(&process, Duration::from_secs(8)).await;
    assert!(!visited);
    // Since the last visit, and not since the last question.
    assert!((5..7).contains(&silent.as_secs()), "{silent:?}");
    // The next visit has another process at once.
    let asked = Instant::now();
    assert_eq!(fixture.visit("/", 5000).await.unwrap(), Ok(200));
    assert!(asked.elapsed() < Duration::from_secs(2));
}

/// Many visits that begin around the moment of the kill: each one has an answer,
/// from the old process or from the next one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_visit_at_the_moment_of_the_kill_has_an_answer() {
    let fixture = Fixture::new();
    let _slot = fixture.visited().await;
    let process = fixture.process();
    fixture.visit("/loop-later", 5000).await.unwrap().unwrap();
    seconds(0.5).await;
    assert!(process.ask());
    hung(&process, Duration::from_secs(8)).await;
    let visits: Vec<_> = (0..20).map(|_| fixture.visit("/", 5000)).collect();
    for visit in visits {
        assert_eq!(visit.await.unwrap(), Ok(200));
    }
}
