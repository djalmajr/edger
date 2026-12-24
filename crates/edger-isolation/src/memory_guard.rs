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
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use edger_core::IsolationError;
use tokio::process::Child;
use tokio::sync::Notify;

use crate::cgroup::{ContainerMemory, ContainerUsage};
use crate::deno_bundle::{evict_running_bundle, EvictedBundle};
use crate::limits::{
    monitor_process, LimitBreach, ProcFsSampler, ProcessSampler, ProcessUsage, ResourceLimits,
};
use crate::multiproc::ConsoleLogContext;

/// The error of a request whose process was killed for its memory.
pub const MEMORY_LIMIT_CODE: &str = "WORKER_MEMORY_LIMIT";

const MIB: u64 = 1024 * 1024;
/// How often a process, and the container, are looked at.
pub const CHECK_INTERVAL: Duration = Duration::from_millis(50);
/// How long a killed process may take to release its memory before another one
/// can be chosen.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
/// How long the guard remembers its last kill to tell who fills the memory.
const REFILL_WINDOW: Duration = Duration::from_secs(60 * 60);
/// What a process may use just for running, which is not filling the memory.
const START_ALLOWANCE: u64 = 128 * MIB;
/// What the app processes add to the `oom_score_adj` of EdgeR: for the kernel,
/// half of the machine's memory.
const OOM_SCORE_STEP: i32 = 500;
const OOM_SCORE_MAX: i32 = 1000;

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
                "the process of this app was stopped because the server was running out of memory: it used {used} MB and its limit is {limit} MB; reduce the memory the app uses, or raise memoryMb in the manifest if it needs more"
            ),
        }
    }

    fn error(&self) -> IsolationError {
        IsolationError::new(MEMORY_LIMIT_CODE, self.message())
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
            "edger: an app process was killed for its memory. Raise memoryMb in the manifest or reduce the memory the app uses"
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
                    eprintln!("[edger] worker pid {pid} soft resource limit reached: {breach:?}");
                },
                |breach, usage: ProcessUsage| {
                    if breach == LimitBreach::HardRss {
                        monitored.kill(Some((usage.rss_bytes, MemoryKillCause::Worker)));
                    } else if monitored.kill(None) {
                        eprintln!(
                            "[edger] worker pid {pid} hard resource limit exceeded ({breach:?}); killed"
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

    /// Resolves when a limit kills the process.
    pub(crate) async fn killed(&self) {
        match &self.watch {
            Some(watch) => watch.process.killed.notified().await,
            None => std::future::pending().await,
        }
    }
}

/// Make the kernel choose this app process before EdgeR when the memory ends.
/// Raising the value needs no privilege. A failure does not stop the app.
pub(crate) fn prefer_for_oom_kill(pid: u32) {
    #[cfg(target_os = "linux")]
    if let Err(err) = raise_oom_score(Path::new("/proc"), pid) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                error = %err,
                "edger: oom_score_adj of an app process could not be raised; when the memory ends the kernel may choose EdgeR first"
            );
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn raise_oom_score(proc: &Path, pid: u32) -> std::io::Result<()> {
    let own = std::fs::read_to_string(proc.join("self/oom_score_adj"))?;
    let own: i32 = own.trim().parse().map_err(std::io::Error::other)?;
    let score = (own + OOM_SCORE_STEP).min(OOM_SCORE_MAX);
    // No `create`: the file exists while the process does.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(proc.join(pid.to_string()).join("oom_score_adj"))?;
    std::io::Write::write_all(&mut file, score.to_string().as_bytes())
}

/// Watches the memory of the container: one per `edger` process.
pub struct MemoryGuard {
    container: ContainerMemory,
    observer: KillObserver,
    /// `Weak`: the guard never keeps a process, or its isolate, alive.
    processes: Mutex<Vec<Weak<WatchedProcess>>>,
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
            observer: Arc::new(observer),
            processes: Mutex::new(Vec::new()),
        })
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
                let mut pressure = Pressure::default();
                while let Some(guard) = guard.upgrade() {
                    guard.check(&mut pressure);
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
    fn check(&self, pressure: &mut Pressure) {
        if let Some((victim, since)) = &pressure.victim {
            if !victim.is_gone() && since.elapsed() < RELEASE_WAIT {
                return;
            }
            // The kernel's count follows the end of the process: look at it in
            // the next round.
            pressure.victim = None;
            return;
        }
        let Some(usage) = self.container.usage() else {
            return;
        };
        if !usage.above_threshold() {
            if std::mem::take(&mut pressure.killed_app) {
                pressure.relieved = Some(Relieved {
                    at: Instant::now(),
                    used: self
                        .candidates()
                        .into_iter()
                        .map(|candidate| (candidate.process.process_id.clone(), candidate.used))
                        .collect(),
                });
            }
            pressure.warned = false;
            return;
        }
        if let Some(bundle) = evict_running_bundle() {
            pressure.victim = Some((Victim::Bundle(bundle), Instant::now()));
            return;
        }
        let candidates = self.candidates();
        let refill = pressure
            .relieved
            .as_ref()
            .filter(|last| !pressure.killed_app && last.at.elapsed() < REFILL_WINDOW);
        let chosen = match refill {
            Some(last) => who_refilled(&candidates, last, usage.limit_bytes),
            None => closest_to_its_limit(&candidates),
        };
        let Some(chosen) = chosen else {
            if !std::mem::replace(&mut pressure.warned, true) {
                tracing::warn!(
                    container_used_mb = usage.used_bytes / MIB,
                    container_limit_mb = usage.limit_bytes / MIB,
                    "edger: the container is running out of memory and there is no app process to stop"
                );
            }
            return;
        };
        if chosen
            .process
            .kill(Some((chosen.used, MemoryKillCause::Container(usage))))
        {
            pressure.killed_app = true;
            pressure.victim = Some((Victim::App(Arc::clone(&chosen.process)), Instant::now()));
        }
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
                    limit: process.limit_bytes?.max(1),
                    process,
                })
            })
            .filter(|candidate| candidate.used > 0)
            .collect()
    }
}

