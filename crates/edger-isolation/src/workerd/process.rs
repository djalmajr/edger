//! One workerd process: its start, whether it still answers, and its end.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use edger_core::{IsolationError, WorkerConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::Instant;

use super::network::{only_tcp_port, AddressCheck, Gate, Rule};
use super::scheme::{name_scheme_header, STATE};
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
/// (EDG-230) To turn the configuration into the format of workerd, which takes
/// some 20 ms.
const COMPILE_LIMIT: Duration = Duration::from_secs(5);
/// Not HTTP: workerd answers 400 by itself, and the app never sees it.
const MALFORMED_REQUEST: &[u8] = b"X\r\n\r\n";
/// Added to `shutdownGrace`, which may be zero: an idle workerd takes a few
/// milliseconds to end.
const STOP_MARGIN: Duration = Duration::from_millis(500);
/// (EDG-153) How long the requests of a process that has to give the data of its
/// app back may take to end, and then the process itself.
const DATA_VISITS_LIMIT: Duration = Duration::from_secs(10);
const DATA_STOP_LIMIT: Duration = Duration::from_secs(1);
/// (EDG-163) How long a process may take to stop where it is.
const FREEZE_LIMIT: Duration = Duration::from_secs(1);
/// How long a process that refused a connection may take to end.
const REFUSED_LIMIT: Duration = Duration::from_secs(1);
/// Between two looks at a process that is starting or ending.
const LOOK_AGAIN: Duration = Duration::from_millis(5);

pub(super) struct ProcessIdentity {
    pub worker: ConsoleLogContext,
    pub console: Option<ConsoleLogSender>,
    pub memory_guard: Option<Arc<MemoryGuard>>,
    /// `None` for a process without a limit.
    pub network: Option<ProcessNetwork>,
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
    /// How many there were so far.
    begun: u64,
    closed: bool,
}

/// (EDG-163) A process that does not run until this is dropped.
pub(super) struct Stopped(Arc<WorkerdProcess>);

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.send(libc::SIGCONT);
    }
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

/// The child, and what counts it as one that has data. It counts until the child
/// ended, whoever still knows it: by then the kernel closed its descriptors, so
/// the lock of the data is free. A signal alone does not prove that.
struct Running {
    child: Arc<WatchedChild>,
    data: Mutex<Option<DataHeld>>,
}

impl Running {
    async fn ended(child: &WatchedChild) {
        while !child.has_ended() {
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    /// Resolves when the child ended, and its data are given back.
    async fn data_given_back(&self) {
        Self::ended(&self.child).await;
        drop(
            self.data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let data = self.data.get_mut().unwrap_or_else(PoisonError::into_inner);
        let Some(held) = data.take() else {
            return;
        };
        self.child.kill_now();
        // Without a runtime EdgeR itself is ending.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let child = Arc::clone(&self.child);
            runtime.spawn(async move {
                Self::ended(&child).await;
                drop(held);
            });
        }
    }
}

/// Why a process is not there any more.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessEnd {
    /// EdgeR closed it while it ran: for another process, or for good.
    Closed,
    /// By itself, or killed for its memory.
    Died,
    /// Killed because it gave no answer.
    Hung {
        /// How long ago the last one was.
        silent: Duration,
        /// A visit noticed it, so the work of a visit may be what took so long.
        visited: bool,
    },
}

pub(super) struct WorkerdProcess {
    /// Dropped before the directory of its socket.
    running: Running,
    worker: ConsoleLogContext,
    id: String,
    socket: PathBuf,
    health: watch::Sender<Health>,
    visits: watch::Sender<Visits>,
    /// When it answered last, a visit or a question.
    answered: Mutex<Instant>,
    /// The question of [`Self::ask_at_rest`] is on its way.
    asked: AtomicBool,
    /// Set by the one that killed it, see [`ProcessEnd::Hung`].
    hung: OnceLock<ProcessEnd>,
    /// EdgeR closed it, and it was still running.
    closed: AtomicBool,
    /// (EDG-230) It learns the scheme of a visitor from a header.
    says_scheme: bool,
    /// (EDG-231) Its calls go out by here.
    _gate: Option<Gate>,
    /// The socket, the configuration and what workerd stores.
    _workdir: TempDir,
}

/// The addresses that a process reaches.
pub(super) struct ProcessNetwork {
    pub(super) rules: Vec<Rule>,
    pub(super) check: AddressCheck,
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
        let mut written = workdir.path().join("wrangler.json");
        std::fs::write(&written, configuration)
            .map_err(|err| spawn_failed(format!("the configuration was not written: {err}")))?;
        // Never all the time there is: the process starts without it too.
        let limit = (deadline.saturating_duration_since(Instant::now()) / 2).min(COMPILE_LIMIT);
        let compiled = tokio::time::timeout(limit, compile(binary, workdir.path())).await;
        let compiled = compiled.unwrap_or_else(|_| Err("workerd compile took too long".into()));
        let says_scheme = compiled.is_ok();
        let folders = compiled.as_ref().map_or(&[][..], |(_, folders)| folders);

