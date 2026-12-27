//! Memory of the app processes (EDG-111).
//!
//! Each process has its own monitor, which kills it at `memoryMb`. The
//! [`MemoryGuard`] protects the container: close to the container's limit the
//! kernel would kill EdgeR with every app, so the guard stops ONE app process
//! first, waits for its memory to be released and looks again.
//!
//! Every signal goes through [`WatchedProcess`], under one lock with the end of
//! the process: a process has one reason for its death, and a signal never
//! reaches a PID that the system gave to another process.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use edger_core::IsolationError;
use tokio::process::Child;
use tokio::sync::Notify;

use crate::cgroup::{ContainerMemory, ContainerUsage};
use crate::deno_bundle::{evict_running_bundle, EvictedBundle};
use crate::error::{CONTAINER_MEMORY_CODE, MEMORY_LIMIT_CODE};
use crate::limits::{
    monitor_process, LimitBreach, ProcFsSampler, ProcessSampler, ProcessUsage, ResourceLimits,
};
use crate::multiproc::ConsoleLogContext;

const MIB: u64 = 1024 * 1024;
/// How often a process, and the container, are looked at.
pub const CHECK_INTERVAL: Duration = Duration::from_millis(50);
/// How long a killed process may take to release its memory before another one
/// can be chosen.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
/// How long the guard remembers a kill to tell who fills the memory.
const HISTORY_WINDOW: Duration = Duration::from_secs(60 * 60);
/// How long after an app is back its usage becomes its reference: what it adds
/// after that is growth, unless it turns out to be the rest of a load.
const SETTLE: Duration = Duration::from_secs(1);
/// The load ended when, for this long, the usage does not rise more than
/// `STILL_RISE`. The reference is then corrected, once.
const STILL_FOR: Duration = Duration::from_secs(2);
const STILL_RISE: u64 = 8 * MIB;
/// The load has to end, with the time it is still included, before this. A leak
/// that grows for longer and then stops is not taken for a load.
const LOAD_LIMIT: Duration = Duration::from_secs(10);
/// How often to look at an app that fell, until its load ends.
const BACK_CHECK: Duration = Duration::from_millis(250);
/// What an app that came after the first kill of the window may use before it
/// counts as growing.
const START_ALLOWANCE: u64 = 128 * MIB;
/// Which limit killed the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryKillCause {
    /// Its own `memoryMb`.
    Worker,
    /// The memory of the container, at this usage.
    Container(ContainerUsage),
}

impl MemoryKillCause {
    pub fn label(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Container(_) => "container",
        }
    }
}

/// One app process killed for its memory.
#[derive(Debug, Clone)]
pub struct MemoryKill {
    pub owner: ConsoleLogContext,
    pub process_id: String,
    pub used_bytes: u64,
    /// The limit of the process (`memoryMb`).
    pub limit_bytes: u64,
    pub cause: MemoryKillCause,
}

impl MemoryKill {
    /// For whoever calls or owns the app: nothing about the container's size.
    pub fn message(&self) -> String {
        let used = self.used_bytes.div_ceil(MIB);
        let limit = self.limit_bytes / MIB;
        match self.cause {
            MemoryKillCause::Worker => format!(
                "the process of this app was stopped: it used {used} MB of memory and its limit is {limit} MB; raise memoryMb in the manifest or reduce the memory the app uses"
            ),
            MemoryKillCause::Container(_) => format!(
                "the server was running out of memory and the process of this app was stopped to make room (it used {used} MB and its limit is {limit} MB); the request can be repeated, and the operator should look at the log of the server"
            ),
        }
    }

    fn error(&self) -> IsolationError {
        let code = match self.cause {
            MemoryKillCause::Worker => MEMORY_LIMIT_CODE,
            MemoryKillCause::Container(_) => CONTAINER_MEMORY_CODE,
        };
        IsolationError::new(code, self.message())
    }

    fn log(&self) {
        let container = match self.cause {
            MemoryKillCause::Worker => None,
            MemoryKillCause::Container(usage) => Some(usage),
        };
        tracing::warn!(
            worker = %self.owner.worker,
            version = %self.owner.version,
            process_id = %self.process_id,
            code = MEMORY_LIMIT_CODE,
            cause = self.cause.label(),
            used_mb = self.used_bytes.div_ceil(MIB),
            limit_mb = self.limit_bytes / MIB,
            container_used_mb = container.map(|usage| usage.used_bytes / MIB),
            container_limit_mb = container.map(|usage| usage.limit_bytes / MIB),
            "edger: an app process was killed for its memory. With the cause `worker`, raise memoryMb in the manifest or reduce the memory the app uses; with `container`, the apps do not fit in the memory of the container"
        );
    }
}

type KillObserver = Arc<dyn Fn(&MemoryKill) + Send + Sync>;

enum ProcessState {
    Running,
    /// We killed it; the reason, when it was memory.
    Killed(Option<MemoryKill>),
    /// Its owner let it go: from here on the PID may belong to another process.
    Released,
}

/// A child process of ours that may be killed for its memory.
struct WatchedProcess {
    pid: u32,
    process_id: String,
    owner: ConsoleLogContext,
    limit_bytes: Option<u64>,
    state: Mutex<ProcessState>,
    killed: Notify,
    observer: Option<KillObserver>,
}

impl WatchedProcess {
    fn state(&self) -> std::sync::MutexGuard<'_, ProcessState> {
        self.state.lock().expect("watched process lock")
    }

    /// Kill it, once, unless it already ended by itself.
    fn kill(&self, memory: Option<(u64, MemoryKillCause)>) -> bool {
        let mut state = self.state();
        if !matches!(*state, ProcessState::Running) || has_exited(self.pid) {
            return false;
        }
        // SAFETY: our child. `Released` comes before it is reaped, under this
        // same lock, so the PID is still its own.
        unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        let kill = memory.map(|(used_bytes, cause)| MemoryKill {
            owner: self.owner.clone(),
            process_id: self.process_id.clone(),
            used_bytes,
            limit_bytes: self.limit_bytes.unwrap_or_default(),
            cause,
        });
        *state = ProcessState::Killed(kill.clone());
        drop(state);
        self.killed.notify_one();
        if let Some(kill) = kill {
            kill.log();
            if let Some(observer) = &self.observer {
                observer(&kill);
            }
        }
        true
    }

    /// Whether its memory is back in the system.
    fn is_gone(&self) -> bool {
        let state = self.state();
        matches!(*state, ProcessState::Released) || has_exited(self.pid)
    }
}

/// Whether our child ended, WITHOUT reaping it (that belongs to its owner).
fn has_exited(pid: u32) -> bool {
    // SAFETY: `info` is a plain C struct that `waitid` fills in.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) != 0 || info.si_pid() != 0
    }
}

/// The watch of one process. Dropped BEFORE the child, which only then can be
/// reaped: the monitor stops and no signal is sent anymore.
struct MemoryWatch {
    process: Arc<WatchedProcess>,
    monitor: tokio::task::JoinHandle<()>,
}

impl Drop for MemoryWatch {
    fn drop(&mut self) {
        self.monitor.abort();
        *self.process.state() = ProcessState::Released;
    }
}

/// An app process with its watch, in the order they have to be dropped.
pub(crate) struct WatchedChild {
    watch: Option<MemoryWatch>,
    child: Child,
}

impl Deref for WatchedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for WatchedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl WatchedChild {
    pub(crate) fn unwatched(child: Child) -> Self {
        Self { watch: None, child }
    }