/// What the guard remembers from one look to the next.
#[derive(Default)]
struct Pressure {
    /// What was stopped and has not released its memory yet, and since when.
    victim: Option<(Victim, Instant)>,
    /// An app process was killed since the usage went above the threshold.
    killed_app: bool,
    /// The last time a kill brought the usage back below the threshold.
    relieved: Option<Relieved>,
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

struct Relieved {
    at: Instant,
    /// What each process that was left used, by process id.
    used: HashMap<String, u64>,
}

struct Candidate {
    process: Arc<WatchedProcess>,
    used: u64,
    limit: u64,
}

/// The process with the largest usage for its own limit.
fn closest_to_its_limit(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates.iter().max_by(|a, b| {
        let a_share = u128::from(a.used) * u128::from(b.limit);
        let b_share = u128::from(b.used) * u128::from(a.limit);
        a_share.cmp(&b_share).then(a.used.cmp(&b.used))
    })
}

/// The memory is full again after a kill. By share of the own limit, an app
/// with a large `memoryMb` could fill the container again and again while its
/// neighbors, closer to their small limits, die for it. So the one that falls
/// is the largest process of the app that grew the most since then. When no
/// app grew by 5% of the container, what is there simply does not fit, and it
/// is the largest process of all.
fn who_refilled<'a>(
    candidates: &'a [Candidate],
    last: &Relieved,
    container_limit: u64,
) -> Option<&'a Candidate> {
    fn app(candidate: &Candidate) -> (&Option<String>, &String) {
        let owner = &candidate.process.owner;
        (&owner.namespace, &owner.worker)
    }
    let mut grown: HashMap<_, u64> = HashMap::new();
    for candidate in candidates {
        let before = last
            .used
            .get(&candidate.process.process_id)
            .copied()
            .unwrap_or(START_ALLOWANCE);
        *grown.entry(app(candidate)).or_default() += candidate.used.saturating_sub(before);
    }
    let filler = grown
        .into_iter()
        .max_by_key(|(_, bytes)| *bytes)
        .filter(|(_, bytes)| *bytes >= container_limit / 20)
        .map(|(app, _)| app);
    candidates
        .iter()
        .filter(|candidate| filler.is_none_or(|filler| filler == app(candidate)))
        .max_by_key(|candidate| candidate.used)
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
        let mut pressure = Pressure {
            victim: Some((Victim::App(process(&victim)), Instant::now())),
            ..Pressure::default()
        };
        for _ in 0..3 {
            guard.check(&mut pressure);
            assert!(!neighbor.was_killed());
        }
        victim.watch = None;
        // The round that sees it gone does not choose: the count of the
        // container may be older than that.
        guard.check(&mut pressure);
        assert!(!neighbor.was_killed());
        assert!(pressure.victim.is_none(), "the next round may choose");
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
            message.contains("server was running out of memory"),
            killed[1],
            "the reason is the one of the limit that killed it: {message}"
        );
    }

    #[test]
    fn a_score_that_cannot_be_written_is_only_reported() {
        let proc = tempfile::tempdir().unwrap();
        std::fs::create_dir(proc.path().join("self")).unwrap();
        std::fs::write(proc.path().join("self/oom_score_adj"), "900\n").unwrap();
        assert!(raise_oom_score(proc.path(), 7).is_err());
        prefer_for_oom_kill(u32::MAX);

        std::fs::create_dir(proc.path().join("7")).unwrap();
        std::fs::write(proc.path().join("7/oom_score_adj"), "").unwrap();
        raise_oom_score(proc.path(), 7).unwrap();
        let written = std::fs::read_to_string(proc.path().join("7/oom_score_adj")).unwrap();
        assert_eq!(written, "1000", "never above what the kernel accepts");
    }
}
