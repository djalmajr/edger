//! Limits of the bundler (EDG-108): one bundle at a time in the whole
//! process, and every bundler subprocess bounded in time and memory.
//!
//! `deno bundle` runs esbuild as a child process and most of the memory is
//! esbuild's, so both limits act on the PROCESS GROUP: each subprocess leads
//! its own group and the whole group is killed. The memory limit is a watcher
//! of the group's resident memory (Linux `/proc`), because no kernel or
//! runtime limit does the job: `RLIMIT_AS` stops Deno from starting (V8
//! reserves about 17 GB of addresses), `RLIMIT_DATA` counts each process alone
//! and leaves `deno bundle` hanging forever when esbuild dies, the V8 heap
//! limit does not see the native memory, and `GOMEMLIMIT` is only a target for
//! the Go garbage collector. `GOMEMLIMIT` is still set, for headroom.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use edger_core::IsolationError;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::cgroup::ContainerMemory;
use crate::error::BUNDLE_PAUSE_PREFIX;

/// Time limit of ONE bundle, all of its subprocesses included.
pub const BUNDLE_TIMEOUT_VAR: &str = "EDGER_BUNDLE_TIMEOUT_MS";
/// Resident memory limit of the bundler process group.
pub const BUNDLE_MEMORY_VAR: &str = "EDGER_BUNDLE_MEMORY_MB";

const MIB: u64 = 1024 * 1024;
/// A 20 MB bundle takes 4 to 18 s (one CPU, or a busy machine).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// A 20 MB bundle peaks at 1.25 to 1.30 GB, a 40 MB one at 1.6 to 1.8 GB.
const DEFAULT_MEMORY_BYTES: u64 = 2048 * MIB;
/// `deno --version` answers in milliseconds: it never needs a bundle's time.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a running bundler is checked (exit, time, memory, stop).
const TICK: Duration = Duration::from_millis(20);
/// How long a bundle that reached its time or memory limit is refused without
/// taking the turn. It would reach the limit again, and an app that keeps being
/// requested would hold the turn most of the time, with the others failing.
/// Each further limit of the same bundle doubles it, up to `MAX_RETRY_PAUSE`.
const RETRY_PAUSE: Duration = Duration::from_secs(60);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(480);
/// Bundles whose last pause is remembered. Above it the one that is free the
/// longest (or the soonest) is forgotten, and starts again at `RETRY_PAUSE`.
const MAX_PAUSED_BUNDLES: usize = 1024;
/// How long a killed group may take to disappear before the turn is released.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// The dependency graph is parsed in THIS process, so its size is bounded too.
const MAX_STDOUT_BYTES: usize = 64 * MIB as usize;
/// What is kept of each end of a long stderr (the error is usually last).
const TEXT_EDGE_BYTES: usize = 32 * 1024;

const CODE_BUSY: &str = "DENO_BUNDLE_BUSY";
const CODE_TIMEOUT: &str = "DENO_BUNDLE_TIMEOUT";
const CODE_MEMORY: &str = "DENO_BUNDLE_MEMORY";
const CODE_STOPPED: &str = "DENO_BUNDLE_STOPPED";

/// Whether an error came from here: a limit or a stop, not a failed bundle.
pub(super) fn is_limit_error(err: &IsolationError) -> bool {
    [CODE_BUSY, CODE_TIMEOUT, CODE_MEMORY, CODE_STOPPED].contains(&err.code.as_str())
}

/// Limits applied to a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleLimits {
    /// Time limit of one bundle, all of its subprocesses included.
    pub timeout: Duration,
    /// Resident memory limit of the bundler process group (Linux only).
    pub memory_bytes: u64,
}

impl Default for BundleLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            memory_bytes: DEFAULT_MEMORY_BYTES,
        }
    }
}

impl BundleLimits {
    /// The operator's limits, read once per process. An invalid value logs a
    /// `warn` and keeps the default.
    pub fn from_env() -> Self {
        static LIMITS: OnceLock<BundleLimits> = OnceLock::new();
        *LIMITS.get_or_init(|| {
            let read =
                |name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
            let timeout = read(BUNDLE_TIMEOUT_VAR);
            let memory = read(BUNDLE_MEMORY_VAR);
            let default = Self {
                memory_bytes: default_memory_bytes(ContainerMemory::default().limit_bytes()),
                ..Self::default()
            };
            let (limits, invalid) = default.parse(timeout.as_deref(), memory.as_deref());
            for name in invalid {
                tracing::warn!(
                    var = name,
                    "invalid value (expected an integer greater than zero); using the default"
                );
            }
            limits
        })
    }

    /// These limits changed by raw values, plus the names of the invalid
    /// variables. Zero is invalid: a bundler without a limit can take EdgeR
    /// down. An empty value counts as unset.
    fn parse(self, timeout_ms: Option<&str>, memory_mb: Option<&str>) -> (Self, Vec<&'static str>) {
        let mut limits = self;
        let mut invalid = Vec::new();
        let positive = |raw: &str| raw.parse::<u64>().ok().filter(|value| *value > 0);
        if let Some(raw) = timeout_ms.map(str::trim).filter(|raw| !raw.is_empty()) {
            match positive(raw) {
                Some(ms) => limits.timeout = Duration::from_millis(ms),
                None => invalid.push(BUNDLE_TIMEOUT_VAR),
            }
        }
        if let Some(raw) = memory_mb.map(str::trim).filter(|raw| !raw.is_empty()) {
            match positive(raw).and_then(|mb| mb.checked_mul(MIB)) {
                Some(bytes) => limits.memory_bytes = bytes,
                None => invalid.push(BUNDLE_MEMORY_VAR),
            }
        }
        (limits, invalid)
    }
}