    /// Watch `child` against its own limits and, with a guard, against the
    /// limit of the container.
    pub(crate) fn watch(
        child: Child,
        process_id: &str,
        owner: ConsoleLogContext,
        limits: ResourceLimits,
        guard: Option<&MemoryGuard>,
    ) -> Self {
        let Some(pid) = child.id().filter(|_| limits.has_process_caps()) else {
            return Self::unwatched(child);
        };
        let process = Arc::new(WatchedProcess {
            pid,
            process_id: process_id.to_string(),
            owner,
            limit_bytes: limits.memory_mb.map(|mb| u64::from(mb) * MIB),
            state: Mutex::new(ProcessState::Running),
            killed: Notify::new(),
            observer: guard.map(|guard| Arc::clone(&guard.observer)),
        });
        if let Some(guard) = guard {
            guard.register(&process);
        }
        let monitored = Arc::clone(&process);
        let sampler = ProcFsSampler {
            cpu: limits.cpu_soft_ms.is_some() || limits.cpu_hard_ms.is_some(),
        };
        let monitor = tokio::spawn(async move {
            monitor_process(
                pid,
                limits,
                sampler,
                CHECK_INTERVAL,
                |breach| {
                    tracing::warn!("worker pid {pid} soft resource limit reached: {breach:?}");
                },
                |breach, usage: ProcessUsage| {
                    if breach == LimitBreach::HardRss {
                        monitored.kill(Some((usage.rss_bytes, MemoryKillCause::Worker)));
                    } else if monitored.kill(None) {
                        tracing::warn!(
                            "worker pid {pid} hard resource limit exceeded ({breach:?}); killed"
                        );
                    }
                },
            )
            .await;
        });
        Self {
            watch: Some(MemoryWatch { process, monitor }),
            child,
        }
    }

    /// Whether a limit killed it. It may still be waiting to be reaped.
    pub(crate) fn was_killed(&self) -> bool {
        self.watch
            .as_ref()
            .is_some_and(|watch| matches!(*watch.process.state(), ProcessState::Killed(_)))
    }

    /// The error to answer with, when the process was killed for its memory.
    pub(crate) fn memory_error(&self) -> Option<IsolationError> {
        match &*self.watch.as_ref()?.process.state() {
            ProcessState::Killed(Some(kill)) => Some(kill.error()),
            _ => None,
        }
    }

    /// Whether it ended, by itself or not. It is not reaped here.
    pub(crate) fn has_ended(&self) -> bool {
        self.child.id().is_none_or(has_exited)
    }

    /// Kill it for a reason that is not its memory. `false` when it already
    /// ended or was killed.
    pub(crate) fn kill_now(&self) -> bool {
        self.watch
            .as_ref()
            .is_some_and(|watch| watch.process.kill(None))
    }

    /// Ask it to end by itself.
    pub(crate) fn ask_to_end(&self) {
        let Some(pid) = self.child.id() else {
            return;
        };
        // SAFETY: our child, not reaped while `self.child` has a PID.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }

    /// Resolves when a limit kills the process.
    pub(crate) async fn killed(&self) {
        match &self.watch {
            Some(watch) => watch.process.killed.notified().await,
            None => std::future::pending().await,
        }
    }
}

/// (EDG-164) Another `edger` in the same container: the spare one gives its
/// memory back before the active one stops an app.
pub trait SpareMemory: Send + Sync {
    /// Whether this process is the spare one now.
    fn is_spare(&self) -> bool;
    /// End this spare process. Without any app it still holds memory.
    fn leave(&self);
    /// On the active one: whether a spare is there and on its way out. Asks for
    /// it the first time.
    fn spare_leaves(&self) -> bool;
}

/// Watches the memory of the container: one per `edger` process.
pub struct MemoryGuard {
    container: ContainerMemory,
    spare: std::sync::OnceLock<Arc<dyn SpareMemory>>,
    /// Stops the bundle of this process, whoever asked for it: a unit test must
    /// not stop the one of another test.
    evict_bundle: fn() -> Option<EvictedBundle>,
    observer: KillObserver,
    /// `Weak`: the guard never keeps a process, or its isolate, alive.
    processes: Mutex<Vec<Weak<WatchedProcess>>>,
    /// Held for one look, choice and kill included, and never while waiting.
    pressure: Mutex<Pressure>,
}

impl MemoryGuard {
    /// `observer` is called on every app process killed for its memory, by its
    /// own limit too. It must not block.
    pub fn new(
        container: ContainerMemory,
        observer: impl Fn(&MemoryKill) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            container,
            spare: std::sync::OnceLock::new(),
            evict_bundle: evict_running_bundle,
            observer: Arc::new(observer),
            processes: Mutex::new(Vec::new()),
            pressure: Mutex::default(),
        })
    }

    /// Share the container with another `edger`. Before [`Self::start`].
    pub fn share_with(&self, spare: Arc<dyn SpareMemory>) {
        let _ = self.spare.set(spare);
    }

    /// Start watching the container, on a thread of its own: a busy async
    /// runtime must not delay it. The thread ends with the guard. Without a
    /// container limit there is nothing to watch and it returns `false`.
    pub fn start(self: &Arc<Self>) -> std::io::Result<bool> {
        if self.container.limit_bytes().is_none() {
            return Ok(false);
        }
        let guard = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("edger-memory".into())
            .spawn(move || {
                while let Some(guard) = guard.upgrade() {
                    guard.check(Instant::now());
                    drop(guard);
                    std::thread::sleep(CHECK_INTERVAL);
                }
            })?;
        Ok(true)
    }

    fn register(&self, process: &Arc<WatchedProcess>) {
        let mut processes = self.processes.lock().expect("watched processes lock");
        processes.retain(|process| process.strong_count() > 0);
        processes.push(Arc::downgrade(process));
    }

    /// One look at the container. At most one process, or bundle, is stopped.
    fn check(&self, now: Instant) {
        let mut pressure = self.pressure.lock().expect("memory pressure lock");
        let pressure = &mut *pressure;
        if pressure
            .history
            .as_ref()
            .is_some_and(|history| history.is_over(now))
        {
            pressure.history = None;
        }
        if let Some(history) = &mut pressure.history {
            if history.has_to_settle(now) {
                history.settle(now, &usage_by_app(&self.candidates()));
            }
        }
        if let Some((victim, since)) = &pressure.victim {
            if victim.is_gone() || now.duration_since(*since) >= RELEASE_WAIT {
                // The kernel's count follows the end of the process: look at
                // it in the next round.
                pressure.victim = None;
            }
            return;
        }
        let Some(usage) = self.container.usage() else {
            return;
        };
        if let Some(spare) = self.spare.get().filter(|spare| spare.is_spare()) {
            if usage.above_spare_threshold() {
                pressure.victim = self.give_way(usage, spare.as_ref(), now);
            }
            return;
        }
        if !usage.above_threshold() {
            if let Some(history) = &mut pressure.history {
                history.relieved = true;
            }
            pressure.warned = false;
            return;
        }
        if self.spare.get().is_some_and(|spare| spare.spare_leaves()) {
            return;
        }
        if let Some(bundle) = (self.evict_bundle)() {
            pressure.victim = Some((Victim::Bundle(bundle), now));
            return;
        }
        let candidates = self.candidates();
        let room: u64 = candidates.iter().map(|candidate| candidate.frees).sum();
        let without_apps = ContainerUsage {
            used_bytes: usage.used_bytes.saturating_sub(room),
            ..usage
        };
        if without_apps.above_threshold() {
            if !std::mem::replace(&mut pressure.warned, true) {
                tracing::warn!(
                    container_used_mb = usage.used_bytes / MIB,
                    container_limit_mb = usage.limit_bytes / MIB,
                    apps_mb = room / MIB,
                    "edger: the container is running out of memory and stopping every app process would not make room; none is stopped"
                );
            }
            return;
        }
        let history = pressure
            .history
            .get_or_insert_with(|| History::open(now, &candidates));
        let Some(chosen) = history.choose(&candidates, usage.limit_bytes) else {
            return;
        };
        if chosen
            .process
            .kill(Some((chosen.used, MemoryKillCause::Container(usage))))
        {
            history.fell(chosen, &candidates, now);
            pressure.victim = Some((Victim::App(Arc::clone(&chosen.process)), now));
        } else if history.apps.values().all(|app| app.falls == 0) {
            // It ended by itself: the window opens with a kill.
            pressure.history = None;
        }
    }

    /// A spare process has no visit to protect: its apps go, the largest first,
    /// and then the process itself.
    fn give_way(
        &self,
        usage: ContainerUsage,
        spare: &dyn SpareMemory,
        now: Instant,
    ) -> Option<(Victim, Instant)> {
        if let Some(bundle) = (self.evict_bundle)() {
            return Some((Victim::Bundle(bundle), now));
        }
        let candidates = self.candidates();
        let Some(largest) = candidates.iter().max_by_key(|candidate| candidate.frees) else {
            spare.leave();
            return None;
        };
        largest
            .process
            .kill(Some((largest.used, MemoryKillCause::Container(usage))));
        Some((Victim::App(Arc::clone(&largest.process)), now))
    }

    /// The running processes that have a limit, with what they use now.
    fn candidates(&self) -> Vec<Candidate> {
        let processes: Vec<_> = self
            .processes
            .lock()
            .expect("watched processes lock")
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        processes
            .into_iter()
            .filter(|process| matches!(*process.state(), ProcessState::Running))
            .filter_map(|process| {
                Some(Candidate {
                    used: ProcFsSampler { cpu: false }.sample(process.pid)?.rss_bytes,
                    frees: anonymous_bytes(process.pid)?,
                    limit: process.limit_bytes?.max(1),
                    process,
                })
            })
            .filter(|candidate| candidate.used > 0)
            .collect()
    }
}

