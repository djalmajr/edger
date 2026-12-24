//! EDG-111: the memory limit of each app process and the guard of the
//! container, with real Deno processes through the entry production uses
//! (`DenoProcessIsolate`). The container is a directory with the files of a
//! cgroup, so the tests choose its usage and never fill the machine.

#![cfg(all(target_os = "linux", feature = "deno", feature = "multiproc"))]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use edger_core::{parse_worker_config, Isolate, SerializedRequest, WorkerConfig, WorkerManifest};
use edger_isolation::cgroup::ContainerMemory;
use edger_isolation::deno::BundleLimits;
use edger_isolation::{
    BundleEntry, DenoCliBundler, DenoProcessIsolate, IsolationError, MemoryGuard, MemoryKill,
    MemoryKillCause,
};

/// A guard looks at the one bundler of the process, whoever started it.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const MIB: u64 = 1024 * 1024;

// Every app that leaks stops at about 600 MB and answers: without the limit
// under test, the test fails instead of taking the memory of the machine.

/// Answers with its pid. `mb=N` keeps N MB more, for good.
const APP: &str = r#"const held = [];
Deno.serve((req) => {
  const mb = Number(new URL(req.url, "http://app").searchParams.get("mb") ?? 0);
  for (let i = 0; i < mb; i++) held.push(new Uint8Array(1 << 20).fill(1));
  return new Response(String(Deno.pid));
});
"#;

struct Lab {
    root: tempfile::TempDir,
    limit_mb: u64,
    kills: Arc<Mutex<Vec<MemoryKill>>>,
    guard: Arc<MemoryGuard>,
}

impl Lab {
    /// A container of `limit_mb` using `used_mb`.
    fn new(limit_mb: u64, used_mb: u64) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("cgroup")).unwrap();
        let kills = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&kills);
        let guard = MemoryGuard::new(
            ContainerMemory::at(root.path().join("cgroup")),
            move |kill| seen.lock().unwrap().push(kill.clone()),
        );
        let lab = Self {
            root,
            limit_mb,
            kills,
            guard,
        };
        lab.cgroup("memory.max", limit_mb * MIB);
        lab.cgroup("memory.stat", "inactive_file 0");
        lab.container_uses(used_mb * MIB);
        assert!(lab.guard.start().unwrap());
        lab
    }

    /// Whole files only: the guard reads them at any moment.
    fn cgroup(&self, file: &str, value: impl std::fmt::Display) {
        let new = self.root.path().join("new");
        fs::write(&new, format!("{value}\n")).unwrap();
        fs::rename(new, self.root.path().join("cgroup").join(file)).unwrap();
    }

    fn container_uses(&self, bytes: u64) {
        self.cgroup("memory.current", bytes);
    }

    fn app(&self, name: &str, memory_mb: u32) -> App {
        self.app_with(name, memory_mb, APP)
    }

    fn app_with(&self, name: &str, memory_mb: u32, source: &str) -> App {
        let dir = self.root.path().join("workers").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.ts"), source).unwrap();
        let mut config = parse_worker_config(&WorkerManifest {
            name: name.into(),
            entrypoint: Some("index.ts".into()),
            memory_mb: Some(memory_mb),
            ..WorkerManifest::default()
        });
        config.worker_dir = Some(dir);
        App {
            isolate: DenoProcessIsolate::new()
                .with_per_worker_deno_cache_root(self.root.path().join("deno-cache"))
                .with_memory_guard(Arc::clone(&self.guard), name, "1.2.3", Some("@shop".into())),
            config,
        }
    }

    fn killed(&self) -> Vec<String> {
        let kills = self.kills.lock().unwrap();
        kills.iter().map(|kill| kill.owner.worker.clone()).collect()
    }

    async fn until_killed(&self, count: usize) {
        eventually("the expected kills", || self.killed().len() >= count).await;
    }

    /// From here on the container uses `base_mb` and what the app processes have
    /// at the moment the guard reads it, as the count of the kernel does. A file
    /// written now and then is old as soon as the machine is busy: the guard
    /// would still see the memory of a process that is gone.
    fn follow_the_processes(&self, base_mb: u64) -> Followed {
        let current = self.root.path().join("cgroup/memory.current");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let answer = std::thread::spawn(move || {
            replace_with_fifo(&current);
            while !stopped.load(Ordering::SeqCst) {
                let Some(mut reader) = waiting_reader(&current) else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                // The next read gets another file: this one ends here.
                replace_with_fifo(&current);
                let _ = writeln!(reader, "{}", (base_mb + children_mb()) * MIB);
            }
            // Nobody may be left waiting for an answer.
            let last = current.with_extension("last");
            fs::rename(&current, &last).unwrap();
            if let Some(mut reader) = waiting_reader(&last) {
                let _ = writeln!(reader, "0");
            }
        });
        Followed {
            stop,
            answer: Some(answer),
        }
    }

    /// Fill the container, and make room again as soon as one app falls.
    async fn pressure(&self) {
        let before = self.killed().len();
        self.container_uses(self.limit_mb * MIB / 1000 * 905);
        self.until_killed(before + 1).await;
        self.container_uses(self.limit_mb * MIB / 2);
        settle().await;
    }
}