        let mut command = Command::new(binary);
        command
            .arg("serve")
            // workerd reads a wrangler configuration only with this flag.
            .arg("--experimental")
            .arg("-s")
            .arg(format!("http=unix:{}", socket.display()));
        // What it stores goes to where it starts: the folder of the app, opened
        // and locked, or the one below.
        match &compiled {
            Ok((file, _)) => {
                command.arg("--binary");
                written.clone_from(file);
            }
            Err(_) => {
                command.args(["--data-dir", "."]);
            }
        }
        command
            .arg(&written)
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
                // As workerd does it with `--data-dir`.
                #[cfg(unix)]
                for store in folders {
                    folder
                        .create(store)
                        .map_err(|err| spawn_failed(format!("no folder for a store: {err}")))?;
                }
                #[cfg(unix)]
                folder.give_to(&mut command);
                Some(held)
            }
            None => {
                let empty = workdir.path().join("data");
                std::fs::create_dir(&empty)
                    .and_then(|()| {
                        let mut stores = folders.iter().map(|store| empty.join(store));
                        stores.try_for_each(std::fs::create_dir_all)
                    })
                    .map_err(|err| spawn_failed(format!("no working directory: {err}")))?;
                command.current_dir(empty);
                None
            }
        };
        let gate = match identity.network {
            Some(ProcessNetwork { rules, check }) => {
                let (worker, console) = (identity.worker.clone(), identity.console.clone());
                let gate = Gate::open(rules, check, worker, console)
                    .await
                    .map_err(|err| spawn_failed(format!("no way out for the calls: {err}")))?;
                only_tcp_port(&mut command, gate.port()).map_err(|err| {
                    spawn_failed(format!(
                        "this system cannot keep the app to its allowNet, which needs Landlock for TCP (Linux 6.7 or newer): {err}. EDGER_WORKERD_ALLOW_NET=true starts without a limit the apps that declare no allowNet"
                    ))
                })?;
                command.env("HTTP_PROXY", gate.address());
                command.env("HTTPS_PROXY", gate.address());
                Some(gate)
            }
            None => None,
        };
        let mut child = spawn_tied_to_edger(command)
            .await
            .map_err(|err| spawn_failed(format!("{} did not start: {err}", binary.display())))?;

        let id = format!(
            "{}-{}",
            child.id().unwrap_or_default(),
            PROCESS_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        if let Some(gate) = &gate {
            gate.serves(&id);
        }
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
        let worker = identity.worker.clone();
        let child = Arc::new(WatchedChild::watch(
            child,
            &id,
            identity.worker,
            crate::limits::ResourceLimits::from_config(config),
            identity.memory_guard.as_deref(),
        ));
        let running = Running {
            child: Arc::clone(&child),
            data: Mutex::new(held),
        };

        // workerd answers only after it loaded the app; one that does not load
        // ends the process.
        let reason = loop {
            if child.was_killed() || child.has_ended() {
                break "the process ended while it started";
            }
            if answers(&socket, deadline.min(Instant::now() + START_TRY_LIMIT)).await {
                if let Err(reason) = &compiled {
                    tracing::warn!(
                        worker = %worker.worker,
                        version = %worker.version,
                        reason,
                        "request.url of this app begins with http:// for every visitor"
                    );
                }
                return Ok(Self {
                    running,
                    worker,
                    id,
                    socket,
                    health: watch::Sender::new(Health::Answers),
                    visits: watch::Sender::new(Visits::default()),
                    answered: Mutex::new(Instant::now()),
                    asked: AtomicBool::new(false),
                    hung: OnceLock::new(),
                    closed: AtomicBool::new(false),
                    says_scheme,
                    _gate: gate,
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

    pub(super) fn says_scheme(&self) -> bool {
        self.says_scheme
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Count one more request. `None` when the process takes no more.
    pub(super) fn begin_visit(self: &Arc<Self>) -> Option<Visit> {
        let begun = self.visits.send_if_modified(|visits| {
            if !visits.closed {
                visits.open += 1;
                visits.begun += 1;
            }
            !visits.closed
        });
        begun.then(|| Visit(Arc::clone(self)))
    }

    /// (EDG-153) Take no more requests, let the ones in progress end within
    /// [`DATA_VISITS_LIMIT`], and end the process, by force if it has to be. The
    /// data of the app is free when it is gone.
    pub(super) fn give_data_back(self: &Arc<Self>) {
        self.closed.store(self.is_alive(), Ordering::Release);
        self.visits.send_modify(|visits| visits.closed = true);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.child().kill_now();
            return;
        };
        let process = Arc::clone(self);
        runtime.spawn(async move {
            let mut visits = process.visits.subscribe();
            let ended = visits.wait_for(|visits| visits.open == 0);
            tokio::select! {
                _ = tokio::time::timeout(DATA_VISITS_LIMIT, ended) => {}
                // What its visits still do does not need the data.
                () = Running::ended(process.child()) => {}
            }
            if !process.stop_within(DATA_STOP_LIMIT).await {
                process.child().kill_now();
            }
            process.running.data_given_back().await;
        });
    }

    fn child(&self) -> &WatchedChild {
        &self.running.child
    }

    /// `None` while it runs.
    pub(super) fn ending(&self) -> Option<ProcessEnd> {
        if let Some(hung) = self.hung.get() {
            Some(*hung)
        } else if self.closed.load(Ordering::Acquire) {
            Some(ProcessEnd::Closed)
        } else if !self.is_alive() {
            Some(ProcessEnd::Died)
        } else {
            None
        }
    }

    pub(super) async fn connect(&self) -> std::io::Result<UnixStream> {
        UnixStream::connect(&self.socket).await
    }

    pub(super) fn not_connected(&self, err: &std::io::Error) -> IsolationError {
        self.failure(&format!("connect failed: {err}"))
    }

    /// Whether the process ends in a moment. The system closes its socket before it
    /// can be seen as gone.
    pub(super) async fn ends_soon(&self) -> bool {
        let ended = Running::ended(self.child());
        tokio::time::timeout(REFUSED_LIMIT, ended).await.is_ok()
    }

    /// The error of a request that lost its connection.
    pub(super) fn failure(&self, reason: &str) -> IsolationError {
        self.memory_error()
            .unwrap_or_else(|| IsolationError::new(WORKERD_IO, reason))
    }

    pub(super) fn memory_error(&self) -> Option<IsolationError> {
        self.child().memory_error()
    }

    pub(super) fn is_alive(&self) -> bool {
        *self.health.borrow() != Health::Dead
            && !self.child().was_killed()
            && !self.child().has_ended()
    }

    /// Wait for the end of the question of [`Self::suspect`], if there is one.
    pub(super) async fn settled(&self) {
        let mut health = self.health.subscribe();
        // An error means that the sender is gone, and `self` holds it.
        let _ = health.wait_for(|health| *health != Health::Suspect).await;
    }

    /// Ask the process for an answer, and kill it when it gives none, after a
    /// request that ended without its own. A process that never lets go of the
    /// CPU serves nobody, and all of its requests fail with it. One question at a
    /// time for the whole process, whoever asks.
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
            let health = if process.answers().await {
                Health::Answers
            } else {
                process.kill_silent(true);
                Health::Dead
            };
            process.health.send_replace(health);
        });
    }

    /// (EDG-153) The same question for a process that also works without
    /// requests, while it has none: a request may compute for longer than an
    /// answer takes, and its own time limit says when that is too long. One that
    /// begins before the answer does not wait for it, and ends the question.
    /// `false` when there was nothing to ask now.
    pub(super) fn ask_at_rest(self: &Arc<Self>) -> bool {
        let visits = *self.visits.borrow();
        if visits.open > 0
            || visits.closed
            || *self.health.borrow() != Health::Answers
            || self.asked.swap(true, Ordering::AcqRel)
        {
            return false;
        }
        let process = Arc::clone(self);
        tokio::spawn(async move {
            let mut now = process.visits.subscribe();
            let crossed = now.wait_for(|now| now.begun != visits.begun || now.closed);
            let answers = tokio::select! {
                biased;
                _ = crossed => true,
                answers = process.answers() => answers,
            };
            if !answers && process.close_at_rest(visits.begun) {
                process.kill_silent(false);
            }
            process.asked.store(false, Ordering::Release);
        });
        true
    }

    /// Take no more requests, unless one began after the first `begun`: in one
    /// step, so that no request gets a process that is about to be killed. The
    /// next one starts another process.
    fn close_at_rest(&self, begun: u64) -> bool {
        self.visits.send_if_modified(|visits| {
            let at_rest = visits.begun == begun && !visits.closed;
            if at_rest {
                visits.closed = true;
                self.note_silence(false);
                self.health.send_replace(Health::Dead);
            }
            at_rest
        })
    }

    /// `false` when it ended, or gave no answer in time.
    async fn answers(&self) -> bool {
        let deadline = Instant::now() + ANSWER_LIMIT;
        loop {
            // Only silence counts: a connection may fail for a reason that is not
            // in the process.
            if answers(&self.socket, deadline).await {
                self.heard();
                return true;
            }
            if self.child().was_killed() || self.child().has_ended() {
                return false;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    /// Before the kill, so that nobody sees an end without its reason.
    fn note_silence(&self, visited: bool) -> bool {
        let runs = !self.child().was_killed() && !self.child().has_ended();
        if runs {
            let silent = self.answered().elapsed();
            let _ = self.hung.set(ProcessEnd::Hung { silent, visited });
        }
        runs
    }

    fn kill_silent(&self, visited: bool) {
        if self.note_silence(visited) && self.child().kill_now() {
            tracing::warn!(
                worker = %self.worker.worker,
                version = %self.worker.version,
                process_id = %self.id,
                "workerd process gave no answer in {} ms; killed",
                ANSWER_LIMIT.as_millis()
            );
        }
    }

    /// It just answered.
    pub(super) fn heard(&self) {
        *self.answered() = Instant::now();
    }

    fn answered(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.answered.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask the process to end, and wait for about `grace`. It is killed with its
    /// last reference, so `false` only says that it did not end by itself.
    pub(super) async fn stop(&self, grace: Duration) -> bool {
        self.stop_within(grace + STOP_MARGIN).await
    }

    /// (EDG-163) Stop it where it is, with every thread. `None` when it ended or
    /// did not stop in time. Killing it still works.
    pub(super) async fn freeze(process: Arc<Self>) -> Option<Stopped> {
        process.send(libc::SIGSTOP);
        let stopped = Stopped(Arc::clone(&process));
        let deadline = Instant::now() + FREEZE_LIMIT;
        while !process.has_stopped() {
            if process.child().has_ended() || Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Some(stopped)
    }

    fn send(&self, signal: libc::c_int) {
        if let Some(pid) = self.child().id() {
            // SAFETY: our child, not reaped while it has a PID.
            unsafe { libc::kill(pid as libc::pid_t, signal) };
        }
    }

    /// The signal is only on its way when `kill` returns: this is true once the
    /// last thread stopped.
    fn has_stopped(&self) -> bool {
        let Some(pid) = self.child().id() else {
            return false;
        };
        // SAFETY: `info` is a plain C struct that `waitid` fills in, and nothing
        // is reaped.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT;
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) == 0
                && info.si_pid() != 0
        }
    }

    /// (EDG-163) End it, by force after `grace`, and wait until it is gone.
    pub(super) async fn end(&self, grace: Duration) {
        if grace.is_zero() || !self.stop_within(grace).await {
            self.child().kill_now();
        }
        self.running.data_given_back().await;
    }

    async fn stop_within(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        self.child().ask_to_end();
        while !self.child().has_ended() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
        true
    }
}

/// (EDG-230) The `wrangler.json` in `workdir` in the format of workerd, with what
/// [`name_scheme_header`] adds. An error is for the log, and the process starts
/// without it.
///
/// That format takes no `--data-dir`. Instead, [`STATE`] is a link to where the
/// process starts, so all that the app stores goes to the same place as with one,
/// into folders that have to be there.
#[cfg(target_os = "linux")]
async fn compile(binary: &Path, workdir: &Path) -> Result<(PathBuf, Vec<String>), String> {
    let state = workdir.join(STATE);
    std::fs::create_dir_all(state.parent().unwrap_or(workdir))
        .and_then(|()| std::os::unix::fs::symlink("/proc/self/cwd", state))
        .map_err(|err| format!("no link to the data: {err}"))?;
    // It makes the folders of the stores where it runs, by that link too. Here
    // nobody uses them, and the directory of EdgeR may be read-only.
    let scratch = workdir.join("compile");
    std::fs::create_dir(&scratch).map_err(|err| format!("no place to compile: {err}"))?;
    // Without the secrets, so that no file ever has one.
    let output = Command::new(binary)
        .args(["compile", "--config-only"])
        .arg(workdir.join("wrangler.json"))
        .current_dir(&scratch)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| format!("workerd compile did not run: {err}"))?;
    if !output.status.success() {
        return Err(format!("workerd compile failed: {}", output.status));
    }
    let compiled = name_scheme_header(&output.stdout);
    let compiled = compiled.ok_or("workerd compile wrote something else")?;
    let file = workdir.join("config.bin");
    std::fs::write(&file, compiled.message)
        .map_err(|err| format!("the file was not written: {err}"))?;
    Ok((file, compiled.folders))
}

#[cfg(not(target_os = "linux"))]
async fn compile(_binary: &Path, _workdir: &Path) -> Result<(PathBuf, Vec<String>), String> {
    Err("only on Linux".into())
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

type Start = (
    Command,
    tokio::runtime::Handle,
    tokio::sync::oneshot::Sender<std::io::Result<Child>>,
);

/// The threads that start processes and have nothing to do now.
static IDLE_STARTERS: Mutex<Vec<std::sync::mpsc::Sender<Start>>> = Mutex::new(Vec::new());

/// Start a process that ends with EdgeR, even when EdgeR is killed.
///
/// A process may not notice that EdgeR is gone. Linux can kill it when its parent
/// dies, but what counts as the parent is the THREAD that started it, and the
/// threads of the async runtime can end before EdgeR does. So threads that live as
/// long as EdgeR start them, one process at a time each: when all are busy another
/// one begins, and a slow start holds no other app (EDG-155).
pub(crate) async fn spawn_tied_to_edger(command: Command) -> std::io::Result<Child> {
    let idle = idle_starters().pop();
    let starter = match idle {
        Some(starter) => starter,
        None => new_starter()?,
    };
    let gone = || std::io::Error::other("the thread that starts processes is gone");
    let (reply, child) = tokio::sync::oneshot::channel();
    starter
        .send((command, tokio::runtime::Handle::current(), reply))
        .map_err(|_| gone())?;
    child.await.map_err(|_| gone())?
}

fn idle_starters() -> std::sync::MutexGuard<'static, Vec<std::sync::mpsc::Sender<Start>>> {
    IDLE_STARTERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A thread that never ends: it holds the channel that it reads.
fn new_starter() -> std::io::Result<std::sync::mpsc::Sender<Start>> {
    let (starts, queue) = std::sync::mpsc::channel::<Start>();
    let itself = starts.clone();
    std::thread::Builder::new()
        .name("edger-starter".into())
        .spawn(move || {
            while let Ok((mut command, runtime, reply)) = queue.recv() {
                let _entered = runtime.enter();
                kill_with_parent(&mut command);
                // A panic would end this thread, and every process of it too.
                let child = catch_unwind(AssertUnwindSafe(|| command.spawn()));
                // With the copies of the descriptors that it gave to the
                // child: from here on only the child has them.
                drop(command);
                idle_starters().push(itself.clone());
                // Nobody waiting: the child is dropped here, which kills it.
                let _ = reply.send(child.unwrap_or_else(|_| {
                    Err(std::io::Error::other("the start of the process failed"))
                }));
            }
        })?;
    Ok(starts)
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

    /// One app whose start hangs does not hold the others, and what they started
    /// stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_start_holds_no_other() {
        let mut slow = Command::new("true");
        // SAFETY: one system call, between `fork` and `exec`.
        unsafe {
            slow.pre_exec(|| {
                libc::usleep(900_000);
                Ok(())
            });
        }
        let slow = tokio::spawn(spawn_tied_to_edger(slow));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let began = Instant::now();
        let mut started = Vec::new();
        for _ in 0..3 {
            let mut command = Command::new("sleep");
            command.arg("60").kill_on_drop(true);
            started.push(spawn_tied_to_edger(command).await.unwrap());
        }
        assert!(began.elapsed() < Duration::from_millis(500));
        assert!(!slow.is_finished());
        assert!(slow.await.unwrap().unwrap().wait().await.unwrap().success());
        for child in &mut started {
            assert!(child.try_wait().unwrap().is_none());
        }
    }
}