/// What the end of a process gives back for sure. The rest of its resident
/// memory is of files, which the usage of the container leaves out, or shared.
fn anonymous_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))?;
    let kib: u64 = value.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// What the guard remembers from one look to the next.
#[derive(Default)]
struct Pressure {
    /// What was stopped and has not released its memory yet, and since when.
    victim: Option<(Victim, Instant)>,
    history: Option<History>,
    warned: bool,
}

enum Victim {
    Bundle(EvictedBundle),
    App(Arc<WatchedProcess>),
}

impl Victim {
    fn is_gone(&self) -> bool {
        match self {
            Self::Bundle(bundle) => bundle.is_gone(),
            Self::App(process) => process.is_gone(),
        }
    }
}

struct Candidate {
    process: Arc<WatchedProcess>,
    used: u64,
    /// The part of `used` that the container gets back.
    frees: u64,
    limit: u64,
}

/// Namespace and name: a new version or a recycled process is the same app.
type App = (Option<String>, String);

impl Candidate {
    fn app(&self) -> App {
        let owner = &self.process.owner;
        (owner.namespace.clone(), owner.worker.clone())
    }
}

fn usage_by_app(candidates: &[Candidate]) -> HashMap<App, u64> {
    let mut apps = HashMap::new();
    for candidate in candidates {
        *apps.entry(candidate.app()).or_default() += candidate.used;
    }
    apps
}

/// Who fills the container, for `HISTORY_WINDOW` from its first kill.
///
/// The first kill follows the share of the own limit. After that, by the share
/// alone, an app with a large `memoryMb` could fill the container again and
/// again while its neighbors, closer to their small limits, die for it. So the
/// usage of each APP is compared with what it was at the first kill. That
/// reference stays the same for the whole window: a slow leak adds up in it,
/// and an app that only came back to its size shows no growth.
struct History {
    opened: Instant,
    /// The usage has been below the threshold since the first kill.
    relieved: bool,
    /// The apps of the first kill, and the ones that fell later.
    apps: HashMap<App, AppHistory>,
}

#[derive(Default, Clone, Copy)]
struct AppHistory {
    /// What the app used at the first kill of the window.
    reference: u64,
    /// The most it used when it fell.
    before_fall: u64,
    falls: u32,
    fell_at: Option<Instant>,
    /// It fell at least once for growing.
    grew: bool,
    /// Its reference since the last fall, once it is back.
    settled: Option<u64>,
    /// When to look at it again, while `settled` may change.
    look_at: Option<Instant>,
    load: Option<Load>,
}

/// The start of an app after a fall.
#[derive(Debug, Clone, Copy)]
struct Load {
    began: Instant,
    /// Since when, and from which usage, it is not rising.
    still: (Instant, u64),
}

impl AppHistory {
    /// The growth since the last fall. One that only came back stays flat after
    /// it loads, and one that leaks goes on.
    fn climb(&self, used: u64) -> u64 {
        match self.settled {
            Some(settled) => used.saturating_sub(settled),
            // It fell and was not measured since: nothing is known against it.
            None if self.falls > 0 => 0,
            None => used.saturating_sub(self.reference),
        }
    }

    /// One look at an app that fell. `used` is the sum of its processes.
    fn settle(&mut self, now: Instant, used: u64) {
        if !self.look_at.is_some_and(|at| now >= at) {
            return;
        }
        self.look_at = Some(now + BACK_CHECK);
        if used == 0 {
            // Not back yet, or it ended while it was loading.
            self.load = None;
            return;
        }
        let load = self.load.get_or_insert(Load {
            began: now,
            still: (now, used),
        });
        let loading_for = now.duration_since(load.began);
        let (since, from) = load.still;
        if loading_for >= SETTLE && self.settled.is_none() {
            self.settled = Some(used);
        }
        if loading_for >= LOAD_LIMIT {
            self.look_at = None;
        } else if used > from + STILL_RISE {
            load.still = (now, used);
        } else if now.duration_since(since) >= STILL_FOR {
            // A slow leak also ends here. It keeps the reference it has.
            if self.settled.is_some_and(|had| used > had + STILL_RISE) {
                self.settled = Some(used);
            }
            self.look_at = None;
        }
    }
}

impl History {
    fn open(now: Instant, candidates: &[Candidate]) -> Self {
        let app = |(app, reference)| {
            let history = AppHistory {
                reference,
                ..AppHistory::default()
            };
            (app, history)
        };
        Self {
            opened: now,
            relieved: false,
            apps: usage_by_app(candidates).into_iter().map(app).collect(),
        }
    }

    fn is_over(&self, now: Instant) -> bool {
        now.duration_since(self.opened) >= HISTORY_WINDOW
    }

    fn has_to_settle(&self, now: Instant) -> bool {
        let due = |app: &AppHistory| app.look_at.is_some_and(|at| now >= at);
        self.apps.values().any(due)
    }

    fn settle(&mut self, now: Instant, used: &HashMap<App, u64>) {
        for (app, history) in &mut self.apps {
            history.settle(now, used.get(app).copied().unwrap_or(0));
        }
    }

    fn app(&self, app: &App) -> AppHistory {
        self.apps.get(app).copied().unwrap_or(AppHistory {
            reference: START_ALLOWANCE,
            ..AppHistory::default()
        })
    }