/// At most half of the container's memory, so that a bundle at its limit does
/// not take the container (EdgeR and every app) down with it.
fn default_memory_bytes(container: Option<u64>) -> u64 {
    container.map_or(DEFAULT_MEMORY_BYTES, |limit| {
        DEFAULT_MEMORY_BYTES.min((limit / 2).max(MIB))
    })
}

/// Asks a running bundle to stop when nobody can use its result anymore.
#[derive(Debug, Clone, Default)]
pub(crate) struct BundleCancel(Arc<AtomicBool>);

impl BundleCancel {
    /// Cancels when the returned guard is dropped. Harmless after the end.
    pub(crate) fn on_drop(&self) -> CancelOnDrop {
        CancelOnDrop(self.clone())
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct CancelOnDrop(BundleCancel);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Release);
    }
}

/// One bundle: whose it is, its limits and its clock.
#[derive(Debug, Clone)]
pub(super) struct BundleRun {
    app: String,
    /// What is bundled (the files of one version), to pause it after a limit.
    /// `None`: the version probe, which takes no turn.
    key: Option<String>,
    limits: BundleLimits,
    /// What sets the time limit, for the error message.
    timeout_source: &'static str,
    started: Instant,
    cancel: BundleCancel,
}

impl BundleRun {
    pub(super) fn new(worker_dir: &Path, limits: BundleLimits, cancel: BundleCancel) -> Self {
        Self {
            app: app_label(worker_dir),
            key: None,
            limits,
            timeout_source: BUNDLE_TIMEOUT_VAR,
            started: Instant::now(),
            cancel,
        }
    }

    pub(super) fn with_key(mut self, key: String) -> Self {
        self.key = Some(key);
        self
    }

    /// The error of a bundle that is paused for a limit it reached.
    fn paused(&self) -> Option<IsolationError> {
        let paused = PAUSED.lock().expect("paused bundles lock");
        paused.as_ref()?.error(self.key.as_ref()?, Instant::now())
    }

    /// The error of a limit the bundle itself reached; pauses the bundle.
    fn own_limit_error(&self, code: &str, limit: String) -> IsolationError {
        self.pausing_error(code, limit, PausedBundles::limit_reached)
    }

    fn pausing_error(
        &self,
        code: &str,
        limit: String,
        pause: impl FnOnce(&mut PausedBundles, &str, IsolationError, Instant) -> Duration,
    ) -> IsolationError {
        let pause = self.key.as_ref().map(|key| {
            let mut paused = PAUSED.lock().expect("paused bundles lock");
            let error = IsolationError::new(code, format!("{} {limit}", self.app));
            pause(paused.get_or_insert_default(), key, error, Instant::now())
        });
        self.limit_error(code, limit, pause)
    }

    /// The bundle was made: its next limit is a first one again.
    pub(super) fn succeeded(&self) {
        let mut paused = PAUSED.lock().expect("paused bundles lock");
        if let (Some(paused), Some(key)) = (paused.as_mut(), &self.key) {
            paused.0.remove(key);
        }
    }

    /// The same bundle with its clock at zero: the wait for the turn does not
    /// count toward the time limit.
    pub(super) fn start(&self) -> Self {
        Self {
            started: Instant::now(),
            ..self.clone()
        }
    }

    /// The limits of the `deno --version` probe: its own clock and at most
    /// `VERSION_PROBE_TIMEOUT`.
    pub(super) fn version_probe(&self) -> Self {
        let mut run = self.start();
        run.key = None;
        if run.limits.timeout > VERSION_PROBE_TIMEOUT {
            run.limits.timeout = VERSION_PROBE_TIMEOUT;
            run.timeout_source = "fixed limit of `deno --version`";
        }
        run
    }

    fn interrupted(&self) -> Option<IsolationError> {
        if TURN.is_closed() {
            return Some(self.stopped("EdgeR is shutting down"));
        }
        if self.cancel.is_cancelled() {
            return Some(self.stopped("the request that needed it was cancelled"));
        }
        None
    }

    fn stopped(&self, why: &str) -> IsolationError {
        IsolationError::new(
            CODE_STOPPED,
            format!("the bundle of {} was stopped: {why}", self.app),
        )
    }

    fn time_error(&self) -> IsolationError {
        self.own_limit_error(
            CODE_TIMEOUT,
            format!(
                "took longer than {} ms ({})",
                self.limits.timeout.as_millis(),
                self.timeout_source
            ),
        )
    }

    fn memory_error(&self) -> IsolationError {
        self.own_limit_error(
            CODE_MEMORY,
            format!(
                "used more than {} MB of memory ({BUNDLE_MEMORY_VAR})",
                self.limits.memory_bytes / MIB
            ),
        )
    }

    fn container_error(&self) -> IsolationError {
        self.pausing_error(
            CODE_MEMORY,
            "was stopped because the container was running out of memory".into(),
            PausedBundles::stopped_for_the_container,
        )
    }

    fn output_error(&self) -> IsolationError {
        self.own_limit_error(
            CODE_MEMORY,
            format!(
                "produced a dependency graph of more than {} MB",
                MAX_STDOUT_BYTES as u64 / MIB
            ),
        )
    }

    fn busy_error(&self, wait: Duration) -> IsolationError {
        self.limit_error(
            CODE_BUSY,
            format!(
                "waited {} ms (the worker timeout) for another bundle to finish",
                wait.as_millis()
            ),
            None,
        )
    }

