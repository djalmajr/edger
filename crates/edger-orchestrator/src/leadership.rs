//! Which `edger` may change the shared volume (EDG-115).
//!
//! Two instances share one volume only while one replaces the other. The one
//! that holds [`LeaderLock`] is the leader: it alone accepts administration
//! changes, runs `release` commands and runs the cron. The other one stands by:
//! it serves visits and waits for the lock.
//!
//! The lock is an exclusive `flock` on `<first worker root>/.edger/leader.lock`.
//! It belongs to the open file of this process, so the kernel releases it on any
//! death, and `O_CLOEXEC` keeps it out of every child (Deno, `deno bundle`,
//! `release`). Apps cannot reach the file: their processes read only their own
//! version directory, and the files API is confined to it too.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use edger_core::CoreError;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::Instrument;

/// Error code of a change refused by an instance that is not the leader.
pub const STANDBY_CODE: &str = "EDGER_STANDBY";

/// `Retry-After` of that refusal, in seconds.
pub const STANDBY_RETRY_AFTER_SECS: u64 = 5;

/// How long the exit waits for changes that nobody waits for any more, when it
/// has no other limit (`EDGER_HTTP_DRAIN_MS=0`). It is the time a `release`
/// command has when somebody does.
pub const UNATTENDED_CHANGE_LIMIT: Duration = crate::deploy::RELEASE_TIMEOUT;

const LOCK_DIR: &str = ".edger";
const LOCK_FILE: &str = "leader.lock";
/// (EDG-148) See [`LeaderLock::try_from_standby`].
const TRY_FILE: &str = "takeover.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeadershipRole {
    Leader,
    Standby,
    /// Got the shutdown signal. Never leads (again).
    Stopping,
}

impl LeadershipRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Standby => "standby",
            Self::Stopping => "stopping",
        }
    }
}

#[derive(Debug)]
struct State {
    role: LeadershipRole,
    changed_at: SystemTime,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<State>,
    /// Changes in progress. Raised only under `state`, so that no change starts
    /// after the role was taken away.
    changes: watch::Sender<Changes>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Changes {
    running: usize,
    /// The running ones whose request is still being handled: neither answered
    /// nor dropped by its client.
    attended: usize,
}

/// The role of this instance, shared by the router, the metrics and the
/// handover. A new one is the leader: only the binary puts itself on standby.
#[derive(Clone, Debug)]
pub struct Leadership {
    inner: Arc<Inner>,
}

impl Default for Leadership {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    role: LeadershipRole::Leader,
                    changed_at: SystemTime::now(),
                }),
                changes: watch::channel(Changes::default()).0,
            }),
        }
    }
}

impl Leadership {
    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn role(&self) -> LeadershipRole {
        self.state().role
    }

    pub fn is_leader(&self) -> bool {
        self.role() == LeadershipRole::Leader
    }

    /// When the role last changed, in Unix seconds; the start of the process
    /// when it never did.
    pub fn changed_at_unix(&self) -> u64 {
        self.state()
            .changed_at
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }

    /// Change the role; `false` when it did not change. `Stopping` is final.
    pub fn set_role(&self, role: LeadershipRole) -> bool {
        let previous = {
            let mut state = self.state();
            if state.role == role || state.role == LeadershipRole::Stopping {
                return false;
            }
            state.changed_at = SystemTime::now();
            std::mem::replace(&mut state.role, role)
        };
        tracing::info!(
            role = role.as_str(),
            previous = previous.as_str(),
            "leadership changed"
        );
        true
    }

    /// Start one change of the shared state, or refuse it with
    /// [`STANDBY_CODE`]. The change lasts until every clone of the permit is
    /// dropped.
    pub fn begin_change(&self) -> Result<ChangePermit, CoreError> {
        let state = self.state();
        if state.role != LeadershipRole::Leader {
            // The code is repeated in the message because an MCP tool failure
            // carries only the status and the message.
            return Err(CoreError::new(
                STANDBY_CODE,
                format!(
                    "this instance is not accepting changes ({STANDBY_CODE}): another one is taking over; try again shortly"
                ),
            ));
        }
        self.inner
            .changes
            .send_modify(|changes| changes.running += 1);
        Ok(ChangePermit(Arc::new(RunningChange(Arc::clone(
            &self.inner,
        )))))
    }