struct Followed {
    stop: Arc<AtomicBool>,
    answer: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Followed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.answer.take().unwrap().join();
    }
}

fn replace_with_fifo(path: &Path) {
    let new = path.with_extension("fifo");
    let name = std::ffi::CString::new(new.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid C string that lives through the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fs::rename(new, path).unwrap();
}

/// The other end of the FIFO, when someone is reading it.
fn waiting_reader(fifo: &Path) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).custom_flags(libc::O_NONBLOCK);
    options.open(fifo).ok()
}

/// What the child processes of this one have now. The tests take turns, so they
/// are the ones of the test that asks.
fn children_mb() -> u64 {
    let threads = fs::read_dir("/proc/self/task").unwrap();
    let children = threads.filter_map(|thread| {
        // A thread may end in the meantime.
        fs::read_to_string(thread.ok()?.path().join("children")).ok()
    });
    let resident = |pids: String| pids.split_whitespace().map(resident_mb).sum::<u64>();
    children.map(resident).sum()
}

struct App {
    isolate: DenoProcessIsolate,
    config: WorkerConfig,
}

impl App {
    fn isolate_with_version(&self, lab: &Lab, version: &str) -> DenoProcessIsolate {
        DenoProcessIsolate::new()
            .with_per_worker_deno_cache_root(lab.root.path().join("deno-cache"))
            .with_memory_guard(
                Arc::clone(&lab.guard),
                "slow",
                version,
                Some("@shop".into()),
            )
    }

    async fn call(&mut self, method: &str, uri: &str) -> Result<String, IsolationError> {
        let request = SerializedRequest {
            method: method.into(),
            uri: uri.into(),
            headers: vec![],
            body: None,
            request_id: "memory-test".into(),
            base_href: None,
        };
        let response = self.isolate.execute_fetch(request, &self.config).await?;
        assert_eq!(response.status, 200);
        Ok(String::from_utf8(response.body.unwrap_or_default().to_vec()).unwrap())
    }

    async fn pid(&mut self) -> String {
        self.call("GET", "/").await.unwrap()
    }

