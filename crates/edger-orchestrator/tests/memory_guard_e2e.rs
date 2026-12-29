//! EDG-111: an app that fills its memory falls alone. Real Deno processes, the
//! real pool and pipeline, and the `edger` binary for what only it assembles.

#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use edger_core::{Isolate, WorkerRef};
use edger_isolation::cgroup::ContainerMemory;
use edger_isolation::{DenoProcessIsolate, MemoryGuard};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ControlAuth, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const MIB: u64 = 1024 * 1024;

const NEIGHBOR: &str = "Deno.serve(() => new Response(String(Deno.pid)));\n";
/// Every request but `/pid` leaks. It stops at 600 MB and answers: without the
/// limit under test, the test fails instead of taking the machine's memory.
const LEAKY: &str = r#"const held = [];
Deno.serve(async (req) => {
  const { pathname } = new URL(req.url, "http://app");
  if (pathname === "/pid") return new Response(String(Deno.pid));
  for (let i = 0; i < 600; i++) {
    held.push(new Uint8Array(1 << 20).fill(1));
    await new Promise((resolve) => setTimeout(resolve, 1));
  }
  return new Response("leaked");
});
"#;
/// Always answers its pid; after `/leak` it leaks with no request, up to 600 MB.
const LEAKS_LATER: &str = r#"const held = [];
Deno.serve((request) => {
  if (new URL(request.url).pathname.endsWith("/leak")) {
    const timer = setInterval(() => {
      held.push(new Uint8Array(1 << 22).fill(1));
      if (held.length === 150) clearInterval(timer);
    }, 5);
  }
  return new Response(String(Deno.pid));
});
"#;
/// Answers first and leaks while the body streams, up to 600 MB too.
const STREAMING: &str = r#"const held = [];
Deno.serve(() => new Response(new ReadableStream({
  async pull(c) {
    if (held.length === 150) return c.close();
    held.push(new Uint8Array(1 << 22).fill(1));
    c.enqueue(new TextEncoder().encode("tick\n"));
    await new Promise((resolve) => setTimeout(resolve, 5));
  },
})));
"#;

fn app(root: &Path, name: &str, memory_mb: u32, source: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!("name: {name}\nversion: \"1.4.2\"\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nmemoryMb: {memory_mb}\n"),
    )
    .unwrap();
    fs::write(dir.join("index.ts"), source).unwrap();
}

struct Factory {
    cache: std::path::PathBuf,
    guard: Arc<MemoryGuard>,
}

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(
            DenoProcessIsolate::new()
                .with_per_worker_deno_cache_root(&self.cache)
                .with_memory_guard(
                    Arc::clone(&self.guard),
                    worker.name.clone(),
                    worker.version.clone(),
                    worker.namespace.clone(),
                ),
        )
    }
}

struct Lab {
    router: Router,
    server: ServerState,
    guard: Arc<MemoryGuard>,
    root: tempfile::TempDir,
}