    fn choose<'a>(
        &self,
        candidates: &'a [Candidate],
        container_limit: u64,
    ) -> Option<&'a Candidate> {
        if !self.relieved {
            // Still the first episode. An app that already fell in it goes last.
            let falls = |candidate: &Candidate| self.app(&candidate.app()).falls;
            let fewest = candidates.iter().map(falls).min()?;
            return closest_to_its_limit(
                candidates
                    .iter()
                    .filter(|candidate| falls(candidate) == fewest),
            );
        }
        let app = self.who_fills(&usage_by_app(candidates), container_limit)?;
        candidates
            .iter()
            .filter(|candidate| candidate.app() == app)
            .max_by_key(|candidate| candidate.used)
    }

    /// 1. The app that grew the most since the first kill. One that already
    ///    fell counts only from 5% of the container above what it used then:
    ///    below that it just came back.
    /// 2. With no such app, among the ones that fell for growing and are back,
    ///    the one that grew the most since it came back, then the last that fell.
    /// 3. With none either, an app that did not fall yet; else the one that
    ///    climbed the most, then the last that fell (the memory was enough until
    ///    it came back), then the largest.
    fn who_fills(&self, apps: &HashMap<App, u64>, container_limit: u64) -> Option<App> {
        let app = |found: (&App, AppHistory, u64)| found.0.clone();
        let apps = || apps.iter().map(|(app, used)| (app, self.app(app), *used));
        apps()
            .filter(|(_, history, used)| {
                let came_back =
                    history.falls > 0 && *used < history.before_fall + container_limit / 20;
                *used > history.reference && !came_back
            })
            .max_by_key(|(_, history, used)| used.saturating_sub(history.reference))
            .or_else(|| {
                apps()
                    .filter(|(_, history, used)| history.grew && *used >= history.before_fall / 2)
                    .max_by_key(|(_, history, used)| (history.climb(*used), history.fell_at))
            })
            .or_else(|| {
                apps().max_by_key(|(_, history, used)| {
                    let climb = history.climb(*used);
                    (history.falls == 0, climb, history.fell_at, *used)
                })
            })
            .map(app)
    }

    /// `candidates` is what there was before the kill.
    fn fell(&mut self, chosen: &Candidate, candidates: &[Candidate], now: Instant) {
        let app = chosen.app();
        let used = usage_by_app(candidates).remove(&app).unwrap_or(chosen.used);
        let mut history = self.app(&app);
        history.falls += 1;
        history.before_fall = history.before_fall.max(used);
        history.grew |= used > history.reference || history.climb(used) > 0;
        history.fell_at = Some(now);
        history.settled = None;
        history.load = None;
        history.look_at = Some(now + BACK_CHECK);
        self.apps.insert(app, history);
    }
}