    /// Wait for the changes in progress; whether all of them ended. Without a
    /// deadline the ones somebody waits for have the time they take, and the
    /// others [`UNATTENDED_CHANGE_LIMIT`] after them.
    pub async fn changes_ended(&self, deadline: Option<Instant>) -> bool {
        let mut changes = self.inner.changes.subscribe();
        let deadline = match deadline {
            Some(deadline) => deadline,
            None => {
                let _ = changes.wait_for(|changes| changes.attended == 0).await;
                Instant::now() + UNATTENDED_CHANGE_LIMIT
            }
        };
        let ended = async {
            let _ = changes.wait_for(|changes| changes.running == 0).await;
        };
        tokio::time::timeout_at(deadline, ended).await.is_ok()
    }
}

#[derive(Debug)]
struct RunningChange(Arc<Inner>);

impl Drop for RunningChange {
    fn drop(&mut self) {
        self.0.changes.send_modify(|changes| changes.running -= 1);
    }
}

/// One change in progress, see [`Leadership::begin_change`].
#[derive(Clone, Debug)]
pub struct ChangePermit(Arc<RunningChange>);

struct Attended(Arc<Inner>);

impl Attended {
    fn new(change: &ChangePermit) -> Self {
        let inner = Arc::clone(&change.0 .0);
        inner.changes.send_modify(|changes| changes.attended += 1);
        Self(inner)
    }
}

impl Drop for Attended {
    fn drop(&mut self) {
        self.0.changes.send_modify(|changes| changes.attended -= 1);
    }
}

tokio::task_local! {
    static CURRENT_CHANGE: ChangePermit;
}

impl ChangePermit {
    /// Run `work` as this change: what it leaves behind in another thread or
    /// task keeps the permit through [`current_change`].
    pub async fn cover<F: Future>(self, work: F) -> F::Output {
        let _attended = Attended::new(&self);
        CURRENT_CHANGE.scope(self, work).await
    }
}

/// The change this task is running, if any. Work that outlives a dropped
/// request (`spawn_blocking`, a detached task) keeps it until it really ends;
/// otherwise the lock could be released while the disk is still changing.
pub fn current_change() -> Option<ChangePermit> {
    CURRENT_CHANGE.try_with(Clone::clone).ok()
}

/// (EDG-142) Run `work` in a task of its own and wait for it: a client that goes
/// away stops the wait, never the work. The task is part of the change of the
/// caller until it ends, so the shutdown waits for it as for any other
/// ([`Leadership::changes_ended`]). A panic goes on in who waits.
pub async fn to_the_end<F>(work: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let work = crate::sqlite_store::same_request(work).in_current_span();
    let task = match current_change() {
        Some(change) => tokio::spawn(CURRENT_CHANGE.scope(change, work)),
        None => tokio::spawn(work),
    };
    match task.await {
        Ok(output) => output,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Only the end of the runtime cancels it, and it ends this too.
            Err(_) => std::future::pending().await,
        },
    }
}

/// (EDG-222) Run `work` after the answer, as part of the change of the caller: the
/// shutdown waits for it, and the lock stays until it ends.
pub fn in_background(work: impl Future<Output = ()> + Send + 'static) {
    let work = work.in_current_span();
    match current_change() {
        Some(change) => tokio::spawn(CURRENT_CHANGE.scope(change, work)),
        None => tokio::spawn(work),
    };
}

/// Outcome of one attempt to take the lock.
#[derive(Debug)]
pub enum LockAttempt {
    Held(HeldLock),
    /// Another process holds it.
    Busy,
    /// The file is there, or may be, and this process is not allowed to open it:
    /// whether another one holds the lock cannot be known.
    Denied(std::io::Error),
}

/// The lock while it is held; dropping it releases it.
#[derive(Debug)]
pub struct HeldLock {
    #[cfg(unix)]
    file: std::os::fd::OwnedFd,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // Explicit, and not only by closing the descriptor: a child between
        // `fork` and `exec` still has a copy of it.
        #[cfg(unix)]
        let _ = rustix::fs::flock(&self.file, rustix::fs::FlockOperation::Unlock);
    }
}

/// Outcome of one attempt of an instance on standby.
#[derive(Debug)]
pub enum StandbyAttempt {
    Held(TakeoverLock),
    /// A leader has the lock.
    Leader,
    /// There is no leader: another instance on standby has the lock, to look at
    /// it or to read the state.
    Trying,
    /// As in [`LockAttempt::Denied`].
    Denied(std::io::Error),
}

