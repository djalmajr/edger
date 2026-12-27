//! One workerd process: its start, whether it still answers, and its end.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use edger_core::{IsolationError, WorkerConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{WORKERD_IO, WORKERD_SPAWN_FAILED};
use crate::memory_guard::WatchedChild;
use crate::multiproc::{
    drain_console, stderr_tail_text, ConsoleLogContext, ConsoleLogSender, ConsoleStream,
    PROCESS_SEQUENCE,
};
use crate::oom::prefer_for_oom_kill;
use crate::MemoryGuard;

/// How long a process may take to refuse a malformed request before it counts as
/// hung. An idle one takes less than 1 ms, one in a loop never answers, and one
/// that only has a lot to compute answers as soon as it stops.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);
/// The same for one try while the process starts, which is repeated.
const START_TRY_LIMIT: Duration = Duration::from_secs(1);
/// Not HTTP: workerd answers 400 by itself, and the app never sees it.
const MALFORMED_REQUEST: &[u8] = b"X\r\n\r\n";
/// Added to `shutdownGrace`, which may be zero: an idle workerd takes a few
/// milliseconds to end.
const STOP_MARGIN: Duration = Duration::from_millis(500);
/// (EDG-153) How long the requests of a process that has to give the data of its
/// app back may take to end, and then the process itself.
const DATA_VISITS_LIMIT: Duration = Duration::from_secs(10);
const DATA_STOP_LIMIT: Duration = Duration::from_secs(1);
/// Between two looks at a process that is starting or ending.
const LOOK_AGAIN: Duration = Duration::from_millis(5);

pub(super) struct ProcessIdentity {
    pub worker: ConsoleLogContext,
    pub console: Option<ConsoleLogSender>,
    pub memory_guard: Option<Arc<MemoryGuard>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Health {
    Answers,
    /// A request ended badly, and the process was asked for an answer.
    Suspect,
    Dead,
}

/// The requests that a process serves, and whether it takes others.
#[derive(Clone, Copy, Default)]
struct Visits {
    open: usize,
    closed: bool,
}

/// One request that a process serves.
pub(super) struct Visit(Arc<WorkerdProcess>);

impl Drop for Visit {
    fn drop(&mut self) {
        self.0.visits.send_modify(|visits| visits.open -= 1);
    }
}

/// (EDG-153) Counts the processes that have data, see `WorkerdRuntime`.
pub(super) struct DataHeld(watch::Sender<usize>);

impl DataHeld {
    pub(super) fn new(held: &watch::Sender<usize>) -> Self {
        held.send_modify(|held| *held += 1);
        Self(held.clone())
    }
}

impl Drop for DataHeld {
    fn drop(&mut self) {
        self.0.send_modify(|held| *held -= 1);
    }
}

/// The data that a process starts with, and what keeps count of it.
pub(super) struct ProcessData {
    #[cfg(unix)]
    pub folder: super::data::LockedFolder,
    pub held: DataHeld,
}

pub(super) struct WorkerdProcess {
    child: WatchedChild,
    id: String,
    socket: PathBuf,
    health: watch::Sender<Health>,
    visits: watch::Sender<Visits>,
    /// After the child, whose drop kills it.
    _data: Option<DataHeld>,
    /// The socket, the configuration and what workerd stores.
    _workdir: TempDir,
}

fn spawn_failed(message: impl Into<String>) -> IsolationError {
    IsolationError::new(WORKERD_SPAWN_FAILED, message)
}

impl WorkerdProcess {
    /// Start workerd with `configuration` and wait until it serves. Dropping the
    /// future kills what it started.
    pub(super) async fn start(
        binary: &Path,
        configuration: String,
        secrets: Vec<(String, String)>,
        config: &WorkerConfig,
        identity: ProcessIdentity,
        data: Option<ProcessData>,
        deadline: Instant,
    ) -> Result<Self, IsolationError> {
        // 0700, and removed with the process.
        let workdir = tempfile::Builder::new()
            .prefix("edger-workerd-")
            .tempdir()
            .map_err(|err| spawn_failed(format!("no working directory: {err}")))?;
        let socket = workdir.path().join("w.sock");
        std::fs::write(workdir.path().join("wrangler.json"), configuration)
            .map_err(|err| spawn_failed(format!("the configuration was not written: {err}")))?;

        let mut command = Command::new(binary);
        command
            .arg("serve")
            // workerd reads a wrangler configuration only with this flag.
            .arg("--experimental")
            .arg("-s")
            .arg(format!("http=unix:{}", socket.display()))
            // Where it starts: the folder of the app, opened and locked, or
            // the one below.
            .args(["--data-dir", "."])
            .arg(workdir.path().join("wrangler.json"))
            // Nothing of EdgeR goes to the process: only the secrets of the app.
            .env_clear()
            .envs(secrets)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // A signal of the terminal is for EdgeR, which ends its apps after
            // the requests.
            .process_group(0);
        // Neither place is for who reads the reason of a failure.
        let mut places = vec![(workdir.path().display().to_string(), "the configuration")];
        let held = match data {
            Some(ProcessData {
                #[cfg(unix)]
                folder,
                held,
            }) => {
                #[cfg(unix)]
                places.extend(folder.location().map(|path| (path, "the data")));
                #[cfg(unix)]
                folder.give_to(&mut command);
                Some(held)
            }
            None => {
                let empty = workdir.path().join("data");
                std::fs::create_dir(&empty)
                    .map_err(|err| spawn_failed(format!("no working directory: {err}")))?;
                command.current_dir(empty);
                None
            }
        };
        let mut child = spawn_tied_to_edger(command)
            .await
            .map_err(|err| spawn_failed(format!("{} did not start: {err}", binary.display())))?;

        let id = format!(
            "{}-{}",
            child.id().unwrap_or_default(),
            PROCESS_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        if let Some(pid) = child.id() {
            prefer_for_oom_kill(pid);
        }
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(20)));
        let console = Some(identity.worker.clone());
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(drain_console(
                stdout,
                ConsoleStream::Stdout,
                identity.console.clone(),
                console.clone(),
                id.clone(),
                None,
            ));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(drain_console(
                stderr,
                ConsoleStream::Stderr,
                identity.console,
                console,
                id.clone(),
                Some(Arc::clone(&stderr_tail)),
            ));
        }
        // Watched from the start: a module can also leak while it loads.
        let child = WatchedChild::watch(
            child,
            &id,
            identity.worker,
            crate::limits::ResourceLimits::from_config(config),
            identity.memory_guard.as_deref(),
        );