/// The process with the largest usage for its own limit.
fn closest_to_its_limit<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
) -> Option<&'a Candidate> {
    candidates.max_by(|a, b| {
        let a_share = u128::from(a.used) * u128::from(b.limit);
        let b_share = u128::from(b.used) * u128::from(a.limit);
        a_share.cmp(&b_share).then(a.used.cmp(&b.used))
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn watched(
        command: &str,
        observer: impl Fn(&MemoryKill) + Send + Sync + 'static,
    ) -> WatchedChild {
        let child = tokio::process::Command::new("sh")
            .args(["-c", command])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let guard = MemoryGuard::new(ContainerMemory::at("/nonexistent"), observer);
        let limits = ResourceLimits {
            memory_mb: Some(4096),
            rss_soft_mb: None,
            cpu_soft_ms: None,
            cpu_hard_ms: None,
            cpu_time_ms: None,
            wall_timeout_ms: 1000,
            low_memory: false,
        };
        let owner = ConsoleLogContext {
            namespace: None,
            worker: "app".into(),
            version: "1.0.0".into(),
        };
        WatchedChild::watch(child, "p-1", owner, limits, Some(&guard))
    }

    fn process(child: &WatchedChild) -> Arc<WatchedProcess> {
        Arc::clone(&child.watch.as_ref().unwrap().process)
    }

    fn container() -> MemoryKillCause {
        MemoryKillCause::Container(ContainerUsage {
            used_bytes: 95 * MIB,
            limit_bytes: 100 * MIB,
        })
    }

    #[tokio::test]
    async fn a_released_process_never_gets_a_signal() {
        let mut child = watched("exec sleep 60", |_| panic!("nothing was killed"));
        let process = process(&child);
        // The owner lets it go: from here on the PID could be another's.
        child.watch = None;
        assert!(!process.kill(Some((MIB, container()))));
        assert!(process.is_gone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(child.try_wait().unwrap().is_none(), "it still runs");
    }

    #[tokio::test]
    async fn nobody_else_is_chosen_while_the_victim_still_holds_its_memory() {
        let cgroup = tempfile::tempdir().unwrap();
        std::fs::write(cgroup.path().join("memory.max"), "1000").unwrap();
        std::fs::write(cgroup.path().join("memory.current"), "950").unwrap();
        std::fs::write(cgroup.path().join("memory.stat"), "").unwrap();
        let guard = MemoryGuard::new(ContainerMemory::at(cgroup.path()), |_| {});
        let neighbor = watched("exec sleep 60", |_| {});
        guard.register(&process(&neighbor));
        // As if its end took long: it was chosen and it still runs.
        let mut victim = watched("exec sleep 60", |_| {});
        let now = Instant::now();
        guard.pressure.lock().unwrap().victim = Some((Victim::App(process(&victim)), now));
        for _ in 0..3 {
            guard.check(now);
            assert!(!neighbor.was_killed());
        }
        victim.watch = None;
        // The round that sees it gone does not choose: the count of the
        // container may be older than that.
        guard.check(now);
        assert!(!neighbor.was_killed());
        let pressure = guard.pressure.lock().unwrap();
        assert!(pressure.victim.is_none(), "the next round may choose");
    }

    #[derive(Default)]
    struct Neighbor {
        is_spare: std::sync::atomic::AtomicBool,
        left: AtomicUsize,
        there: std::sync::atomic::AtomicBool,
        asked: AtomicUsize,
    }

    impl SpareMemory for Neighbor {
        fn is_spare(&self) -> bool {
            self.is_spare.load(Ordering::SeqCst)
        }
        fn leave(&self) {
            self.left.fetch_add(1, Ordering::SeqCst);
        }
        fn spare_leaves(&self) -> bool {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.there.load(Ordering::SeqCst)
        }
    }

    /// EDG-164: a container of 10 GB with `used` MB in use, shared with another
    /// `edger`.
    fn shared(used: u64) -> (tempfile::TempDir, Arc<MemoryGuard>, Arc<Neighbor>) {
        let cgroup = tempfile::tempdir().unwrap();
        std::fs::write(cgroup.path().join("memory.max"), (10_000 * MIB).to_string()).unwrap();
        std::fs::write(cgroup.path().join("memory.stat"), "").unwrap();
        in_use(&cgroup, used);
        let mut guard = MemoryGuard::new(ContainerMemory::at(cgroup.path()), |_| {});
        Arc::get_mut(&mut guard).unwrap().evict_bundle = || None;
        let neighbor = Arc::new(Neighbor::default());
        guard.share_with(Arc::clone(&neighbor) as Arc<dyn SpareMemory>);
        (cgroup, guard, neighbor)
    }

    fn in_use(cgroup: &tempfile::TempDir, used: u64) {
        std::fs::write(
            cgroup.path().join("memory.current"),
            (used * MIB).to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_spare_gives_way_below_the_threshold_of_the_active_one() {
        let (cgroup, guard, neighbor) = shared(8_500);
        neighbor.is_spare.store(true, Ordering::SeqCst);
        let app = watched("exec sleep 60", |_| {});
        guard.register(&process(&app));
        let now = Instant::now();
        guard.check(now);
        assert!(!app.was_killed(), "exactly 85% is not above");
        in_use(&cgroup, 8_600);
        guard.check(now);
        assert!(app.was_killed());
        assert_eq!(
            neighbor.left.load(Ordering::SeqCst),
            0,
            "the app was enough"
        );
        while !process(&app).is_gone() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // One round sees the app gone; the next one finds nothing else to stop.
        guard.check(now);
        assert_eq!(neighbor.left.load(Ordering::SeqCst), 0);
        guard.check(now);
        assert_eq!(neighbor.left.load(Ordering::SeqCst), 1);
        assert_eq!(neighbor.asked.load(Ordering::SeqCst), 0);
        // Of the disk cache that the kernel frees, nothing counts.
        std::fs::write(
            cgroup.path().join("memory.stat"),
            format!("inactive_file {}\n", 200 * MIB),
        )
        .unwrap();
        guard.check(now);
        assert_eq!(neighbor.left.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_active_one_stops_no_app_while_the_spare_leaves() {
        let (cgroup, guard, neighbor) = shared(9_000);
        neighbor.there.store(true, Ordering::SeqCst);
        let app = watched("exec sleep 60", |_| {});
        guard.register(&process(&app));
        while anonymous_bytes(process(&app).pid).unwrap_or(0) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let now = Instant::now();
        guard.check(now);
        assert_eq!(neighbor.asked.load(Ordering::SeqCst), 0, "not above 90%");
        // One byte above: the end of this app is enough.
        std::fs::write(
            cgroup.path().join("memory.current"),
            (9_000 * MIB + 1).to_string(),
        )
        .unwrap();
        for _ in 0..3 {
            guard.check(now);
        }
        assert_eq!(neighbor.asked.load(Ordering::SeqCst), 3);
        assert!(!app.was_killed(), "the spare goes first");
        assert_eq!(neighbor.left.load(Ordering::SeqCst), 0);
        neighbor.there.store(false, Ordering::SeqCst);
        guard.check(now);
        assert!(app.was_killed(), "the spare is gone and it was not enough");
    }

    #[tokio::test]
    async fn a_process_that_ended_by_itself_is_not_a_memory_kill() {
        let child = watched("exit 0", |_| panic!("nothing was killed"));
        let process = process(&child);
        while !process.is_gone() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!process.kill(Some((MIB, container()))));
        assert!(!child.was_killed());
        assert!(child.memory_error().is_none());
    }

    #[tokio::test]
    async fn two_limits_at_once_give_one_reason() {
        let kills = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&kills);
        let child = watched("exec sleep 60", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let process = process(&child);
        let start = Arc::new(std::sync::Barrier::new(2));
        let threads = [MemoryKillCause::Worker, container()].map(|cause| {
            let (process, start) = (Arc::clone(&process), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                process.kill(Some((MIB, cause)))
            })
        });
        let killed = threads.map(|thread| thread.join().unwrap());
        assert_eq!(killed.iter().filter(|killed| **killed).count(), 1);
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        let message = child.memory_error().unwrap().message;
        assert_eq!(
            message.contains("the server was running out of memory"),
            killed[1],
            "the reason is the one of the limit that killed it: {message}"
        );
    }

    /// The memory of a container in MB, with the rules of the guard and the
    /// clock and the sizes chosen by the test.
    struct Container {
        now: Instant,
        /// The time between two looks; the leaks are per look.
        look_every: Duration,
        history: Option<History>,
        apps: Vec<SimulatedApp>,
        fallen: Vec<&'static str>,
    }

    #[derive(Clone, Copy)]
    struct SimulatedApp {
        namespace: Option<&'static str>,
        name: &'static str,
        limit: u64,
        /// What a process has right after it starts.
        start: u64,
        leak: u64,
        /// How far a steady usage goes up and down, as with a garbage collector.
        noise: u64,
        /// What a process that comes back adds per look until it has `start`.
        /// With 0 it has everything at once.
        load: u64,
        /// How many looks each step of that load takes.
        load_every: u64,
        loading: bool,
        used: u64,
    }

    fn steady(name: &'static str, limit: u64, used: u64) -> SimulatedApp {
        SimulatedApp {
            namespace: None,
            name,
            limit,
            start: used,
            leak: 0,
            noise: 0,
            load: 0,
            load_every: 1,
            loading: false,
            used,
        }
    }

    fn leaking(name: &'static str, limit: u64, used: u64, leak: u64) -> SimulatedApp {
        SimulatedApp {
            start: 60,
            leak,
            ..steady(name, limit, used)
        }
    }

    impl Container {
        fn new(apps: &[SimulatedApp]) -> Self {
            Self {
                now: Instant::now(),
                look_every: Duration::from_secs(1),
                history: None,
                apps: apps.to_vec(),
                fallen: Vec::new(),
            }
        }

        fn candidates(&self) -> Vec<Candidate> {
            let candidate = |(id, app): (usize, &SimulatedApp)| Candidate {
                process: Arc::new(WatchedProcess {
                    pid: u32::MAX,
                    process_id: id.to_string(),
                    owner: ConsoleLogContext {
                        namespace: app.namespace.map(str::to_string),
                        worker: app.name.into(),
                        version: format!("{id}.0.0"),
                    },
                    limit_bytes: Some(app.limit * MIB),
                    state: Mutex::new(ProcessState::Running),
                    killed: Notify::new(),
                    observer: None,
                }),
                used: app.used * MIB,
                frees: app.used * MIB,
                limit: app.limit * MIB,
            };
            self.apps.iter().enumerate().map(candidate).collect()
        }

        /// 900 MB for the apps, one look at a time.
        fn run(&mut self, looks: u64) {
            for look in 0..looks {
                self.now += self.look_every;
                for (id, app) in self.apps.iter_mut().enumerate() {
                    if app.loading {
                        if look % app.load_every == 0 {
                            app.used = (app.used + app.load).min(app.start);
                        }
                        app.loading = app.used < app.start;
                        continue;
                    }
                    app.used += app.leak;
                    if app.noise > 0 {
                        let step = look * 7919 + id as u64 * 31;
                        app.used = app.start + step % (app.noise + 1);
                    }
                }
                self.look();
            }
        }

        fn look(&mut self) {
            if self.history.as_ref().is_some_and(|h| h.is_over(self.now)) {
                self.history = None;
            }
            let used = usage_by_app(&self.candidates());
            if let Some(history) = &mut self.history {
                history.settle(self.now, &used);
            }
            loop {
                let candidates = self.candidates();
                let used: u64 = self.apps.iter().map(|app| app.used).sum();
                if used <= 900 {
                    if let Some(history) = &mut self.history {
                        history.relieved = true;
                    }
                    break;
                }
                let history = self
                    .history
                    .get_or_insert_with(|| History::open(self.now, &candidates));
                let chosen = history.choose(&candidates, 1000 * MIB).unwrap();
                history.fell(chosen, &candidates, self.now);
                let id: usize = chosen.process.process_id.parse().unwrap();
                self.fallen.push(self.apps[id].name);
                self.apps[id].used = 0;
                self.apps[id].loading = self.apps[id].load > 0;
            }
            // Constant traffic: who fell is back before the next look.
            for app in &mut self.apps {
                let least = if app.loading { 20 } else { app.start };
                app.used = app.used.max(least);
            }
        }

        fn falls(&self, name: &str) -> usize {
            self.fallen.iter().filter(|fallen| **fallen == name).count()
        }
    }

    #[test]
    fn a_slow_leak_costs_each_neighbor_one_fall_at_most() {
        for leak in [1, 2, 7, 90] {
            let mut container = Container::new(&[
                steady("busy", 400, 250),
                leaking("slow", 3000, 100, leak),
                steady("large", 2000, 480),
            ]);
            container.run(3500);
            assert_eq!(
                container.falls("busy"),
                1,
                "{leak}: the first, by its share"
            );
            assert_eq!(
                container.falls("large"),
                0,
                "{leak}: {:?}",
                container.fallen
            );
            assert!(
                container.falls("slow") >= 10,
                "{leak}: {:?}",
                container.fallen
            );
        }
    }

    #[test]
    fn usage_that_goes_up_and_down_is_not_a_leak() {
        for (noise, leak) in [(5, 1), (10, 2), (20, 1), (5, 10)] {
            let mut container = Container::new(&[
                SimulatedApp {
                    noise,
                    ..steady("busy", 400, 250)
                },
                leaking("slow", 3000, 100, leak),
                SimulatedApp {
                    noise,
                    ..steady("large", 2000, 450)
                },
            ]);
            container.run(3500);
            assert!(container.falls("busy") <= 1, "{:?}", container.fallen);
            assert!(container.falls("large") <= 1, "{:?}", container.fallen);
            assert!(container.falls("slow") >= 10, "{:?}", container.fallen);
        }
    }

    #[test]
    fn two_leaks_at_once_never_cost_a_neighbor_a_second_fall() {
        let mut container = Container::new(&[
            steady("busy", 400, 250),
            leaking("slow", 3000, 100, 1),
            steady("large", 2000, 300),
            leaking("slower", 2500, 150, 3),
        ]);
        container.run(3500);
        for name in ["busy", "large"] {
            assert!(container.falls(name) <= 1, "{name} {:?}", container.fallen);
        }
        for name in ["slow", "slower"] {
            assert!(container.falls(name) >= 5, "{name} {:?}", container.fallen);
        }
    }

    /// `other` opens the window. `busy` comes after that and uses more than a new
    /// app may, so it falls once; `slow` has two versions and leaks.
    fn a_leak_and_a_slow_load(busy: &[SimulatedApp], leak: u64) -> Container {
        let mut container = Container::new(&[
            steady("other", 200, 190),
            leaking("slow", 3000, 150, leak),
            leaking("slow", 3000, 140, leak),
            steady("large", 2000, 430),
        ]);
        container.look_every = Duration::from_millis(250);
        container.run(1);
        assert_eq!(container.fallen, ["other"]);
        container.apps[3].used = 180;
        container.apps[3].start = 180;
        container.apps.extend(busy);
        container
    }

    /// The falls of `busy` and of `slow`. `busy` is one process, or two of them
    /// in two versions, and loads `load` MB each `load_every` looks.
    fn falls_next_to_a_load(load: u64, load_every: u64, leak: u64, processes: u64) -> [usize; 2] {
        let busy = SimulatedApp {
            load: load / processes,
            load_every,
            ..steady("busy", 400, 220 / processes)
        };
        let busy = vec![busy; processes as usize];
        let mut container = a_leak_and_a_slow_load(&busy, leak);
        container.run(4000);
        assert_eq!(container.falls("large"), 0, "{:?}", container.fallen);
        ["busy", "slow"].map(|name| container.falls(name))
    }

    #[test]
    fn a_steady_app_that_loads_for_seconds_does_not_pay_for_a_slow_leak() {
        // 200 MB in 4 s, in steps with a pause and all at once, next to leaks of
        // 8 and 16 MB/s.
        for (load, load_every) in [(13, 1), (40, 4), (0, 1)] {
            for leak in [1, 2] {
                for processes in [1, 2] {
                    let [busy, slow] = falls_next_to_a_load(load, load_every, leak, processes);
                    let what = format!("{load}/{load_every} {leak} {processes}: {busy} {slow}");
                    assert_eq!(busy, 1, "{what}");
                    assert!(slow >= 60, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_load_longer_than_the_limit_costs_no_more_than_with_a_fixed_second() {
        // 200 MB in 20 s: the accepted loss. The numbers are the falls with the
        // rule from before EDG-112, a reference taken after 1 s for good.
        for (leak, processes, busy_before, slow_before) in [
            (1, 1, 43, 43),
            (1, 2, 2, 62),
            (2, 1, 64, 74),
            (2, 2, 1, 125),
        ] {
            let [busy, slow] = falls_next_to_a_load(10, 4, leak, processes);
            let what = format!("{leak} {processes}: {busy} {slow}");
            assert!(busy <= busy_before, "{what}");
            assert!(slow >= slow_before, "{what}");
        }
    }

    /// The reference, in MB, of an app that is seen with these usages, one each
    /// 250 ms from the first look after its fall.
    fn reference_after(looks: impl IntoIterator<Item = u64>) -> Option<u64> {
        let mut now = Instant::now();
        let mut history = AppHistory {
            falls: 1,
            look_at: Some(now),
            ..AppHistory::default()
        };
        for used in looks {
            history.settle(now, used * MIB);
            now += Duration::from_millis(250);
        }
        history.settled.map(|used| used / MIB)
    }

    #[test]
    fn the_reference_of_who_is_back_is_corrected_when_its_load_ends() {
        let flat = |used: u64| std::iter::repeat_n(used, 9);
        let ramp = || (0..16).map(|look| 50 + look * 13);
        assert_eq!(reference_after([50, 63, 76, 89]), None);
        assert_eq!(reference_after(ramp()), Some(102), "after 1 s");
        assert_eq!(reference_after(ramp().chain(flat(250))), Some(250));
        // In steps, each one shorter than the time it has to be still.
        let steps = (1..=5).flat_map(|step| [step * 50; 7]);
        assert_eq!(reference_after(steps.chain(flat(250))), Some(250));
        // It ended before it was measured, and the next process loads as well.
        let ended = [60, 90, 90, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(reference_after(ended), None);
        let next = ended.into_iter().chain(ramp()).chain(flat(250));
        assert_eq!(reference_after(next), Some(250));
        // Only once: what it adds after its load is growth.
        let grows = ramp().chain(flat(250)).chain(flat(300));
        assert_eq!(reference_after(grows), Some(250));
    }

    #[test]
    fn the_reference_of_a_leak_is_the_one_it_had_after_a_second() {
        let flat = |used: u64| std::iter::repeat_n(used, 20);
        // 4 MB/s, still for the guard, and 12 MB/s, which never is.
        assert_eq!(reference_after((0..200).map(|look| 60 + look)), Some(64));
        let fast = |looks: u64| (0..looks).map(|look| 60 + look * 3);
        assert_eq!(reference_after(fast(200)), Some(72));
        // To stop after 11 s does not hide what it added.
        assert_eq!(reference_after(fast(45).chain(flat(192))), Some(72));
        // Up and down is not a load.
        let noise = (0..40).map(|look| 200 + look * 7 % 20);
        assert_eq!(reference_after(noise), Some(208));
    }

    #[test]
    fn who_was_not_measured_since_its_fall_has_nothing_against_it() {
        // `busy` is back with more than a new app may use, before any look at
        // it. `slow` leaked 100 MB since it was measured.
        let now = Instant::now();
        let fell = |before_fall, settled| AppHistory {
            reference: START_ALLOWANCE,
            before_fall: before_fall * MIB,
            falls: 1,
            fell_at: Some(now),
            grew: true,
            settled,
            ..AppHistory::default()
        };
        let (busy, slow) = (named(None, "busy"), named(None, "slow"));
        let history = opened(&[
            (busy.clone(), fell(410, None)),
            (slow.clone(), fell(213, Some(110 * MIB))),
        ]);
        let apps = HashMap::from([(busy, 410 * MIB), (slow.clone(), 210 * MIB)]);
        assert_eq!(history.who_fills(&apps, 1000 * MIB), Some(slow));
    }

    #[test]
    fn with_nothing_to_tell_them_apart_the_last_that_fell_falls_again() {
        let now = Instant::now();
        let fell = |seconds| AppHistory {
            reference: START_ALLOWANCE,
            before_fall: 200 * MIB,
            falls: 1,
            fell_at: Some(now + Duration::from_secs(seconds)),
            grew: true,
            ..AppHistory::default()
        };
        let (first, last) = (named(None, "first"), named(None, "last"));
        let apps = HashMap::from([(first.clone(), 200 * MIB), (last.clone(), 200 * MIB)]);
        // The order of a map changes from one map to the next.
        for _ in 0..50 {
            let history = opened(&[(first.clone(), fell(1)), (last.clone(), fell(2))]);
            assert_eq!(history.who_fills(&apps, 1000 * MIB).as_ref(), Some(&last));
        }
    }

    #[test]
    fn a_load_ends_with_its_two_still_seconds_before_ten() {
        // It stops 7.75 s and 8 s after it is back.
        let stops_at = |last: u64| (0..60).map(move |look: u64| 50 + look.min(last) * 13);
        assert_eq!(reference_after(stops_at(31)), Some(453));
        assert_eq!(reference_after(stops_at(32)), Some(102));
    }

    /// An app in time, not in looks.
    #[derive(Clone, Copy)]
    struct TimedApp {
        namespace: Option<&'static str>,
        name: &'static str,
        limit: u64,
        /// What it has `load_ms` after it starts, and what it adds per second.
        mb: u64,
        load_ms: u64,
        leak: u64,
        /// It leaks for the first time and stops for the second one, in turns.
        burst_ms: (u64, u64),
        /// How far it goes up and down, as with a garbage collector.
        noise: u64,
        arrives_ms: u64,
        /// A deploy replaces the process each so often. 0 is never.
        deploy_ms: u64,
    }

    impl TimedApp {
        fn new(name: &'static str, limit: u64, mb: u64) -> Self {
            Self {
                namespace: None,
                name,
                limit,
                mb,
                load_ms: 0,
                leak: 0,
                burst_ms: (1, 0),
                noise: 0,
                arrives_ms: 0,
                deploy_ms: 0,
            }
        }

        fn used(&self, age_ms: u64, at_ms: u64) -> u64 {
            let loaded = match age_ms < self.load_ms {
                true => 20 + (self.mb - 20) * age_ms / self.load_ms,
                false => self.mb,
            };
            let (on, off) = self.burst_ms;
            let leaked_ms = age_ms / (on + off) * on + (age_ms % (on + off)).min(on);
            loaded + self.leak * leaked_ms / 1000 + self.noise * (at_ms / 250 * 7919 % 101) / 101
        }
    }

    /// The falls in one hour, as in production: a look each 50 ms, and a process
    /// that is back `restart_ms` after its fall. `opener` fills the container,
    /// opens the window with its fall and is small from then on.
    fn falls_in_an_hour(restart_ms: u64, apps: &[TimedApp]) -> impl Fn(&str) -> usize {
        let mut apps = apps.to_vec();
        let largest: u64 = apps.iter().map(|app| app.used(0, 0)).sum();
        apps.push(TimedApp::new("opener", 1001, 1000 - largest.min(100)));
        let mut born: Vec<u64> = apps.iter().map(|app| app.arrives_ms).collect();
        let mut history: Option<History> = None;
        let mut container = Container::new(&[]);
        let (started, mut fallen) = (container.now, Vec::new());
        for at in (50..3_590_000).step_by(50) {
            let now = started + Duration::from_millis(at);
            container.apps.clear();
            for (app, born) in apps.iter().zip(&mut born) {
                if app.deploy_ms > 0 && at >= *born + app.deploy_ms {
                    *born = at;
                }
                container.apps.push(SimulatedApp {
                    namespace: app.namespace,
                    ..steady(
                        app.name,
                        app.limit,
                        at.checked_sub(*born).map_or(0, |age| app.used(age, at)),
                    )
                });
            }
            let used: u64 = container.apps.iter().map(|app| app.used).sum();
            let settles = history.as_ref().is_some_and(|h| h.has_to_settle(now));
            if used <= 900 && !settles {
                if let Some(history) = &mut history {
                    history.relieved = true;
                }
                continue;
            }
            let mut candidates = container.candidates();
            candidates.retain(|candidate| candidate.used > 0);
            if let Some(history) = &mut history {
                history.settle(now, &usage_by_app(&candidates));
            }
            if used <= 900 {
                continue;
            }
            let history = history.get_or_insert_with(|| History::open(now, &candidates));
            let chosen = history.choose(&candidates, 1000 * MIB).unwrap();
            history.fell(chosen, &candidates, now);
            let id: usize = chosen.process.process_id.parse().unwrap();
            fallen.push(apps[id].name);
            born[id] = at + restart_ms;
            if apps[id].name == "opener" {
                apps[id].mb = 150;
            }
        }
        assert_eq!(fallen.first(), Some(&"opener"));
        move |name| fallen.iter().filter(|fallen| **fallen == name).count()
    }

    /// `busy` arrives after the first fall of the window, so what it uses is not
    /// in the reference of anyone.
    fn late(name: &'static str, limit: u64, mb: u64, load_ms: u64) -> TimedApp {
        TimedApp {
            load_ms,
            arrives_ms: 5000,
            ..TimedApp::new(name, limit, mb)
        }
    }

    fn leak(rate: u64) -> TimedApp {
        TimedApp {
            leak: rate,
            ..TimedApp::new("slow", 3000, 60)
        }
    }

    #[test]
    fn a_steady_app_that_comes_after_the_first_fall_falls_once_next_to_a_leak() {
        let large = TimedApp::new("large", 2000, 280);
        for rate in [3, 5, 6, 8, 20, 40] {
            for load_ms in [0, 800, 4000] {
                for restart_ms in [100, 300, 1100] {
                    let busy = late("busy", 400, 220, load_ms);
                    let falls = falls_in_an_hour(restart_ms, &[busy, leak(rate), large]);
                    let (busy, slow) = (falls("busy"), falls("slow"));
                    let what = format!("{rate} {load_ms} {restart_ms}: {busy} {slow}");
                    assert_eq!(busy, 1, "{what}");
                    assert_eq!(falls("large"), 0, "{what}");
                    assert!(slow as u64 >= 10 * rate, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_leak_that_grows_in_long_bursts_does_not_hide_in_its_pauses() {
        // 6 MB/s for 25 s and 5 s still, and 12 MB/s for 12 s and 15 s still.
        for (rate, on, off) in [(6, 25_000, 5000), (12, 12_000, 15_000)] {
            // The same 40 hours each time: xorshift from a fixed seed.
            let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut between = |low: u64, high: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                low + (seed >> 11) % (high - low + 1)
            };
            let mut falls_of_busy = Vec::new();
            for _ in 0..40 {
                let busy = TimedApp {
                    noise: 15,
                    ..late("busy", 400, between(180, 260), between(300, 4000))
                };
                let slow = TimedApp {
                    mb: between(50, 90),
                    burst_ms: (
                        between(on * 8 / 10, on * 12 / 10),
                        between(off * 8 / 10, off * 12 / 10),
                    ),
                    ..leak(rate)
                };
                let large = TimedApp::new("large", 2000, 300);
                let falls = falls_in_an_hour(between(200, 1500), &[busy, slow, large]);
                assert!(falls("slow") as u64 >= 5 * rate, "{}", falls("slow"));
                assert_eq!(falls("large"), 0);
                falls_of_busy.push(falls("busy"));
            }
            // With 10 s for a load, 300 other hours gave 1.0 and 1.1 falls an
            // hour, and 6 in the worst one; these give 41 and 49 in 40 hours.
            // The slack is for harmless changes: with 30 s the first is 97.
            let total: usize = falls_of_busy.iter().sum();
            let what = format!("{rate}: {total} {falls_of_busy:?}");
            assert!(
                total <= 60 && falls_of_busy.iter().all(|falls| *falls <= 6),
                "{what}"
            );
        }
    }

    #[test]
    fn who_was_not_measured_yet_is_not_blamed_for_a_leak() {
        let large = TimedApp::new("large", 2000, 200);
        let two = |app: TimedApp| [app, app];
        let half = two(late("busy", 400, 110, 800));
        let deployed = TimedApp {
            deploy_ms: 47_000,
            ..late("busy", 400, 220, 800)
        };
        let late_leak = |rate| TimedApp {
            arrives_ms: 9000,
            ..leak(rate)
        };
        let other_shop = |rate| TimedApp {
            namespace: Some("@b"),
            ..leak(rate)
        };
        let first = late("busy", 400, 200, 0);
        let second = late("second", 600, 180, 800);
        for rate in [8, 40] {
            let cases: [(&str, Vec<TimedApp>); 6] = [
                ("two processes", vec![half[0], half[1], leak(rate), large]),
                ("deploys", vec![deployed, leak(rate), large]),
                ("late leak", vec![first, late_leak(rate), large]),
                ("large", vec![late("busy", 900, 415, 0), leak(rate)]),
                ("two apps", vec![first, second, leak(rate)]),
                ("namespace", vec![first, other_shop(rate), large]),
            ];
            for (case, apps) in cases {
                for restart_ms in [100, 300, 1100] {
                    let falls = falls_in_an_hour(restart_ms, &apps);
                    let [busy, second, slow] = ["busy", "second", "slow"].map(&falls);
                    let what = format!("{case} {rate} {restart_ms}: {busy} {second} {slow}");
                    assert!(busy <= 1 && second <= 1, "{what}");
                    assert_eq!(falls("large"), 0, "{what}");
                    assert!(slow as u64 >= 10 * rate, "{what}");
                }
            }
        }
    }

    #[test]
    fn who_rises_to_put_the_reference_off_is_still_the_one_that_falls() {
        // Leaks of 8 to 40 MB/s next to a `busy` that goes up and down and fell
        // for growing, and one so fast that it falls before it is measured.
        for (leak, noise) in [(1, 30), (2, 6), (3, 40), (5, 12), (40, 0)] {
            let busy = SimulatedApp {
                noise,
                ..steady("busy", 400, 220)
            };
            let mut container = a_leak_and_a_slow_load(&[busy], leak);
            container.run(4000);
            let what = format!("{leak}: {:?}", container.fallen);
            assert_eq!(container.falls("busy"), 1, "{what}");
            assert_eq!(container.falls("large"), 0, "{what}");
            assert!(container.falls("slow") >= 5, "{what}");
        }
    }

    #[test]
    fn a_recycle_or_another_version_does_not_clear_the_history_of_a_leak() {
        // Two processes of each: the app is the sum of them.
        let mut container = Container::new(&[
            steady("busy", 400, 170),
            steady("busy", 400, 160),
            leaking("slow", 3000, 110, 1),
            leaking("slow", 3000, 100, 2),
            steady("large", 2000, 330),
        ]);
        for round in 0..40 {
            container.run(80);
            // One of the leaking processes, then one of the neighbor.
            let id = [2, 3, 0][round % 3];
            container.apps[id].used = container.apps[id].start;
        }
        assert!(container.falls("busy") <= 1, "{:?}", container.fallen);
        assert!(container.falls("large") <= 1, "{:?}", container.fallen);
        assert!(container.falls("slow") >= 5, "{:?}", container.fallen);
    }

    #[test]
    fn the_window_ends_one_hour_after_its_first_kill() {
        let mut container =
            Container::new(&[steady("busy", 400, 250), leaking("slow", 3000, 649, 2)]);
        container.run(1);
        assert_eq!(container.fallen, ["busy"]);
        let opened = container.history.as_ref().unwrap().opened;
        let history = container.history.as_ref().unwrap();
        assert!(!history.is_over(opened + HISTORY_WINDOW - Duration::from_millis(1)));
        assert!(history.is_over(opened + HISTORY_WINDOW));
        assert_eq!(
            history.apps.len(),
            2,
            "only apps, whatever the number of falls"
        );
        container.run(3000);
        assert_eq!(container.history.as_ref().unwrap().apps.len(), 2);
    }

    fn opened(apps: &[(App, AppHistory)]) -> History {
        History {
            opened: Instant::now(),
            relieved: true,
            apps: apps.iter().cloned().collect(),
        }
    }

    fn named(namespace: Option<&str>, name: &str) -> App {
        (namespace.map(str::to_string), name.to_string())
    }

    #[test]
    fn who_came_back_falls_again_only_from_five_percent_above() {
        let fell = AppHistory {
            reference: 200,
            before_fall: 200,
            falls: 1,
            ..AppHistory::default()
        };
        let stayed = AppHistory {
            reference: 300,
            ..AppHistory::default()
        };
        let (back, other) = (named(None, "back"), named(None, "other"));
        let history = opened(&[(back.clone(), fell), (other.clone(), stayed)]);
        let chosen = |used: u64| {
            let apps = HashMap::from([(back.clone(), used), (other.clone(), 301)]);
            history.who_fills(&apps, 1000).unwrap()
        };
        assert_eq!(chosen(249), other);
        assert_eq!(chosen(250), back);
    }

    #[test]
    fn an_app_without_a_history_has_an_allowance_and_a_namespace_is_another_app() {
        let stayed = AppHistory {
            reference: 300 * MIB,
            ..AppHistory::default()
        };
        let known = named(Some("@a"), "shop");
        let same_name = named(Some("@b"), "shop");
        let history = opened(&[(known.clone(), stayed)]);
        let chosen = |known_mb: u64, new_mb: u64| {
            let apps = HashMap::from([
                (known.clone(), known_mb * MIB),
                (same_name.clone(), new_mb * MIB),
            ]);
            history.who_fills(&apps, 1000 * MIB).unwrap()
        };
        assert_eq!(chosen(301, 128), known);
        assert_eq!(chosen(301, 130), same_name);

        let in_namespace = |namespace| SimulatedApp {
            namespace: Some(namespace),
            ..steady("shop", 400, 100)
        };
        let container = Container::new(&[in_namespace("@a"), in_namespace("@b")]);
        assert_eq!(usage_by_app(&container.candidates()).len(), 2);
    }

    #[test]
    fn a_leak_that_shrank_a_little_before_its_fall_is_still_the_one_that_leaks() {
        // `slow` falls without being above its reference. When it is back and
        // leaks up to there, before or after it settles, `busy` is not to blame.
        for seconds in [1, 60] {
            let now = Instant::now();
            let mut container =
                Container::new(&[steady("busy", 400, 250), steady("slow", 3000, 160)]);
            let mut history = History::open(now, &container.candidates());
            let mut fall = |container: &Container, now| {
                let candidates = container.candidates();
                let chosen = history.choose(&candidates, 1000 * MIB).unwrap();
                history.fell(chosen, &candidates, now);
                history.relieved = true;
                chosen.app().1
            };
            assert_eq!(fall(&container, now), "busy");
            container.apps[1].used = 158;
            let now = now + Duration::from_millis(100);
            assert_eq!(fall(&container, now), "slow");
            for round in 1..=5 {
                let now = now + Duration::from_secs(round * seconds);
                container.apps[1].used = 159;
                assert_eq!(fall(&container, now), "slow", "{seconds} {round}");
            }
        }
    }

    #[test]
    fn who_fell_in_the_first_episode_goes_last_until_there_is_room() {
        let mut container = Container::new(&[steady("back", 300, 290), steady("other", 900, 400)]);
        let candidates = container.candidates();
        let mut history = History::open(container.now, &candidates);
        let first = history.choose(&candidates, 1000 * MIB).unwrap();
        assert_eq!(first.app(), named(None, "back"));
        history.fell(first, &candidates, container.now);
        let second = history.choose(&candidates, 1000 * MIB).unwrap();
        assert_eq!(second.app(), named(None, "other"));
        container.apps.clear();
    }
}