/// The lock while its holder does not lead yet. The fields are dropped in this
/// order: without the mark, the lock would pass for the one of a leader.
#[derive(Debug)]
pub struct TakeoverLock {
    lock: HeldLock,
    /// `None` when the file of the mark cannot be used.
    _mark: Option<HeldLock>,
}

impl TakeoverLock {
    /// From here on the holder is the leader for the others.
    pub fn lead(self) -> HeldLock {
        self.lock
    }
}

#[derive(Clone, Debug)]
pub struct LeaderLock {
    path: PathBuf,
}

impl LeaderLock {
    /// The lock of the instances that use `worker_roots`. When the first root is
    /// itself an app, the file goes next to it, out of its reach, like the other
    /// operational state.
    pub fn for_worker_roots(worker_roots: &[PathBuf]) -> Option<Self> {
        let root = crate::manifest_loader::pointer_root_for_configured_root(worker_roots.first()?)?;
        Some(Self {
            path: root.join(LOCK_DIR).join(LOCK_FILE),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// (EDG-234) The Unix socket, next to the lock, on which the leader
    /// serves the same router for an instance on standby to forward to.
    /// Only bound while this process holds the lock.
    pub fn socket_path(&self) -> PathBuf {
        self.path.parent().map_or_else(
            || PathBuf::from("leader.sock"),
            |parent| parent.join("leader.sock"),
        )
    }

    /// Try to take the lock, without waiting. An error means that the lock does
    /// not work here (no `flock`, nowhere to create the file), never that another
    /// instance holds it.
    #[cfg(unix)]
    pub fn try_acquire(&self) -> std::io::Result<LockAttempt> {
        use rustix::fs::{flock, fstat, stat, FlockOperation};
        use rustix::io::Errno;

        // Another turn only when the file was replaced between the open and the
        // lock: a lock on a file that is no longer there excludes nobody.
        for _ in 0..8 {
            let file = match open_lock(&self.path) {
                Ok(file) => file,
                Err(error) => return self.not_opened(error),
            };
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(Errno::WOULDBLOCK) => return Ok(LockAttempt::Busy),
                Err(error) => return Err(error.into()),
            }
            let held = HeldLock { file };
            let locked = fstat(&held.file)?;
            match stat(&self.path) {
                Ok(there) if (there.st_dev, there.st_ino) == (locked.st_dev, locked.st_ino) => {
                    return Ok(LockAttempt::Held(held));
                }
                Ok(_) | Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(std::io::Error::other("the lock file keeps being replaced"))
    }

    /// No permission says nothing about the lock, unless there is no file yet.
    #[cfg(unix)]
    fn not_opened(&self, error: rustix::io::Errno) -> std::io::Result<LockAttempt> {
        use rustix::io::Errno;

        let absent = matches!(rustix::fs::lstat(&self.path), Err(Errno::NOENT));
        if matches!(error, Errno::ACCESS | Errno::PERM) && !absent {
            Ok(LockAttempt::Denied(error.into()))
        } else {
            Err(error.into())
        }
    }

    #[cfg(not(unix))]
    pub fn try_acquire(&self) -> std::io::Result<LockAttempt> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// (EDG-148) [`Self::try_acquire`] for an instance on standby. It tells a
    /// leader from another instance on standby, which has the lock too while it
    /// reads the state, for as long as that takes.
    ///
    /// An instance on standby takes the shared mark (`takeover.lock`) before the
    /// lock and gives it back after it. So, when nobody has the mark and the lock
    /// is still taken, a leader has it. A mark that fails, or an instance without
    /// it, counts as a leader.
    #[cfg(unix)]
    pub fn try_from_standby(&self) -> std::io::Result<StandbyAttempt> {
        use rustix::fs::{flock, FlockOperation};
        use rustix::io::Errno;

        let mark = match open_lock(&self.path.with_file_name(TRY_FILE)) {
            Ok(file) => match flock(&file, FlockOperation::NonBlockingLockShared) {
                Ok(()) => Some(HeldLock { file }),
                // Another one is at the check below; the next attempt tells.
                Err(Errno::WOULDBLOCK) => return Ok(StandbyAttempt::Trying),
                Err(_) => None,
            },
            Err(_) => None,
        };
        match self.try_acquire()? {
            LockAttempt::Held(lock) => {
                return Ok(StandbyAttempt::Held(TakeoverLock { lock, _mark: mark }));
            }
            LockAttempt::Denied(error) => return Ok(StandbyAttempt::Denied(error)),
            LockAttempt::Busy => {}
        }
        let Some(mark) = mark else {
            return Ok(StandbyAttempt::Leader);
        };
        #[cfg(test)]
        tests::run_between_looks_hook();
        match flock(&mark.file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Ok(StandbyAttempt::Trying),
            Err(_) => return Ok(StandbyAttempt::Leader),
        }
        // Nobody can start an attempt now, and the one that had the lock before
        // may have ended.
        match self.try_acquire()? {
            LockAttempt::Busy => Ok(StandbyAttempt::Leader),
            LockAttempt::Held(_) => Ok(StandbyAttempt::Trying),
            LockAttempt::Denied(error) => Ok(StandbyAttempt::Denied(error)),
        }
    }

    #[cfg(not(unix))]
    pub fn try_from_standby(&self) -> std::io::Result<StandbyAttempt> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(unix)]
fn open_lock(path: &Path) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{open, Mode, OFlags};
    use rustix::io::Errno;
    use std::os::unix::fs::DirBuilderExt;

    if let Some(dir) = path.parent() {
        // A failure shows up in the open below. The mode is the one the app
        // secrets vault gives to the same directory.
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
    let common = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match open(
        path,
        OFlags::RDWR | OFlags::CREATE | common,
        Mode::from_raw_mode(0o600),
    ) {
        // `flock` needs no write access to a file that is already there.
        Err(Errno::ACCESS | Errno::ROFS | Errno::PERM) => {
            open(path, OFlags::RDONLY | common, Mode::empty())
        }
        opened => opened,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Runs once, between the two looks of `try_from_standby` at a taken lock.
        static BETWEEN_LOOKS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn run_between_looks_hook() {
        if let Some(hook) = BETWEEN_LOOKS.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    #[test]
    fn a_change_is_refused_out_of_leadership_and_waited_for_on_the_way_out() {
        let leadership = Leadership::default();
        let permit = leadership.begin_change().expect("a new one leads");
        assert!(leadership.set_role(LeadershipRole::Stopping));
        let refused = leadership.begin_change().expect_err("not the leader");
        assert_eq!(refused.code, "EDGER_STANDBY");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let soon = || Some(Instant::now() + Duration::from_millis(50));
            let copy = permit.clone();
            drop(permit);
            assert!(!leadership.changes_ended(soon()).await);
            drop(copy);
            assert!(leadership.changes_ended(soon()).await);
        });
    }

    /// EDG-115 F2: without a limit (`EDGER_HTTP_DRAIN_MS=0`), a change somebody
    /// waits for has the time it takes; one nobody waits for does not.
    #[tokio::test(start_paused = true)]
    async fn what_goes_on_after_the_answer_is_still_the_change() {
        let leadership = Leadership::default();
        let permit = leadership.begin_change().unwrap();
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        permit
            .cover(async {
                in_background(async {
                    let _ = ended.await;
                });
            })
            .await;
        let soon = Instant::now() + std::time::Duration::from_secs(1);
        assert!(!leadership.changes_ended(Some(soon)).await);
        end.send(()).unwrap();
        let later = Instant::now() + std::time::Duration::from_secs(60);
        assert!(leadership.changes_ended(Some(later)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_nobody_waits_for_has_a_limit_of_its_own() {
        let leadership = Leadership::default();
        let (answer, answered) = tokio::sync::oneshot::channel::<()>();
        let (end_work, work_ended) = tokio::sync::oneshot::channel::<()>();
        let permit = leadership.begin_change().unwrap();
        let request = tokio::spawn(permit.cover(async move {
            let change = current_change();
            tokio::spawn(async move {
                let _change = change;
                let _ = work_ended.await;
            });
            let _ = answered.await;
        }));
        let waiting = leadership.clone();
        let started = Instant::now();
        let wait = tokio::spawn(async move { waiting.changes_ended(None).await });
        tokio::time::sleep(UNATTENDED_CHANGE_LIMIT * 5).await;
        assert!(!wait.is_finished(), "the client is still there");

        request.abort();
        let _ = request.await;
        assert!(!wait.await.unwrap(), "the work did not end");
        let waited = started.elapsed();
        assert!(
            (UNATTENDED_CHANGE_LIMIT * 6..UNATTENDED_CHANGE_LIMIT * 6 + Duration::from_secs(1))
                .contains(&waited),
            "{waited:?}"
        );
        end_work.send(()).unwrap();
        assert!(leadership.changes_ended(None).await);
        drop(answer);
    }

    #[test]
    fn stopping_is_final() {
        let leadership = Leadership::default();
        assert!(leadership.set_role(LeadershipRole::Standby));
        assert!(leadership.set_role(LeadershipRole::Stopping));
        assert!(!leadership.set_role(LeadershipRole::Leader));
        assert_eq!(leadership.role(), LeadershipRole::Stopping);
    }

    #[cfg(unix)]
    mod lock {
        use super::*;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        fn lock_in(root: &Path) -> LeaderLock {
            LeaderLock::for_worker_roots(&[root.to_path_buf()]).unwrap()
        }

        #[test]
        fn one_holder_at_a_time_and_a_drop_frees_it() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            assert_eq!(lock.path(), root.path().join(".edger/leader.lock"));
            let LockAttempt::Held(held) = lock.try_acquire().unwrap() else {
                panic!("nobody holds it");
            };
            assert!(matches!(lock.try_acquire().unwrap(), LockAttempt::Busy));
            drop(held);
            assert!(matches!(lock.try_acquire().unwrap(), LockAttempt::Held(_)));
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(lock.path()), 0o600);
            assert_eq!(mode(lock.path().parent().unwrap()), 0o700);
        }

        /// EDG-148: who has the lock, for an instance on standby.
        #[test]
        fn another_attempt_is_not_a_leader() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            let attempt = || lock.try_from_standby().unwrap();
            let StandbyAttempt::Held(trying) = attempt() else {
                panic!("nobody holds it");
            };
            for _ in 0..3 {
                assert!(matches!(attempt(), StandbyAttempt::Trying));
            }
            // It leads from here on, with the lock it already had.
            let leader = trying.lead();
            for _ in 0..3 {
                assert!(matches!(attempt(), StandbyAttempt::Leader));
            }
            drop(leader);
            // An instance that boots as the leader never had the mark.
            let LockAttempt::Held(leader) = lock.try_acquire().unwrap() else {
                panic!("the last leader left");
            };
            assert!(matches!(attempt(), StandbyAttempt::Leader));
            drop(leader);
            let StandbyAttempt::Held(trying) = attempt() else {
                panic!("the last leader left");
            };
            drop(trying);
            assert!(matches!(attempt(), StandbyAttempt::Held(_)));
        }

        /// The other instance ends its attempt between the two looks at the lock:
        /// it was there for the first one, and still it is no leader.
        #[test]
        fn an_attempt_that_ends_meanwhile_is_not_a_leader() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            let during = |held: Box<dyn std::any::Any>| {
                BETWEEN_LOOKS.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || drop(held)));
                });
                let seen = lock.try_from_standby().unwrap();
                let ran = BETWEEN_LOOKS.with(|slot| slot.borrow().is_none());
                assert!(ran, "the lock was not taken at the first look");
                seen
            };
            let StandbyAttempt::Held(trying) = lock.try_from_standby().unwrap() else {
                panic!("nobody holds it");
            };
            assert!(matches!(during(Box::new(trying)), StandbyAttempt::Trying));
            // The control: a leader that stays is seen by the same way.
            let LockAttempt::Held(_leader) = lock.try_acquire().unwrap() else {
                panic!("the look gave the lock back");
            };
            assert!(matches!(during(Box::new(())), StandbyAttempt::Leader));
        }