        // workerd answers only after it loaded the app; one that does not load
        // ends the process.
        let reason = loop {
            if child.was_killed() || child.has_ended() {
                break "the process ended while it started";
            }
            if answers(&socket, deadline.min(Instant::now() + START_TRY_LIMIT)).await {
                return Ok(Self {
                    child,
                    id,
                    socket,
                    health: watch::Sender::new(Health::Answers),
                    visits: watch::Sender::new(Visits::default()),
                    _data: held,
                    _workdir: workdir,
                });
            }
            if Instant::now() >= deadline {
                break "the process was not ready in time";
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        };
        child.kill_now();
        if let Some(err) = child.memory_error() {
            return Err(err);
        }
        // What it wrote last is still on its way.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut said = stderr_tail_text(&stderr_tail);
        for (place, name) in places {
            said = said.replace(&place, name);
        }
        Err(spawn_failed(format!("{reason}: {said}")))
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Count one more request. `None` when the process takes no more.
    pub(super) fn begin_visit(self: &Arc<Self>) -> Option<Visit> {
        let begun = self.visits.send_if_modified(|visits| {
            if !visits.closed {
                visits.open += 1;
            }
            !visits.closed
        });
        begun.then(|| Visit(Arc::clone(self)))
    }

    /// (EDG-153) Take no more requests, let the ones in progress end within
    /// [`DATA_VISITS_LIMIT`], and end the process, by force if it has to be. The
    /// data of the app is free when it is gone.
    pub(super) fn give_data_back(self: &Arc<Self>) {
        self.visits.send_modify(|visits| visits.closed = true);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.child.kill_now();
            return;
        };
        let process = Arc::clone(self);
        runtime.spawn(async move {
            let mut visits = process.visits.subscribe();
            let ended = visits.wait_for(|visits| visits.open == 0);
            let _ = tokio::time::timeout(DATA_VISITS_LIMIT, ended).await;
            if !process.stop_within(DATA_STOP_LIMIT).await {
                process.child.kill_now();
            }
        });
    }

    pub(super) async fn connect(&self) -> Result<UnixStream, IsolationError> {
        UnixStream::connect(&self.socket)
            .await
            .map_err(|err| self.failure(&format!("connect failed: {err}")))
    }

    /// The error of a request that lost its connection.
    pub(super) fn failure(&self, reason: &str) -> IsolationError {
        self.child
            .memory_error()
            .unwrap_or_else(|| IsolationError::new(WORKERD_IO, reason))
    }

    pub(super) fn memory_error(&self) -> Option<IsolationError> {
        self.child.memory_error()
    }

    pub(super) fn is_alive(&self) -> bool {
        *self.health.borrow() != Health::Dead && !self.child.was_killed() && !self.child.has_ended()
    }