impl Lab {
    fn new(apps: impl Fn(&Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workers = root.path().join("workers");
        apps(&workers);
        let cgroup = root.path().join("cgroup");
        fs::create_dir(&cgroup).unwrap();
        fs::write(cgroup.join("memory.max"), (1000 * MIB).to_string()).unwrap();
        fs::write(cgroup.join("memory.stat"), "inactive_file 0\n").unwrap();
        let server = ServerState::new_unready();
        let events = server.operational_events();
        let guard = MemoryGuard::new(ContainerMemory::at(cgroup), move |kill| {
            events.record_memory_kill(kill);
        });
        assert!(guard.start().unwrap());
        let pool = WorkerPool::with_factory(
            PoolConfig::default(),
            Arc::new(Factory {
                cache: root.path().join("deno-cache"),
                guard: Arc::clone(&guard),
            }),
        );
        server.mark_ready(pool.clone());
        let router = build_pipeline(OrchestratorState {
            server: server.clone(),
            pool,
            index: load_manifests_from_dirs(&[workers]).unwrap(),
            auth: ControlAuth::with_static_key("test-root"),
        });
        Self {
            router,
            server,
            guard,
            root,
        }
    }

    async fn get(&self, uri: &str) -> (u16, String) {
        get(self.router.clone(), uri).await
    }

    /// The memory events, oldest first, as the events API shows them.
    async fn events(&self) -> Vec<Value> {
        let (status, body) = self
            .get("/api/admin/observability/events?kind=worker.memory_limit")
            .await;
        assert_eq!(status, 200, "{body}");
        let page: Value = serde_json::from_str(&body).unwrap();
        let mut events = page["events"].as_array().unwrap().clone();
        events.sort_by_key(|event| event["id"].as_u64());
        events
    }

    /// Calls `uri` without a pause until the returned value is awaited.
    fn keep_calling(&self, uri: &'static str) -> Calling {
        let stop = Arc::new(AtomicBool::new(false));
        let (router, stopped) = (self.router.clone(), Arc::clone(&stop));
        let calls = tokio::spawn(async move {
            let mut answers = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                answers.push(get(router.clone(), uri).await);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            answers
        });
        Calling { stop, calls }
    }
}

struct Calling {
    stop: Arc<AtomicBool>,
    calls: tokio::task::JoinHandle<Vec<(u16, String)>>,
}

impl Calling {
    /// Every call was answered with 200, by the same process.
    async fn never_noticed(self) {
        self.stop.store(true, Ordering::SeqCst);
        let answers = self.calls.await.unwrap();
        assert!(answers.len() > 20, "{}", answers.len());
        assert_eq!(answers[0].0, 200, "{:?}", answers[0]);
        assert!(
            answers.iter().all(|answer| *answer == answers[0]),
            "{answers:?}"
        );
    }
}

async fn get(router: Router, uri: &str) -> (u16, String) {
    let request = Request::builder()
        .uri(uri)
        .header("authorization", "Bearer test-root")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn assert_memory_error(answer: &(u16, String), limit_mb: u32) {
    assert_eq!(answer.0, 500, "{answer:?}");
    let error: Value = serde_json::from_str(&answer.1).unwrap();
    assert_eq!(error["code"], "WORKER_MEMORY_LIMIT", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("its limit is {limit_mb} MB")),
        "{message}"
    );
    assert_eq!(
        message.contains("memoryMb"),
        !message.contains("the server")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_leaks_falls_and_the_neighbor_never_notices() {
    let lab = Lab::new(|root| {
        app(root, "leaky", 256, LEAKY);
        app(root, "neighbor", 256, NEIGHBOR);
    });
    let neighbor = lab.keep_calling("/neighbor");
    let mut pids = Vec::new();
    for _ in 0..2 {
        pids.push(lab.get("/leaky/pid").await);
        assert_memory_error(&lab.get("/leaky/leak").await, 256);
    }
    pids.push(lab.get("/leaky/pid").await);
    neighbor.never_noticed().await;
    assert!(pids.iter().all(|(status, _)| *status == 200), "{pids:?}");
    assert!(pids[0] != pids[1] && pids[1] != pids[2], "{pids:?}");

    // Two leaks, two processes: a GET that leaked is not tried again.
    let events = lab.events().await;
    assert_eq!(events.len(), 2, "{events:?}");
    for (event, (_, pid)) in events.iter().zip(&pids) {
        assert_eq!(event["level"], "warn");
        assert_eq!(event["worker"], "leaky");
        assert_eq!(event["version"], "1.4.2");
        assert_eq!(event["outcome"], "worker");
        assert_eq!(event["code"], "WORKER_MEMORY_LIMIT");
        let process = event["processId"].as_str().unwrap();
        assert!(process.starts_with(&format!("{pid}-")), "{process} {pid}");
        let message = event["message"].as_str().unwrap();
        assert!(message.contains("it used "), "{message}");
        assert!(message.contains("its limit is 256 MB"), "{message}");
    }
}

// (EDG-140) `entrypoint` and `ssrEntrypoint` are declared, and the first one is
// the file that runs, also when the process died between two requests. The
// other file does not exist: with it, the app would need to be bundled, and the
// full containers of the other tests stop the bundle that runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_fullstack_app_opens_the_same_file_after_a_kill_between_requests() {
    let lab = Lab::new(|root| {
        app(root, "ssr", 256, LEAKS_LATER);
        let manifest = root.join("ssr/manifest.yaml");
        let text = fs::read_to_string(&manifest).unwrap().replace(
            "kind: fetch",
            "kind: fullstack\nadapter: hono\nssrEntrypoint: ssr.ts",
        );
        fs::write(manifest, text).unwrap();
    });
    let (status, before) = lab.get("/ssr/leak").await;
    assert_eq!(status, 200, "{before}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while lab.events().await.is_empty() {
        assert!(Instant::now() < deadline, "the app was not stopped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, after) = lab.get("/ssr/pid").await;
    assert_eq!(status, 200, "{after}");
    let pid = |text: &str| text.parse::<u32>().expect(text);
    assert_ne!(pid(&before), pid(&after));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leak_below_its_own_limit_falls_when_the_container_is_full() {
    let lab = Lab::new(|root| {
        app(root, "leaky", 2000, LEAKY);
        app(root, "neighbor", 2000, NEIGHBOR);
    });
    let neighbor = lab.keep_calling("/neighbor");
    let (_, pid) = lab.get("/leaky/pid").await;
    // What the container uses follows the app: full when it has 300 MB.
    let cgroup = lab.root.path().join("cgroup");
    let full = Arc::new(AtomicBool::new(true));
    let kernel = {
        let (full, statm) = (Arc::clone(&full), format!("/proc/{pid}/statm"));
        std::thread::spawn(move || {
            while full.load(Ordering::SeqCst) {
                let text = fs::read_to_string(&statm).unwrap_or_default();
                let pages: u64 = text
                    .split(' ')
                    .nth(1)
                    .map_or(0, |pages| pages.parse().unwrap());
                fs::write(cgroup.join("new"), (600 * MIB + pages * 4096).to_string()).unwrap();
                fs::rename(cgroup.join("new"), cgroup.join("memory.current")).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let answer = lab.get("/leaky/leak").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    full.store(false, Ordering::SeqCst);
    kernel.join().unwrap();
    assert_memory_error(&answer, 2000);
    neighbor.never_noticed().await;
    let events = lab.events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["worker"], "leaky");
    assert_eq!(events[0]["outcome"], "container");
    let message = events[0]["message"].as_str().unwrap();
    assert!(message.contains(" MB of 1000 MB)"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_response_already_streaming_is_cut_as_before() {
    let lab = Lab::new(|root| app(root, "streaming", 256, STREAMING));
    let request = Request::builder()
        .uri("/streaming")
        .body(Body::empty())
        .unwrap();
    let response = lab.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut received = Vec::new();
    let end = loop {
        match body.frame().await {
            Some(Ok(frame)) => received.extend_from_slice(frame.data_ref().unwrap()),
            Some(Err(error)) => break Some(error.to_string()),
            None => break None,
        }
    };
    let text = String::from_utf8(received).unwrap();
    assert!(text.starts_with("tick\n"), "{text}");
    let end = end.expect("the cut is an error, not a clean end");
    assert!(end.contains("UDS_IO"), "{end}");
    assert!(!end.contains("WORKER_MEMORY_LIMIT"), "{end}");
    assert!(!text.contains("WORKER_MEMORY_LIMIT"), "{text}");
    assert_eq!(lab.events().await.len(), 1);
    drop(lab.guard);
    drop(lab.server);
}

/// Killed three times while it loads, for the memory of the container: the
/// circuit breaker is for apps that fail by themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_container_does_not_open_the_circuit_breaker_of_an_app() {
    let source = format!("await new Promise((resolve) => setTimeout(resolve, 400));\n{NEIGHBOR}");
    let lab = Lab::new(|root| app(root, "loading", 512, &source));
    let cgroup = lab.root.path().join("cgroup");
    fs::write(cgroup.join("memory.current"), (905 * MIB).to_string()).unwrap();
    for _ in 0..5 {
        let answer = lab.get("/loading").await;
        assert_memory_error(&answer, 512);
    }
    fs::write(cgroup.join("memory.current"), (100 * MIB).to_string()).unwrap();
    let answer = lab.get("/loading").await;
    assert_eq!(answer.0, 200, "there is room again: {answer:?}");
}

struct Edger(Child);

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `None` until the server answers.
fn http(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok()?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nhost: app.test\r\nauthorization: Bearer root-key\r\nconnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).ok()?;
    Some(String::from_utf8_lossy(&response).into_owned())
}

#[test]
fn the_binary_watches_its_apps_and_reports_the_kill() {
    let dir = tempfile::tempdir().unwrap();
    app(&dir.path().join("workers"), "leaky", 256, LEAKY);
    for name in ["core", "home"] {
        fs::create_dir(dir.path().join(name)).unwrap();
    }
    let mut port = edger_port::Port::free();
    let log = dir.path().join("edger.log");
    let deno = std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into());
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", dir.path().join("home"))
        .env("TMPDIR", dir.path())
        .env("NO_COLOR", "1")
        .env("ROOT_API_KEY", "root-key")
        .env("EDGER_BIND", "127.0.0.1")
        .env("RUNTIME_WORKER_DIRS", dir.path().join("workers"))
        .env("EDGER_CORE_WORKER_DIR", dir.path().join("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.path().join("overlay"))
        .env("EDGER_API_KEYS_DB", dir.path().join("keys.db"))
        .env("EDGER_DENO_BIN", deno)
        .current_dir(dir.path())
        .stdin(Stdio::null());
    let started = Instant::now();
    let limit = Duration::from_secs(60);
    let _edger = Edger(edger_port::launch(&mut command, &mut port, &log, limit));
    let port = port.number();
    let log = || fs::read_to_string(&log).unwrap();
    while !http(port, "/health").is_some_and(|answer| answer.starts_with("HTTP/1.1 200")) {
        assert!(started.elapsed() < limit, "{}", log());
        std::thread::sleep(Duration::from_millis(50));
    }

    let answer = http(port, "/leaky/leak").unwrap();
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}\n{}", log());
    assert!(answer.contains("WORKER_MEMORY_LIMIT"), "{answer}");
    let events = http(
        port,
        "/api/admin/observability/events?kind=worker.memory_limit",
    )
    .unwrap();
    assert!(events.contains("\"worker\":\"leaky\""), "{events}");
    assert!(events.contains("\"version\":\"1.4.2\""), "{events}");
    // The log is written by a thread of its own, after the answer or before it.
    let written = |log: &String| {
        let mut lines = log.split_inclusive('\n');
        lines.any(|line| line.contains("killed for its memory") && line.ends_with('\n'))
    };
    while !written(&log()) {
        assert!(started.elapsed() < limit, "{}", log());
        std::thread::sleep(Duration::from_millis(20));
    }
    let log = log();
    let warning = log
        .lines()
        .find(|line| line.contains("killed for its memory"))
        .unwrap();
    for part in [
        "WARN", "leaky", "1.4.2", "used_mb", "limit_mb", "256", "cause", "worker",
    ] {
        assert!(warning.contains(part), "{part}: {warning}");
    }
}