        /// Without the mark every holder counts as a leader, as before EDG-148.
        #[test]
        fn without_the_mark_another_attempt_counts_as_a_leader() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            fs::create_dir_all(root.path().join(".edger/takeover.lock")).unwrap();
            let StandbyAttempt::Held(_trying) = lock.try_from_standby().unwrap() else {
                panic!("nobody holds it");
            };
            assert!(matches!(
                lock.try_from_standby().unwrap(),
                StandbyAttempt::Leader
            ));
        }

        #[test]
        fn a_child_does_not_inherit_the_lock() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            let LockAttempt::Held(held) = lock.try_acquire().unwrap() else {
                panic!("nobody holds it");
            };
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let inherited = fs::read_dir(format!("/proc/{}/fd", child.id()))
                .map(|entries| {
                    entries
                        .flatten()
                        .filter_map(|entry| fs::read_link(entry.path()).ok())
                        .any(|target| target == lock.path().canonicalize().unwrap())
                })
                .unwrap_or(false);
            drop(held);
            let free = matches!(lock.try_acquire().unwrap(), LockAttempt::Held(_));
            let _ = child.kill();
            let _ = child.wait();
            assert!(!inherited, "the child has the lock file open");
            assert!(free, "a live child holds the lock");
        }

        /// E7: a lock that does not work is an error, never `Busy`.
        #[test]
        fn a_lock_that_does_not_work_is_not_another_leader() {
            let root = tempfile::tempdir().unwrap();
            fs::write(root.path().join(".edger"), "a file where the dir goes").unwrap();
            assert!(lock_in(root.path()).try_acquire().is_err());

            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join(".edger")).unwrap();
            std::os::unix::fs::symlink(
                root.path().join("elsewhere"),
                root.path().join(".edger/leader.lock"),
            )
            .unwrap();
            assert!(lock_in(root.path()).try_acquire().is_err());
            assert!(!root.path().join("elsewhere").exists());
        }

        #[test]
        fn a_file_that_cannot_be_written_still_locks() {
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            drop(lock.try_acquire().unwrap());
            fs::set_permissions(lock.path(), fs::Permissions::from_mode(0o400)).unwrap();
            let LockAttempt::Held(_held) = lock.try_acquire().unwrap() else {
                panic!("nobody holds it");
            };
            assert!(matches!(lock.try_acquire().unwrap(), LockAttempt::Busy));
        }

        /// F3: a file that is there and cannot be opened may be held.
        #[test]
        fn a_file_without_permission_is_neither_free_nor_broken() {
            if rustix::process::geteuid().is_root() {
                eprintln!("skipped: root opens a file without permission");
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            let _held = lock.try_acquire().unwrap();
            let denied = || matches!(lock.try_acquire(), Ok(LockAttempt::Denied(_)));
            let mode = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            };
            mode(lock.path(), 0);
            assert!(denied());
            // As another user would find it: not even whether it is there.
            let dir = lock.path().parent().unwrap();
            mode(dir, 0);
            let hidden = denied();
            mode(dir, 0o700);
            assert!(hidden);
            mode(lock.path(), 0o600);
            assert!(matches!(lock.try_acquire().unwrap(), LockAttempt::Busy));
            fs::remove_file(lock.path()).unwrap();
            mode(dir, 0o500);
            let nowhere = lock.try_acquire();
            mode(dir, 0o700);
            assert!(nowhere.is_err(), "no file and no way to create it");
        }

        /// F3, class variants: these say that the lock does not work, with the
        /// file there or not.
        #[test]
        fn only_a_missing_permission_is_denied() {
            use rustix::io::Errno;
            let root = tempfile::tempdir().unwrap();
            let lock = lock_in(root.path());
            let broken = [Errno::ROFS, Errno::NOTSUP, Errno::NOLCK, Errno::NOTDIR];
            for present in [false, true] {
                if present {
                    drop(lock.try_acquire().unwrap());
                }
                for errno in broken {
                    assert!(lock.not_opened(errno).is_err(), "{errno:?} {present}");
                }
                for errno in [Errno::ACCESS, Errno::PERM] {
                    assert_eq!(lock.not_opened(errno).is_ok(), present, "{errno:?}");
                }
            }
        }

        /// Class variants: the first root decides, and a root that is itself an
        /// app keeps the lock out of the app.
        #[test]
        fn the_first_root_names_the_lock() {
            let base = tempfile::tempdir().unwrap();
            let (one, two) = (base.path().join("one"), base.path().join("two"));
            let app = base.path().join("app");
            fs::create_dir(&app).unwrap();
            fs::write(app.join("index.ts"), "").unwrap();

            let first = LeaderLock::for_worker_roots(&[one.clone(), two.clone()]).unwrap();
            let second = LeaderLock::for_worker_roots(&[two, one]).unwrap();
            let _held = first.try_acquire().unwrap();
            assert!(matches!(
                second.try_acquire().unwrap(),
                LockAttempt::Held(_)
            ));
            let of_app = LeaderLock::for_worker_roots(&[app]).unwrap();
            assert_eq!(of_app.path(), base.path().join(".edger/leader.lock"));
            assert!(LeaderLock::for_worker_roots(&[]).is_none());
        }
    }
}