    /// Wait for the end of the question of [`Self::suspect`], if there is one.
    pub(super) async fn settled(&self) {
        let mut health = self.health.subscribe();
        // An error means that the sender is gone, and `self` holds it.
        let _ = health.wait_for(|health| *health != Health::Suspect).await;
    }

    /// A request ended without its answer: ask the process for one, and kill it
    /// when it gives none. A process that never lets go of the CPU serves
    /// nobody, and all of its requests fail with it. One question at a time for
    /// the whole process, however many requests end together.
    pub(super) fn suspect(self: &Arc<Self>) {
        let asks = self.health.send_if_modified(|health| {
            let asks = *health == Health::Answers;
            if asks {
                *health = Health::Suspect;
            }
            asks
        });
        if !asks {
            return;
        }
        let process = Arc::clone(self);
        tokio::spawn(async move {
            let health = if answers(&process.socket, Instant::now() + ANSWER_LIMIT).await {
                Health::Answers
            } else {
                if process.child.kill_now() {
                    tracing::warn!(
                        process_id = %process.id,
                        "workerd process gave no answer in {} ms after a request that did not end; killed",
                        ANSWER_LIMIT.as_millis()
                    );
                }
                Health::Dead
            };
            process.health.send_replace(health);
        });
    }

    /// Ask the process to end, and wait for about `grace`. It is killed with its
    /// last reference, so `false` only says that it did not end by itself.
    pub(super) async fn stop(&self, grace: Duration) -> bool {
        self.stop_within(grace + STOP_MARGIN).await
    }

    async fn stop_within(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        self.child.ask_to_end();
        while !self.child.has_ended() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
        true
    }
}

/// Whether the process behind `socket` answers before `deadline`.
async fn answers(socket: &Path, deadline: Instant) -> bool {
    let answer = async {
        let mut stream = UnixStream::connect(socket).await?;
        stream.write_all(MALFORMED_REQUEST).await?;
        stream.read(&mut [0; 16]).await
    };
    matches!(tokio::time::timeout_at(deadline, answer).await, Ok(Ok(read)) if read > 0)
}

/// Start a process that ends with EdgeR, even when EdgeR is killed.
///
/// workerd does not notice that nobody uses its socket any more. Linux can kill
/// it when its parent dies, but what counts as the parent is the THREAD that
/// started it, and the threads of the async runtime can end before EdgeR does:
/// one thread that lives as long as EdgeR starts them all.
async fn spawn_tied_to_edger(command: Command) -> std::io::Result<Child> {
    type Job = (
        Command,
        tokio::runtime::Handle,
        tokio::sync::oneshot::Sender<std::io::Result<Child>>,
    );
    static STARTER: std::sync::OnceLock<std::sync::mpsc::Sender<Job>> = std::sync::OnceLock::new();
    let starter = STARTER.get_or_init(|| {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("edger-workerd".into())
            .spawn(move || {
                while let Ok((mut command, runtime, reply)) = queue.recv() {
                    let _entered = runtime.enter();
                    kill_with_parent(&mut command);
                    // A panic would end this thread, and every workerd with it.
                    let child = catch_unwind(AssertUnwindSafe(|| command.spawn()));
                    // With the copies of the descriptors that it gave to the
                    // child: from here on only the child has them.
                    drop(command);
                    // Nobody waiting: the child is dropped here, which kills it.
                    let _ = reply.send(child.unwrap_or_else(|_| {
                        Err(std::io::Error::other("the start of the process failed"))
                    }));
                }
            })
            // Reported below, by the closed channel.
            .ok();
        jobs
    });
    let gone = || std::io::Error::other("the thread that starts workerd is gone");
    let (reply, child) = tokio::sync::oneshot::channel();
    starter
        .send((command, tokio::runtime::Handle::current(), reply))
        .map_err(|_| gone())?;
    child.await.map_err(|_| gone())?
}

#[cfg(target_os = "linux")]
fn kill_with_parent(command: &mut Command) {
    let edger = std::process::id();
    // SAFETY: between `fork` and `exec` it only makes two system calls that are
    // async-signal-safe, and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // EdgeR died before the call above: no signal would come.
            if libc::getppid() as u32 != edger {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn kill_with_parent(_command: &mut Command) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// `PR_SET_PDEATHSIG` is about the thread that started the process, and one
    /// of the async runtime may end long before EdgeR.
    #[test]
    fn a_process_survives_the_thread_that_asked_for_it() {
        let asking = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut command = Command::new("sleep");
            command.arg("60");
            let child = runtime.block_on(spawn_tied_to_edger(command)).unwrap();
            child.id().unwrap()
        });
        let pid = asking.join().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // SAFETY: the process is a child of this one, and nobody waited for it.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert!(stat.contains("(sleep) S"), "it ended: {stat:?}");
    }
}