    async fn hold(&mut self, mb: u32) -> String {
        self.call("GET", &format!("/?mb={mb}")).await.unwrap()
    }
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timeout: {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Several rounds of the guard: what it was going to do, it did.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

/// What the message says after `before`, in MB.
fn number_after(message: &str, before: &str) -> u64 {
    let (_, rest) = message
        .split_once(before)
        .unwrap_or_else(|| panic!("{message}"));
    rest.split(' ').next().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leak_is_answered_with_the_usage_and_the_limit_and_the_app_comes_back() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let leaks = [
        (
            "buffers",
            "const held = []; const leak = async () => { for (let i = 0; i < 150; i++) { held.push(new Uint8Array(1 << 22).fill(1)); await 0; } };",
        ),
        (
            "objects",
            "const held = []; const leak = async () => { for (let i = 0; i < 4e6; i++) { held.push({ a: [i, 1.5], b: 'x' + i }); } };",
        ),
    ];
    for (name, leak) in leaks {
        let source = format!(
            "{leak}\nDeno.serve(async (req) => {{ if (req.method === 'POST') await leak(); return new Response(String(Deno.pid)); }});"
        );
        let mut app = lab.app_with(name, 256, &source);
        let first = app.pid().await;
        let error = app.call("POST", "/").await.unwrap_err();
        assert_eq!(error.code, "WORKER_MEMORY_LIMIT", "{name}: {error}");
        assert!(number_after(&error.message, "it used ") >= 256, "{error}");
        assert_eq!(number_after(&error.message, "its limit is "), 256);
        assert!(error.message.contains("raise memoryMb"), "{error}");
        assert!(error.message.contains("reduce the memory"), "{error}");
        assert_ne!(app.pid().await, first, "{name}: another process answers");

        let kill = lab.kills.lock().unwrap().pop().unwrap();
        assert_eq!(kill.cause, MemoryKillCause::Worker);
        assert_eq!(kill.owner.worker, name);
        assert_eq!(kill.owner.version, "1.2.3");
        assert_eq!(kill.owner.namespace.as_deref(), Some("@shop"));
        assert_eq!(kill.limit_bytes, 256 * MIB);
        assert!(kill.used_bytes >= 256 * MIB);
        assert!(lab.kills.lock().unwrap().is_empty(), "one kill, one reason");
    }
}

/// The interval between two looks at a process: a spike this short was often
/// missed when it was 500 ms.
#[tokio::test(flavor = "multi_thread")]
async fn a_quarter_of_a_second_above_the_limit_is_enough() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let spike = r#"Deno.serve(async () => {
  const held = [];
  for (let i = 0; i < 260; i++) held.push(new Uint8Array(1 << 20).fill(1));
  await new Promise((resolve) => setTimeout(resolve, 250));
  return new Response(String(held.length));
});"#;
    for round in 0..5 {
        let mut app = lab.app_with(&format!("spike-{round}"), 256, spike);
        let answer = app.call("GET", "/").await;
        assert_eq!(answer.unwrap_err().code, "WORKER_MEMORY_LIMIT", "{round}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leak_while_the_module_loads_has_the_same_error() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let mut app = lab.app_with(
        "boot",
        256,
        "export {};\nconst held = [];\nfor (let i = 0; i < 150; i++) { held.push(new Uint8Array(1 << 22).fill(1)); await 0; }\nDeno.serve(() => new Response('loaded'));",
    );
    let error = app.call("GET", "/").await.unwrap_err();
    assert_eq!(error.code, "WORKER_MEMORY_LIMIT", "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_killed_between_requests_is_replaced_without_an_error() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let mut app = lab.app("idle", 256);
    let first = app.hold(1).await;
    lab.container_uses(905 * MIB);
    lab.until_killed(1).await;
    lab.container_uses(100 * MIB);
    assert!(!app.isolate.has_live_process());
    // A POST is never repeated: this one simply never met the dead process.
    assert_ne!(app.call("POST", "/").await.unwrap(), first);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_kernel_prefers_an_app_process_to_edger() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let mut app = lab.app("score", 256);
    let pid = app.pid().await;
    let score = |pid: &str| -> i32 {
        let text = fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        text.trim().parse().unwrap()
    };
    assert_eq!(score(&pid), (score("self") + 500).min(1000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_container_costs_one_process_the_closest_to_its_own_limit() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    // The largest is not the closest to its limit.
    let (mut large, mut close, mut small) = (
        lab.app("large", 2000),
        lab.app("close", 300),
        lab.app("small", 1500),
    );
    let pids = [
        large.hold(250).await,
        close.hold(120).await,
        small.pid().await,
    ];
    settle().await;
    assert!(lab.killed().is_empty(), "there is memory left");

    // What the container uses follows the processes, as in a real one.
    let mut twin = lab.app("close", 300);
    let twin_pid = twin.hold(1).await;
    let resident = |pid: &String| {
        let text = fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
        let pages = text
            .split(' ')
            .nth(1)
            .and_then(|pages| pages.parse::<u64>().ok());
        pages.unwrap_or(0) * 4096
    };
    let all: Vec<_> = pids.iter().chain([&twin_pid]).collect();
    let apps: u64 = all.iter().map(|pid| resident(pid)).sum();
    let edger = 910 * MIB - apps;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(1) {
        lab.container_uses(edger + all.iter().map(|pid| resident(pid)).sum::<u64>());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert_eq!(lab.killed(), ["close"], "one process, and it was enough");
    let kill = lab.kills.lock().unwrap()[0].clone();
    assert_eq!(kill.cause.label(), "container");
    assert_eq!(kill.owner.version, "1.2.3");
    assert!(
        kill.process_id.starts_with(&format!("{}-", pids[1])),
        "the event names the process that died, not its twin: {}",
        kill.process_id
    );
    assert!(kill.used_bytes < kill.limit_bytes);
    let error = kill.message();
    assert_eq!(number_after(&error, "its limit is "), 300);
    assert!(
        !error.contains("1000"),
        "nothing about the container: {error}"
    );
    // The others never noticed.
    assert_eq!(large.pid().await, pids[0]);
    assert_eq!(small.pid().await, pids[2]);
    assert_eq!(twin.pid().await, twin_pid);
    assert_ne!(close.pid().await, pids[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_in_progress_gets_the_reason_of_the_container() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 905);
    let mut app = lab.app_with(
        "busy",
        256,
        "Deno.serve(async () => { await new Promise((r) => setTimeout(r, 60000)); return new Response('late'); });",
    );
    let error = app.call("GET", "/").await.unwrap_err();
    assert_eq!(error.code, "WORKER_MEMORY_LIMIT_CONTAINER", "{error}");
    for part in ["server was running out of memory", "can be repeated", "log"] {
        assert!(error.message.contains(part), "{part}: {error}");
    }
    assert!(!error.message.contains("memoryMb"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ninety_percent_the_disk_cache_and_an_empty_server_kill_nothing() {
    let _serial = SERIAL.lock().await;
    // Nothing to choose from, for a while.
    let lab = Lab::new(1000, 990);
    settle().await;
    lab.container_uses(900 * MIB);
    let mut app = lab.app("calm", 256);
    let pid = app.pid().await;
    settle().await;
    // 990 MB, of which 100 are cache the kernel frees by itself.
    lab.cgroup(
        "memory.stat",
        format!("inactive_file {}\nactive_file {}", 60 * MIB, 40 * MIB),
    );
    lab.container_uses(990 * MIB);
    settle().await;
    assert!(lab.killed().is_empty());
    assert_eq!(app.pid().await, pid);
    // The control: without the cache, the same number kills.
    lab.cgroup("memory.stat", format!("inactive_file {}", 85 * MIB));
    lab.until_killed(1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn who_fills_the_memory_again_is_the_one_that_falls() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    // By share of its own limit the neighbor would always be chosen.
    let (mut hostile, mut neighbor) = (lab.app("hostile", 8000), lab.app("neighbor", 200));
    hostile.hold(10).await;
    neighbor.hold(60).await;
    lab.pressure().await;
    assert_eq!(lab.killed(), ["neighbor"]);

    let back = neighbor.hold(60).await;
    for round in 0..2 {
        hostile.hold(250).await;
        lab.pressure().await;
        assert_eq!(lab.killed().last().unwrap(), "hostile", "round {round}");
    }
    assert_eq!(lab.killed().len(), 3);
    assert_eq!(neighbor.pid().await, back, "the neighbor was left alone");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_neighbor_that_only_came_back_is_not_blamed_again() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(2000, 100);
    let (mut still, mut neighbor) = (lab.app("still", 8000), lab.app("neighbor", 300));
    still.hold(250).await;
    neighbor.hold(20).await;
    lab.pressure().await;
    assert_eq!(lab.killed(), ["neighbor"]);
    // The large app does not grow: it just never leaves room. The neighbor
    // grows a little more than a new process may, far from 5% of the container.
    let back = neighbor.hold(90).await;
    lab.pressure().await;
    assert_eq!(lab.killed(), ["neighbor", "still"]);
    assert_eq!(neighbor.pid().await, back);
}

static NO_ROOM: AtomicUsize = AtomicUsize::new(0);

/// Counts the warnings that say that nothing was stopped.
struct CountsNoRoom;

impl tracing::field::Visit for CountsNoRoom {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if format!("{value:?}").contains("none is stopped") {
            NO_ROOM.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl tracing::Subscriber for CountsNoRoom {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut CountsNoRoom);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn resident_mb(pid: &str) -> u64 {
    let text = fs::read_to_string(format!("/proc/{pid}/statm")).unwrap_or_default();
    let pages = text
        .split(' ')
        .nth(1)
        .and_then(|pages| pages.parse::<u64>().ok());
    pages.unwrap_or(0) * 4096 / MIB
}

/// `busy` never grows, but it uses more than a new process may. `slow` has two
/// versions and leaks 2 MB at a time.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_leak_does_not_cost_a_steady_neighbor_more_than_one_fall() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let loaded = format!(
        "for (let i = 0; i < 200; i++) held.push(new Uint8Array(1 << 20).fill(1));\n{}",
        APP.replace("const held = [];", "")
    );
    let mut busy = lab.app_with("busy", 400, &format!("const held = [];\n{loaded}"));
    let mut slow = [lab.app("slow", 3000), lab.app("slow", 3000)];
    slow[1].isolate = slow[1].isolate_with_version(&lab, "2.0.0");
    busy.pid().await;
    slow[0].hold(60).await;
    slow[1].hold(40).await;
    let apps = children_mb();
    assert!(apps > 300, "the three processes are counted: {apps}");
    let _followed = lab.follow_the_processes(890 - apps);
    for step in 0..150 {
        // A normal recycle of one of the versions, in the middle of it.
        if step == 50 {
            slow[0].isolate.terminate().await.unwrap();
        }
        // The leak does not stop at its first fall, and the traffic to the
        // neighbor is constant. Either may fall in the middle of a request.
        let _ = slow[step % 2].call("GET", "/?mb=2").await;
        let _ = busy.call("GET", "/").await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let killed = lab.killed();
    let falls = |name: &str| killed.iter().filter(|killed| *killed == name).count();
    assert_eq!(
        killed.first().map(String::as_str),
        Some("busy"),
        "{killed:?}"
    );
    assert_eq!(falls("busy"), 1, "{killed:?}");
    assert!(falls("slow") >= 1, "{killed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_that_no_app_holds_costs_no_app() {
    let _serial = SERIAL.lock().await;
    let _ = tracing::subscriber::set_global_default(CountsNoRoom);
    NO_ROOM.store(0, Ordering::SeqCst);
    let lab = Lab::new(6000, 5500);
    let mut app = lab.app("tiny", 512);
    let pid = app.pid().await;
    for _ in 0..20 {
        assert_eq!(app.call("GET", "/").await.unwrap(), pid);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(lab.killed().is_empty());
    assert_eq!(
        NO_ROOM.load(Ordering::SeqCst),
        1,
        "one warning, not one a look"
    );
    lab.container_uses(1000 * MIB);
    settle().await;
    lab.container_uses(5500 * MIB);
    settle().await;
    assert_eq!(
        NO_ROOM.load(Ordering::SeqCst),
        2,
        "one more, it is another time"
    );
    // The control: an app that does make room falls, maybe in this request.
    let _ = app.call("GET", "/?mb=150").await;
    lab.until_killed(1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_running_bundle_falls_before_any_app() {
    let _serial = SERIAL.lock().await;
    let lab = Lab::new(1000, 100);
    let mut app = lab.app("app", 256);
    let pid = app.pid().await;

    let deno = lab.root.path().join("fake-deno");
    let marker = lab.root.path().join("bundling");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'deno 9.9.9 (memory guard)'; exit 0; }}\necho $$ > {}\nexec sleep 60\n",
        marker.display()
    );
    fs::write(&deno, script).unwrap();
    fs::set_permissions(&deno, fs::Permissions::from_mode(0o755)).unwrap();
    let dir = lab.root.path().join("workers/large-app");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.ts"), "import './lib.ts';\n").unwrap();
    fs::write(dir.join("lib.ts"), "export {};\n").unwrap();
    let bundling = tokio::spawn(resolve_bundle(deno, dir));
    eventually("the bundler runs", || marker.exists()).await;

    let score = |pid: &str| -> i32 {
        let text = fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        text.trim().parse().unwrap()
    };
    let (score, own_score) = (
        score(fs::read_to_string(&marker).unwrap().trim()),
        score("self"),
    );

    lab.container_uses(950 * MIB);
    let error = match tokio::time::timeout(Duration::from_secs(10), bundling).await {
        Ok(result) => result.unwrap().unwrap_err(),
        Err(_) => panic!("the bundle was not stopped"),
    };
    lab.container_uses(500 * MIB);
    settle().await;
    assert_eq!(error.code, "DENO_BUNDLE_MEMORY", "{error}");
    assert!(error.message.contains("container"), "{error}");
    let bundler = fs::read_to_string(&marker).unwrap();
    assert!(!Path::new("/proc").join(bundler.trim()).exists());
    assert!(lab.killed().is_empty(), "no app paid for it");
    assert_eq!(score, own_score + 500, "the kernel chooses it before EdgeR");
    assert_eq!(app.pid().await, pid);
    // The control: with no bundle, an app falls.
    lab.pressure().await;
    assert_eq!(lab.killed(), ["app"]);
}

async fn resolve_bundle(
    deno: std::path::PathBuf,
    worker: std::path::PathBuf,
) -> Result<BundleEntry, IsolationError> {
    let work = tempfile::tempdir().unwrap();
    DenoCliBundler::new(deno.to_string_lossy())
        .with_limits(BundleLimits::default())
        .resolve_bundle_entry(
            &worker,
            &worker.join("index.ts"),
            work.path(),
            Duration::from_secs(60),
        )
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_container_limit_the_guard_is_off_and_it_holds_nothing_alive() {
    let _serial = SERIAL.lock().await;
    let unlimited = tempfile::tempdir().unwrap();
    fs::write(unlimited.path().join("memory.max"), "max\n").unwrap();
    for root in [unlimited.path(), Path::new("/nonexistent")] {
        let guard = MemoryGuard::new(ContainerMemory::at(root), |_| {});
        assert!(!guard.start().unwrap());
    }

    let lab = Lab::new(1000, 100);
    let mut app = lab.app("gone", 256);
    let pid = app.pid().await;
    drop(app);
    let process = Path::new("/proc").join(pid);
    eventually("the process ends with its isolate", || !process.exists()).await;
    let guard = Arc::downgrade(&lab.guard);
    drop(lab);
    eventually("the guard ends with its owner", || {
        guard.strong_count() == 0
    })
    .await;
}