    /// The error of a limit, logged with the app, the limit, the pause and the
    /// way out.
    fn limit_error(&self, code: &str, limit: String, pause: Option<Duration>) -> IsolationError {
        tracing::warn!(
            app = %self.app,
            code,
            limit = %limit,
            pause_s = pause.map_or(0, |pause| pause.as_secs()),
            "edger: the worker could not be bundled. A later request tries again: after the pause, or once a file of the app changes. To avoid bundling, deploy the server already bundled in a single file"
        );
        IsolationError::new(
            code,
            format!(
                "bundling {} {limit}; deploy the server already bundled in a single file to avoid this step",
                self.app
            ),
        )
    }
}

/// `<name>/<version>` when the version has its own directory, else the name.
fn app_label(worker_dir: &Path) -> String {
    let text = |name: Option<&std::ffi::OsStr>| {
        name.map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let name = text(worker_dir.file_name());
    let is_version = name
        .trim_start_matches('v')
        .starts_with(|first: char| first.is_ascii_digit());
    match worker_dir.parent().map(|parent| text(parent.file_name())) {
        Some(parent) if is_version && !parent.is_empty() => format!("{parent}/{name}"),
        _ => name,
    }
}

/// A bundle whose last try reached a limit.
struct Pause {
    since: Instant,
    pause: Duration,
    /// The length after the next limit of its own: longer with each one.
    next: Duration,
    /// The code of the limit, and what the app did.
    limit: IsolationError,
}

impl Pause {
    /// `None` once it is over. The entry stays, so that the next limit of the
    /// same bundle doubles the pause.
    fn left(&self, now: Instant) -> Option<Duration> {
        self.pause
            .checked_sub(now.saturating_duration_since(self.since))
            .filter(|left| !left.is_zero())
    }
}

/// The last pause of each bundle, by key (the files of one version): changed
/// files are another key. At most `MAX_PAUSED_BUNDLES`.
#[derive(Default)]
struct PausedBundles(HashMap<String, Pause>);

impl PausedBundles {
    /// Pause a bundle that reached a limit; returns for how long.
    fn limit_reached(&mut self, key: &str, limit: IsolationError, now: Instant) -> Duration {
        let pause = self.next(key);
        self.pause(key, limit, now, pause, (pause * 2).min(MAX_RETRY_PAUSE))
    }

    /// Pause a bundle that was stopped for the memory of the container, which
    /// another app may be using: the pause does not grow.
    fn stopped_for_the_container(
        &mut self,
        key: &str,
        limit: IsolationError,
        now: Instant,
    ) -> Duration {
        self.pause(key, limit, now, RETRY_PAUSE, self.next(key))
    }

    fn next(&self, key: &str) -> Duration {
        self.0.get(key).map_or(RETRY_PAUSE, |last| last.next)
    }

    fn pause(
        &mut self,
        key: &str,
        limit: IsolationError,
        now: Instant,
        pause: Duration,
        next: Duration,
    ) -> Duration {
        if !self.0.contains_key(key) && self.0.len() >= MAX_PAUSED_BUNDLES {
            let first_free = self
                .0
                .iter()
                .min_by_key(|(_, last)| last.since + last.pause)
                .map(|(key, _)| key.clone());
            if let Some(first_free) = first_free {
                self.0.remove(&first_free);
            }
        }
        let last = Pause {
            since: now,
            pause,
            next,
            limit,
        };
        self.0.insert(key.to_string(), last);
        pause
    }

    fn error(&self, key: &str, now: Instant) -> Option<IsolationError> {
        let paused = self.0.get(key)?;
        // Rounded up: a request after that many seconds is never refused.
        let seconds = paused.left(now)?.as_nanos().div_ceil(1_000_000_000);
        Some(IsolationError::new(
            &paused.limit.code,
            format!(
                "{BUNDLE_PAUSE_PREFIX}{seconds} s: {}. EdgeR tries again in {seconds} s, or once a file of the app changes; deploy the server already bundled in a single file to avoid this step",
                paused.limit.message
            ),
        ))
    }
}

/// Locked only to read or write it, never while waiting for the turn.
static PAUSED: Mutex<Option<PausedBundles>> = Mutex::new(None);

/// The turn to bundle: ONE in the whole process, whatever the app or version.
/// Closed for good by `stop_bundling`. The permit is released by its drop, so
/// an error, a panic or a cancellation gives the turn back too.
static TURN: Semaphore = Semaphore::const_new(1);
/// Bundler process groups alive right now.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

pub(super) type BundleTurn = SemaphorePermit<'static>;

/// Wait for the turn for at most `wait`; a free turn is taken even with zero.
/// A paused bundle never takes it. That is looked at after the wait too: an
/// equal bundle (uncached or bridge) may have reached the limit meanwhile.
pub(super) async fn take_turn(
    run: &BundleRun,
    wait: Duration,
) -> Result<BundleTurn, IsolationError> {
    if let Some(err) = run.paused() {
        return Err(err);
    }
    match tokio::time::timeout(wait, TURN.acquire()).await {
        Ok(Ok(turn)) => run.paused().map_or(Ok(turn), Err),
        Ok(Err(_closed)) => Err(run.stopped("EdgeR is shutting down")),
        Err(_elapsed) => Err(run.busy_error(wait)),
    }
}

struct UnparkThread(std::thread::Thread);

impl Wake for UnparkThread {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// `take_turn` for the synchronous callers (the CLI bridge), in the same
/// queue. Needs no async runtime.
pub(super) fn take_turn_blocking(
    run: &BundleRun,
    wait: Duration,
) -> Result<BundleTurn, IsolationError> {
    if let Some(err) = run.paused() {
        return Err(err);
    }
    let waker = Waker::from(Arc::new(UnparkThread(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut acquire = std::pin::pin!(TURN.acquire());
    let started = Instant::now();
    loop {
        match acquire.as_mut().poll(&mut context) {
            Poll::Ready(Ok(turn)) => return run.paused().map_or(Ok(turn), Err),
            Poll::Ready(Err(_closed)) => return Err(run.stopped("EdgeR is shutting down")),
            Poll::Pending => {}
        }
        if let Some(err) = run.interrupted() {
            return Err(err);
        }
        let left = wait.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(run.busy_error(wait));
        }
        std::thread::park_timeout(left.min(TICK));
    }
}

/// Stop bundling for good in this process: nothing new starts, whoever waits
/// for the turn fails, and the running bundler group is killed. Blocks until
/// no group is left, for at most `wait`; returns whether none is left.
#[cfg(feature = "deno")]
pub fn stop_bundling(wait: Duration) -> bool {
    TURN.close();
    let started = Instant::now();
    while RUNNING.load(Ordering::SeqCst) > 0 {
        if started.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

struct RunningGuard {
    evicted: Arc<AtomicBool>,
}

impl RunningGuard {
    fn new(run: &BundleRun) -> Self {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        let evicted = Arc::new(AtomicBool::new(false));
        if run.key.is_some() {
            *EVICTABLE.lock().expect("running bundle lock") = Some(Arc::clone(&evicted));
        }
        Self { evicted }
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut evictable = EVICTABLE.lock().expect("running bundle lock");
        if evictable
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(running, &self.evicted))
        {
            *evictable = None;
        }
        drop(evictable);
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The subprocess of the one bundle that has the turn (EDG-111). Set to `true`
/// to stop it; `None` when there is none. A version probe is not here.
static EVICTABLE: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// A bundle told to stop because the container is running out of memory.
#[cfg(feature = "multiproc")]
pub(crate) struct EvictedBundle(std::sync::Weak<AtomicBool>);

#[cfg(feature = "multiproc")]
impl EvictedBundle {
    /// Its process group is gone, and the memory with it.
    pub(crate) fn is_gone(&self) -> bool {
        self.0.strong_count() == 0
    }
}

/// Stop the running bundle, if there is one, to free memory of the container.
#[cfg(feature = "multiproc")]
pub(crate) fn evict_running_bundle() -> Option<EvictedBundle> {
    let evictable = EVICTABLE.lock().expect("running bundle lock");
    let running = evictable.as_ref()?;
    running.store(true, Ordering::Release);
    Some(EvictedBundle(Arc::downgrade(running)))
}

pub(super) enum RunError {
    Spawn(io::Error),
    /// A limit was reached or the bundle was stopped: final, never retried
    /// within the same bundle.
    Limit(IsolationError),
}

/// The stdout of a subprocess for an error message: both ends of a long one.
/// (The stderr is already cut while it is read.)
pub(super) fn output_text(bytes: &[u8]) -> String {
    if bytes.len() <= 2 * TEXT_EDGE_BYTES {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    format!(
        "{}\n... {} bytes omitted ...\n{}",
        String::from_utf8_lossy(&bytes[..TEXT_EDGE_BYTES]),
        bytes.len() - 2 * TEXT_EDGE_BYTES,
        String::from_utf8_lossy(&bytes[bytes.len() - TEXT_EDGE_BYTES..])
    )
}

/// Keeps the first bytes and a sliding window of the last ones.
#[derive(Default)]
struct Edges {
    head: Vec<u8>,
    tail: Vec<u8>,
    omitted: usize,
}

impl Edges {
    fn push(&mut self, mut bytes: &[u8]) {
        let room = TEXT_EDGE_BYTES - self.head.len();
        let (first, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(first);
        bytes = rest;
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > 4 * TEXT_EDGE_BYTES {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let excess = self.tail.len().saturating_sub(TEXT_EDGE_BYTES);
        self.tail.drain(..excess);
        self.omitted += excess;
    }

    fn finish(mut self) -> Vec<u8> {
        self.trim();
        if self.omitted > 0 {
            self.head.extend_from_slice(
                format!("\n... {} bytes omitted ...\n", self.omitted).as_bytes(),
            );
        }
        self.head.append(&mut self.tail);
        self.head
    }
}

/// Run one bundler subprocess to its end, within the limits of `run`. On every
/// way out, a panic included, no process of its group is left.
#[cfg(unix)]
pub(super) fn run_bounded(command: &mut Command, run: &BundleRun) -> Result<Output, RunError> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    // Counted BEFORE the check: `stop_bundling` closes the turn and then
    // counts, so a group it does not see is never started.
    let running = RunningGuard::new(run);
    if let Some(err) = run.interrupted() {
        return Err(RunError::Limit(err));
    }
    if run.started.elapsed() >= run.limits.timeout {
        return Err(RunError::Limit(run.time_error()));
    }
    if std::env::var_os("GOMEMLIMIT").is_none() {
        // esbuild collects garbage earlier: about 250 MB less for a 20 MB
        // bundle, with the same output.
        command.env("GOMEMLIMIT", (run.limits.memory_bytes / 4).to_string());
    }
    crate::lifetime::end_with_this_thread(command);
    let child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(RunError::Spawn)?;
    // esbuild, which it starts later, inherits it.
    crate::oom::prefer_for_oom_kill(child.id());
    let mut group = Group { child, ended: None };
    let mut stdout = group.child.stdout.take().map(Pipe::new).transpose();
    let mut stderr = group.child.stderr.take().map(Pipe::new).transpose();
    let (Ok(Some(out_pipe)), Ok(Some(err_pipe))) = (&mut stdout, &mut stderr) else {
        return Err(RunError::Spawn(io::Error::other(
            "the bundler output pipes are not available",
        )));
    };

    let mut out = Vec::new();
    let mut err = Edges::default();
    let mut sampled: Option<Instant> = None;
    // Leaving this loop with an error drops `group`, which kills it.
    loop {
        wait_readable(out_pipe, err_pipe);
        // Looked at BEFORE the read, so the last output is never lost.
        let status = if group.leader_exited() {
            // A process the leader left behind must not outlive it.
            Some(group.end().map_err(RunError::Spawn)?)
        } else {
            None
        };
        out_pipe.read_available(|bytes| out.extend_from_slice(bytes));
        err_pipe.read_available(|bytes| err.push(bytes));
        if out.len() > MAX_STDOUT_BYTES {
            return Err(RunError::Limit(run.output_error()));
        }
        if let Some(status) = status {
            return Ok(Output {
                status,
                stdout: out,
                stderr: err.finish(),
            });
        }
        if let Some(err) = run.interrupted() {
            return Err(RunError::Limit(err));
        }
        if running.evicted.load(Ordering::Acquire) {
            return Err(RunError::Limit(run.container_error()));
        }
        if run.started.elapsed() >= run.limits.timeout {
            return Err(RunError::Limit(run.time_error()));
        }
        if sampled.is_none_or(|last| last.elapsed() >= TICK) {
            sampled = Some(Instant::now());
            if group_usage(group.id()).memory_bytes > run.limits.memory_bytes {
                return Err(RunError::Limit(run.memory_error()));
            }
        }
    }
}

/// The process backends are Unix only; without process groups the limits
/// cannot be kept, so nothing is started.
#[cfg(not(unix))]
pub(super) fn run_bounded(_command: &mut Command, _run: &BundleRun) -> Result<Output, RunError> {
    Err(RunError::Spawn(io::Error::new(
        io::ErrorKind::Unsupported,
        "bundling needs Unix process groups",
    )))
}

/// A bundler subprocess and everything it started (its process group).
#[cfg(unix)]
struct Group {
    child: std::process::Child,
    ended: Option<std::process::ExitStatus>,
}

#[cfg(unix)]
impl Group {
    fn id(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    /// Whether the leader exited, WITHOUT reaping it: while it is a zombie its
    /// id cannot be reused, so the group signal can only reach our processes.
    fn leader_exited(&self) -> bool {
        // SAFETY: `info` is a plain C struct that `waitid` fills in.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            libc::waitid(libc::P_PID, self.child.id(), &mut info, options) == 0
                && info.si_pid() != 0
        }
    }

    /// Kill the whole group, wait (bounded) until its memory is gone and reap
    /// the leader. Idempotent.
    fn end(&mut self) -> io::Result<std::process::ExitStatus> {
        if let Some(status) = self.ended {
            return Ok(status);
        }
        let started = Instant::now();
        loop {
            // SAFETY: a signal to the group led by our not yet reaped child.
            unsafe { libc::kill(-self.id(), libc::SIGKILL) };
            if group_usage(self.id()).alive == 0 || started.elapsed() >= KILL_WAIT {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let status = self.child.wait()?;
        self.ended = Some(status);
        Ok(status)
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct GroupUsage {
    /// Members that are not zombies.
    alive: usize,
    /// Resident plus swapped memory of all of them.
    memory_bytes: u64,
}

/// Usage of a process group, from `/proc`. The members are found by group and
/// not by parent: a child whose parent died still counts.
#[cfg(target_os = "linux")]
fn group_usage(group: libc::pid_t) -> GroupUsage {
    let mut usage = GroupUsage::default();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return usage;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        // SAFETY: no memory is involved; an ended pid returns -1.
        if unsafe { libc::getpgid(pid) } != group {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        usage.add_process(&status);
    }
    usage
}

#[cfg(target_os = "linux")]
impl GroupUsage {
    /// Add one member, from its `/proc/<pid>/status`.
    fn add_process(&mut self, status: &str) {
        let mut zombie = false;
        for line in status.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key {
                "State" => zombie = value.starts_with(['Z', 'X']),
                "VmRSS" | "VmSwap" => {
                    let kib = value
                        .split_whitespace()
                        .next()
                        .and_then(|kib| kib.parse::<u64>().ok())
                        .unwrap_or(0);
                    self.memory_bytes = self.memory_bytes.saturating_add(kib * 1024);
                }
                _ => {}
            }
        }
        self.alive += usize::from(!zombie);
    }
}

/// Without `/proc` (macOS, development only) the memory limit is not enforced;
/// the time limit, the turn and the group kill are.
#[cfg(all(unix, not(target_os = "linux")))]
fn group_usage(_group: libc::pid_t) -> GroupUsage {
    GroupUsage::default()
}

/// A non-blocking output pipe: a process that keeps it open can never hold
/// the reader.
#[cfg(unix)]
struct Pipe<R> {
    source: Option<R>,
}

#[cfg(unix)]
impl<R: Read + std::os::fd::AsRawFd> Pipe<R> {
    fn new(source: R) -> io::Result<Self> {
        let fd = source.as_raw_fd();
        // SAFETY: `fd` is open and owned by `source`.
        let done = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
        };
        if !done {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            source: Some(source),
        })
    }

    /// Read what is there now, bounded: a process that never stops writing
    /// must not keep the limits from being checked.
    fn read_available(&mut self, mut sink: impl FnMut(&[u8])) {
        let mut buffer = [0_u8; 64 * 1024];
        for _ in 0..32 {
            let Some(source) = self.source.as_mut() else {
                return;
            };
            match source.read(&mut buffer) {
                Ok(0) => self.source = None,
                Ok(count) => sink(&buffer[..count]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => self.source = None,
            }
        }
    }

    fn poll_fd(&self) -> libc::pollfd {
        libc::pollfd {
            // A negative descriptor is ignored by `poll`.
            fd: self.source.as_ref().map_or(-1, |source| source.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        }
    }
}

/// Sleep until there is output to read, or one tick.
#[cfg(unix)]
fn wait_readable<A, B>(first: &Pipe<A>, second: &Pipe<B>)
where
    A: Read + std::os::fd::AsRawFd,
    B: Read + std::os::fd::AsRawFd,
{
    let mut fds = [first.poll_fd(), second.poll_fd()];
    // SAFETY: `fds` is a valid array of two entries for the whole call.
    unsafe { libc::poll(fds.as_mut_ptr(), 2, TICK.as_millis() as libc::c_int) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_or_zero_limits_keep_the_default_and_name_the_variable() {
        let default = BundleLimits::default();
        assert_eq!(default.parse(None, None), (default, vec![]));
        assert_eq!(default.parse(Some(" "), Some("")), (default, vec![]));
        for raw in ["0", "-1", "abc", "1.5", "2048MB", "99999999999999999999999"] {
            assert_eq!(
                default.parse(Some(raw), Some(raw)),
                (default, vec![BUNDLE_TIMEOUT_VAR, BUNDLE_MEMORY_VAR]),
                "{raw}"
            );
        }
        // Fits in u64 as megabytes, not as bytes.
        assert_eq!(
            default.parse(None, Some("18446744073709551615")).1,
            vec![BUNDLE_MEMORY_VAR]
        );
        let (limits, invalid) = default.parse(Some(" 1500 "), Some("300"));
        assert_eq!(limits.timeout, Duration::from_millis(1500));
        assert_eq!(limits.memory_bytes, 314_572_800);
        assert!(invalid.is_empty());
    }

    /// The N of `tries again in N s`; `None` when the bundle is not paused.
    fn seconds_left(paused: &PausedBundles, key: &str, now: Instant) -> Option<u64> {
        let message = paused.error(key, now)?.message;
        let (_, rest) = message.split_once("tries again in ").unwrap();
        Some(rest.split_once(" s").unwrap().0.parse().unwrap())
    }

    #[test]
    fn each_limit_in_a_row_doubles_the_pause_up_to_eight_minutes() {
        let mut paused = PausedBundles::default();
        let mut now = Instant::now();
        for expected in [60, 120, 240, 480, 480, 480] {
            let limit = IsolationError::new(CODE_TIMEOUT, "shop/1.0.0 took long");
            let pause = paused.limit_reached("shop", limit, now);
            assert_eq!(pause, Duration::from_secs(expected));
            let left = |after: Duration| seconds_left(&paused, "shop", now + after);
            assert_eq!(left(Duration::ZERO), Some(expected));
            assert_eq!(left(Duration::from_millis(1)), Some(expected));
            assert_eq!(left(Duration::from_secs(1)), Some(expected - 1));
            // To the last moment, and not one more.
            assert_eq!(left(pause - Duration::from_nanos(1)), Some(1));
            assert_eq!(left(pause), None);
            assert_eq!(seconds_left(&paused, "other", now), None);
            // However long nobody asks for it, the next limit is one more.
            now += pause + Duration::from_secs(3600);
        }
    }

    #[test]
    fn a_stop_for_the_container_pauses_a_minute_and_neither_grows_nor_forgets() {
        let limit = || IsolationError::new(CODE_MEMORY, "limit");
        let seconds = |pause: Duration| pause.as_secs();
        let now = Instant::now();
        let mut paused = PausedBundles::default();
        for _ in 0..3 {
            let pause = paused.stopped_for_the_container("shop", limit(), now);
            assert_eq!(seconds(pause), 60);
            assert!(paused.error("shop", now).is_some());
        }
        assert_eq!(seconds(paused.limit_reached("shop", limit(), now)), 60);
        assert_eq!(seconds(paused.limit_reached("shop", limit(), now)), 120);
        let pause = paused.stopped_for_the_container("shop", limit(), now);
        assert_eq!(seconds(pause), 60);
        assert_eq!(seconds(paused.limit_reached("shop", limit(), now)), 240);
    }

    #[test]
    fn the_paused_bundles_are_bounded_and_the_first_one_free_is_forgotten() {
        let limit = || IsolationError::new(CODE_MEMORY, "limit");
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut paused = PausedBundles::default();
        // The oldest of all, but with the longest pause.
        paused.limit_reached("long", limit(), at(0));
        paused.limit_reached("long", limit(), at(0));
        for app in 1..1024 {
            paused.limit_reached(&format!("app-{app}"), limit(), at(app));
        }
        assert_eq!(paused.0.len(), 1024);
        // One that is there already takes no place.
        paused.limit_reached("app-2", limit(), at(1024));
        assert_eq!(paused.0.len(), 1024);
        assert!(paused.error("app-1", at(1024)).is_some());

        for app in 1024..3000 {
            paused.limit_reached(&format!("app-{app}"), limit(), at(app));
            assert_eq!(paused.0.len(), 1024);
            assert!(paused.error("long", at(app)).is_some());
        }
        assert!(paused.error("app-1", at(1024)).is_none());
        assert!(paused.error("app-2999", at(3000)).is_some());
    }

    /// A worker directory and a fake `deno` whose `bundle` hangs while the file
    /// `hang` exists, and counts itself in `calls`.
    #[cfg(all(target_os = "linux", feature = "multiproc"))]
    struct Lab {
        root: tempfile::TempDir,
        app: &'static str,
    }

    #[cfg(all(target_os = "linux", feature = "multiproc"))]
    impl Lab {
        fn new(app: &'static str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let lab = Self { root, app };
            std::fs::create_dir_all(lab.worker()).unwrap();
            std::fs::write(lab.worker().join("lib.ts"), "export const a = 1;\n").unwrap();
            std::fs::write(lab.worker().join("index.ts"), "import './lib.ts';\n").unwrap();
            let script = r#"#!/bin/sh
case "$1" in
  --version) echo "deno 9.9.9 (fake)"; exit 0 ;;
  info) printf '{"roots":[],"modules":[]}'; exit 0 ;;
esac
echo call >> ROOT/calls
[ -f ROOT/hang ] && exec sleep 300
while [ "$#" -gt 1 ]; do [ "$1" = "--output" ] && out="$2"; shift; done
echo 'const bundled = true;' > "$out"
"#
            .replace("ROOT", &lab.root.path().display().to_string());
            std::fs::write(lab.deno(), script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(lab.deno(), mode).unwrap();
            lab
        }

        fn worker(&self) -> std::path::PathBuf {
            self.root.path().join(self.app)
        }

        fn deno(&self) -> std::path::PathBuf {
            self.root.path().join("deno")
        }

        fn hang(&self, hangs: bool) {
            let marker = self.root.path().join("hang");
            if hangs {
                std::fs::write(marker, "").unwrap();
            } else {
                std::fs::remove_file(marker).unwrap();
            }
        }

        fn edit(&self) {
            let lib = self.worker().join("lib.ts");
            let source = std::fs::read_to_string(&lib).unwrap();
            std::fs::write(lib, format!("{source}// edited\n")).unwrap();
        }

        fn bundles(&self) -> usize {
            std::fs::read_to_string(self.root.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .count()
        }

        /// What a new process of the app does.
        async fn resolve(&self) -> Result<(), IsolationError> {
            // `hang` with a text: it hangs, and its own limit is far away.
            let hang = std::fs::read_to_string(self.root.path().join("hang"));
            let at_its_limit = hang.is_ok_and(|text| text.is_empty());
            let limits = BundleLimits {
                timeout: Duration::from_millis(if at_its_limit { 400 } else { 30_000 }),
                ..BundleLimits::default()
            };
            crate::DenoCliBundler::new(self.deno().to_string_lossy())
                .with_limits(limits)
                .resolve_bundle_entry(
                    &self.worker(),
                    &self.worker().join("index.ts"),
                    self.root.path(),
                    Duration::from_secs(60),
                )
                .await
                .map(|_| ())
        }

        async fn error(&self) -> IsolationError {
            self.resolve().await.expect_err("a limit or its pause")
        }

        /// Move the end of the app's last pause to `left` from now. Returns
        /// the length it had, in seconds.
        fn move_end_of_pause(&self, left: Duration) -> u64 {
            let mut paused = PAUSED.lock().unwrap();
            let app = format!("{} ", self.app);
            let pause = (paused.as_mut().unwrap().0.values_mut())
                .filter(|pause| pause.limit.message.starts_with(&app))
                .max_by_key(|pause| pause.since)
                .expect("a pause of the app");
            pause.since = (Instant::now() + left).checked_sub(pause.pause).unwrap();
            pause.pause.as_secs()
        }
    }

    /// The whole way of a new process, with the clock of the pause moved.
    #[cfg(all(target_os = "linux", feature = "multiproc"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_pause_of_an_app_doubles_and_starts_again_after_a_success_or_an_edit() {
        let lab = Lab::new("doubling-app");
        lab.hang(true);
        let mut bundles = 0;
        for expected in [60, 120, 240, 480, 480] {
            let err = lab.error().await;
            assert_eq!(err.code, CODE_TIMEOUT);
            assert!(!crate::is_bundle_pause(&err), "the limit itself: {err}");
            bundles += 1;
            assert_eq!(lab.bundles(), bundles);
            let paused = lab.error().await;
            assert!(crate::is_bundle_pause(&paused), "{paused}");
            assert_eq!(lab.bundles(), bundles, "a pause starts nothing");
            assert_eq!(lab.move_end_of_pause(Duration::ZERO), expected);
        }

        // Edited: another bundle, with the first pause, whatever came before.
        lab.edit();
        assert!(!crate::is_bundle_pause(&lab.error().await));
        assert_eq!(lab.move_end_of_pause(Duration::ZERO), 60);
        assert!(!crate::is_bundle_pause(&lab.error().await));
        assert_eq!(lab.move_end_of_pause(Duration::from_secs(30)), 120);
        // Edited in the middle of a pause: free at once.
        lab.edit();
        assert!(!crate::is_bundle_pause(&lab.error().await));
        assert_eq!(lab.move_end_of_pause(Duration::ZERO), 60);

        // Bundled: the same files start again at the first pause.
        lab.hang(false);
        lab.resolve().await.expect("it fits now");
        std::fs::remove_dir_all(lab.worker().join(".edger-bundle-cache")).unwrap();
        lab.hang(true);
        assert!(!crate::is_bundle_pause(&lab.error().await));
        assert_eq!(lab.move_end_of_pause(Duration::ZERO), 60);
    }

    /// The same way, with the bundle stopped for the memory of the container.
    #[cfg(all(target_os = "linux", feature = "multiproc"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bundle_stopped_for_the_container_waits_a_minute_and_does_not_count() {
        let lab = Arc::new(Lab::new("evicted-app"));
        for (evicted, expected) in [
            (true, 60),
            (true, 60),
            (false, 60),
            (false, 120),
            (true, 60),
            (false, 240),
        ] {
            let hang = if evicted { "far from its limit" } else { "" };
            std::fs::write(lab.root.path().join("hang"), hang).unwrap();
            let before = lab.bundles();
            let visitor = Arc::clone(&lab);
            let visit = tokio::spawn(async move { visitor.error().await });
            if evicted {
                while lab.bundles() == before {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                assert!(evict_running_bundle().is_some());
            }
            let err = visit.await.unwrap();
            let stopped = err.message.contains("container was running out of memory");
            assert_eq!(stopped, evicted, "{err}");
            assert!(crate::is_bundle_pause(&lab.error().await));
            assert_eq!(lab.move_end_of_pause(Duration::ZERO), expected, "{err}");
        }
    }

    /// Together at the end of a pause, with and without the shared cache.
    #[cfg(all(target_os = "linux", feature = "multiproc"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn only_one_of_the_requests_at_the_end_of_a_pause_bundles() {
        for (app, cached) in [("cached-app", true), ("uncached-app", false)] {
            let lab = Lab::new(app);
            if !cached {
                // A file where the cache directory goes.
                std::fs::write(lab.worker().join(".edger-bundle-cache"), "").unwrap();
            }
            lab.hang(true);
            lab.error().await;
            lab.move_end_of_pause(Duration::ZERO);
            let (a, b, c) = tokio::join!(lab.error(), lab.error(), lab.error());
            assert_eq!(lab.bundles(), 2, "{app}: {a} / {b} / {c}");
            assert_eq!(lab.move_end_of_pause(Duration::ZERO), 120, "{app}: once");
        }
    }

    #[test]
    fn a_paused_answer_says_what_happened_when_it_tries_again_and_the_way_out() {
        let run = BundleRun::new(
            Path::new("/data/private/shop/1.2.0"),
            BundleLimits::default(),
            BundleCancel::default(),
        )
        .with_key("a-paused-answer".into());
        type Limit = fn(&BundleRun) -> IsolationError;
        let limits: [(Limit, &str); 4] = [
            (BundleRun::time_error, "took longer than 120000 ms"),
            (BundleRun::memory_error, "used more than 2048 MB of memory"),
            (
                BundleRun::container_error,
                "container was running out of memory",
            ),
            (
                BundleRun::output_error,
                "dependency graph of more than 64 MB",
            ),
        ];
        for (limit, part) in limits {
            let limit = limit(&run);
            assert!(limit.message.contains(part), "{limit}");
            assert!(!crate::is_bundle_pause(&limit), "{limit}");
            let answer = take_turn_blocking(&run, Duration::ZERO).err().unwrap();
            assert!(crate::is_bundle_pause(&answer), "{answer}");
            assert_eq!(answer.code, limit.code);
            for part in [
                part,
                "shop/1.2.0",
                "paused",
                "tries again in ",
                "single file",
            ] {
                assert!(answer.message.contains(part), "{part}: {answer}");
            }
            assert!(!answer.message.contains("private"), "{answer}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_usage_of_a_group_adds_resident_and_swapped_memory() {
        let mut usage = GroupUsage::default();
        usage.add_process("Name:\tdeno\nState:\tS (sleeping)\nVmSize:\t 9000 kB\nVmRSS:\t   1000 kB\nVmSwap:\t    24 kB\n");
        usage.add_process("Name:\tesbuild\nState:\tZ (zombie)\n");
        assert_eq!((usage.alive, usage.memory_bytes), (1, 1_048_576));
    }

    #[test]
    fn the_default_memory_limit_leaves_half_of_a_small_container() {
        assert_eq!(default_memory_bytes(None), 2_147_483_648);
        assert_eq!(default_memory_bytes(Some(536_870_912)), 268_435_456);
        assert_eq!(default_memory_bytes(Some(4_294_967_296)), 2_147_483_648);
        // cgroup v1 writes a huge number for "no limit".
        assert_eq!(default_memory_bytes(Some(u64::MAX)), 2_147_483_648);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_panic_gives_the_turn_back_and_kills_the_group() {
        use std::os::unix::process::CommandExt;
        let run = BundleRun::new(
            Path::new("app"),
            BundleLimits::default(),
            BundleCancel::default(),
        );
        let wait = Duration::from_secs(60);
        let (sender, receiver) = std::sync::mpsc::channel();
        let panicking = {
            let run = run.clone();
            std::thread::spawn(move || {
                let _turn = take_turn_blocking(&run, wait).unwrap();
                let child = Command::new("sleep").arg("300").process_group(0).spawn();
                let group = Group {
                    child: child.unwrap(),
                    ended: None,
                };
                sender.send(group.id()).unwrap();
                panic!("expected by the test");
            })
        };
        let group = receiver.recv().unwrap();
        assert!(panicking.join().is_err());
        assert_eq!(group_usage(group).alive, 0);
        drop(take_turn_blocking(&run, wait).expect("the turn is free again"));
    }

    #[test]
    fn a_long_stderr_keeps_both_ends_only() {
        let mut edges = Edges::default();
        edges.push(b"first line\n");
        for _ in 0..1000 {
            edges.push(&[b'x'; 10_000]);
        }
        edges.push(b"\nerror: last line");
        let text = String::from_utf8(edges.finish()).unwrap();
        assert!(text.starts_with("first line\n"));
        assert!(text.ends_with("error: last line"));
        assert!(text.contains("bytes omitted"));
        assert!(text.len() < 70_000, "{}", text.len());

        let mut short = Edges::default();
        short.push(b"error: ");
        short.push(b"plain");
        assert_eq!(short.finish(), b"error: plain");
    }

    #[test]
    fn the_app_label_names_the_app_when_the_directory_is_a_version() {
        assert_eq!(app_label(Path::new("/w/shop/1.2.0")), "shop/1.2.0");
        assert_eq!(app_label(Path::new("/w/shop/v2")), "shop/v2");
        assert_eq!(app_label(Path::new("/w/shop@1.2.0")), "shop@1.2.0");
        assert_eq!(app_label(Path::new("/w/vitrine")), "vitrine");
    }
}
