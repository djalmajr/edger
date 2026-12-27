//! workerd as the engine of the JS apps of an installation (EDG-152,
//! experimental): apps built for Cloudflare Workers, without data yet.
//!
//! One process per version, shared by all of its slots. Each [`WorkerdIsolate`]
//! is a slot of the pool and serves one request at a time, so `maxProcesses` is
//! how many requests a version serves at once. The process starts with the first
//! slot that needs it and ends when the last one leaves. [`WorkerdRuntime::retire`]
//! closes the current process of a version to new slots: the ones that already
//! use it finish their requests there, and the next slot starts another process.
//!
//! Each request has a connection of its own, over a Unix socket in a directory
//! that only this process uses. To close it is how the app learns that the
//! client left or that the time ended. A closed connection says nothing about
//! the process, which may be in a loop: it is then asked for an answer, and
//! killed when it gives none ([`process::WorkerdProcess::suspect`]).

mod config;
mod process;
mod visit;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{
    AppSecretResolver, ExecutionKind, Isolate, IsolationError, SerializedRequest,
    SerializedResponse, TerminationOutcome, TerminationReport, WorkerConfig, WorkerRef,
    WorkerResponse,
};

pub use config::{
    check_workerd_app, has_wrangler_file, runs_on_workerd, WorkerdApp, WorkerdFiles,
    WORKERD_CONFIG_INVALID,
};
use process::{ProcessIdentity, WorkerdProcess};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::multiproc::{ConsoleLogContext, ConsoleLogSender, StreamDetachBudget};
use crate::MemoryGuard;

/// The process did not start, or was not ready in time.
pub const WORKERD_SPAWN_FAILED: &str = "WORKERD_SPAWN_FAILED";
/// The connection with the process failed: most often, the process ended.
pub const WORKERD_IO: &str = "WORKERD_IO";
/// The code of a request that ran out of time, as in the Deno process.
const TIMEOUT_CODE: &str = "UDS_TIMEOUT";

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// The limits of a response body, as the Deno process has them.
#[derive(Clone, Debug)]
pub struct WorkerdStreams {
    /// Bytes of one response that may wait for a slow client.
    pub detach_max_bytes: u64,
    /// The same for all the responses of the installation.
    pub budget: Arc<StreamDetachBudget>,
    /// Total duration when the manifest declares none; `0` is no limit.
    pub max_duration_default_ms: u64,
}

impl Default for WorkerdStreams {
    fn default() -> Self {
        Self {
            detach_max_bytes: 8 * 1024 * 1024,
            budget: Arc::new(StreamDetachBudget::new(64 * 1024 * 1024)),
            max_duration_default_ms: 0,
        }
    }
}

/// Whether the failure of a request leaves its slot ready for the next one. A
/// request that ran out of time only lost its own connection; the process, if
/// it no longer answers, is replaced before the next request.
pub fn workerd_slot_survives(err: &IsolationError) -> bool {
    // `TIMEOUT` is the limit of a buffered request (`execute_with_limits`).
    [TIMEOUT_CODE, "TIMEOUT"].contains(&err.code.as_str())
}

/// The version of the binary, which proves that it runs here.
pub async fn check_workerd_binary(binary: &Path) -> Result<String, IsolationError> {
    let failed = |reason: String| {
        IsolationError::new(
            WORKERD_SPAWN_FAILED,
            format!("{} --version failed: {reason}", binary.display()),
        )
    };
    let output = tokio::process::Command::new(binary)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(VERSION_TIMEOUT, output)
        .await
        .map_err(|_| failed(format!("no answer in {} s", VERSION_TIMEOUT.as_secs())))?
        .map_err(|err| failed(err.to_string()))?;
    // The other lines name what it was built with.
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.lines().next().unwrap_or_default().trim().to_owned();
    if !output.status.success() || !version.starts_with("workerd ") {
        return Err(failed(format!(
            "it is not workerd, or it cannot run here ({})",
            output.status
        )));
    }
    Ok(version)
}

/// The engine of one installation: which process each version uses now.
pub struct WorkerdRuntime {
    binary: PathBuf,
    streams: WorkerdStreams,
    console: Option<ConsoleLogSender>,
    secrets: Option<Arc<dyn AppSecretResolver>>,
    memory_guard: Option<Arc<MemoryGuard>>,
    /// By name (with its namespace) and version. `Weak`: the slots own it.
    current: Mutex<HashMap<(String, String), Weak<SharedProcess>>>,
    warned: Mutex<HashSet<(String, String)>>,
}

impl WorkerdRuntime {
    pub fn new(binary: impl Into<PathBuf>, streams: WorkerdStreams) -> Self {
        Self {
            binary: binary.into(),
            streams,
            console: None,
            secrets: None,
            memory_guard: None,
            current: Mutex::default(),
            warned: Mutex::default(),
        }
    }

    pub fn with_console(mut self, sender: Option<ConsoleLogSender>) -> Self {
        self.console = sender;
        self
    }

    pub fn with_app_secrets(mut self, resolver: Option<Arc<dyn AppSecretResolver>>) -> Self {
        self.secrets = resolver;
        self
    }

    pub fn with_memory_guard(mut self, guard: Arc<MemoryGuard>) -> Self {
        self.memory_guard = Some(guard);
        self
    }

    /// A slot for `worker`, in the process that its version uses now. Nothing
    /// starts yet.
    pub fn isolate(self: &Arc<Self>, worker: &WorkerRef) -> WorkerdIsolate {
        let key = (worker.name.clone(), worker.version.clone());
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = current.get(&key).and_then(Weak::upgrade);
        let shared = shared.unwrap_or_else(|| {
            let shared = Arc::new(SharedProcess::default());
            current.retain(|_, shared| shared.strong_count() > 0);
            current.insert(key, Arc::downgrade(&shared));
            shared
        });
        WorkerdIsolate {
            runtime: Arc::clone(self),
            worker: ConsoleLogContext {
                namespace: worker.namespace.clone(),
                worker: worker.name.clone(),
                version: worker.version.clone(),
            },
            shared,
            joined: false,
            grace: Duration::ZERO,
            truncated: false,
        }
    }

    /// No slot created from here on uses the process that `name` (one version,
    /// or all) uses now. The slots that have it keep it until they leave.
    pub fn retire(&self, name: &str, version: Option<&str>) {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(app, at), _| app != name || version.is_some_and(|version| version != at));
    }

    /// One `warn` per version for the fields that only matter on Cloudflare.
    fn warn_ignored(&self, worker: &ConsoleLogContext, ignored: &[&'static str]) {
        let version = (worker.worker.clone(), worker.version.clone());
        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
        if !ignored.is_empty() && warned.insert(version) {
            tracing::warn!(
                worker = %worker.worker,
                version = %worker.version,
                fields = ?ignored,
                "fields of the wrangler configuration that only say how to publish on Cloudflare are ignored"
            );
        }
    }
}

#[derive(Default)]
struct Members {
    slots: usize,
    process: Option<Arc<WorkerdProcess>>,
    /// The start in progress. It says why it failed to the slots that wait for
    /// it, and to nobody else: the next one that needs the process tries again.
    starting: Option<watch::Receiver<Option<IsolationError>>>,
}

/// The process that the slots of a version share, with who uses it.
#[derive(Default)]
struct SharedProcess {
    members: Mutex<Members>,
}

/// What a slot does when no process runs.
enum Turn {
    /// Another slot starts one: wait for the end of that.
    Wait(watch::Receiver<Option<IsolationError>>),
    Start(Starting),
    /// One was started in the meantime.
    Running,
}

/// The start in progress. Dropped without a result, when the request that made
/// it was cancelled, it lets one of the slots that wait start again.
struct Starting {
    shared: Arc<SharedProcess>,
    result: watch::Sender<Option<IsolationError>>,
}

impl Starting {
    fn failed(self, err: IsolationError) {
        // Out of the members first, so that nobody who comes later sees it.
        self.shared.members().starting = None;
        self.result.send_replace(Some(err));
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let mut members = self.shared.members();
        let mine = |current: &watch::Receiver<_>| current.same_channel(&self.result.subscribe());
        if members.starting.as_ref().is_some_and(mine) {
            members.starting = None;
        }
    }
}

impl SharedProcess {
    fn members(&self) -> std::sync::MutexGuard<'_, Members> {
        self.members.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The running process, with this slot as a member. It waits while the
    /// process is asked whether it still answers.
    async fn running(&self, joined: &mut bool) -> Option<Arc<WorkerdProcess>> {
        loop {
            let process = self.members().process.clone()?;
            process.settled().await;
            let mut members = self.members();
            let current = members.process.as_ref()?;
            if !Arc::ptr_eq(current, &process) {
                // Another slot already replaced it.
                continue;
            }
            if !process.is_alive() {
                return None;
            }
            if !std::mem::replace(joined, true) {
                members.slots += 1;
            }
            return Some(process);
        }
    }

    fn turn(self: &Arc<Self>) -> Turn {
        let mut members = self.members();
        if members
            .process
            .as_ref()
            .is_some_and(|process| process.is_alive())
        {
            return Turn::Running;
        }
        if let Some(starting) = &members.starting {
            return Turn::Wait(starting.clone());
        }
        let (result, starting) = watch::channel(None);
        members.starting = Some(starting);
        Turn::Start(Starting {
            shared: Arc::clone(self),
            result,
        })
    }

    fn started(&self, process: &Arc<WorkerdProcess>, joined: &mut bool) {
        let mut members = self.members();
        members.process = Some(Arc::clone(process));
        if !std::mem::replace(joined, true) {
            members.slots += 1;
        }
    }

    /// This slot leaves. The process comes back when it was the last one.
    fn leave(&self, joined: &mut bool) -> Option<Arc<WorkerdProcess>> {
        if !std::mem::replace(joined, false) {
            return None;
        }
        let mut members = self.members();
        members.slots -= 1;
        if members.slots == 0 {
            members.process.take()
        } else {
            None
        }
    }
}

/// One slot of a version: it serves one request at a time.
pub struct WorkerdIsolate {
    runtime: Arc<WorkerdRuntime>,
    worker: ConsoleLogContext,
    shared: Arc<SharedProcess>,
    joined: bool,
    grace: Duration,
    /// See `Isolate::take_response_truncation`.
    truncated: bool,
}

impl WorkerdIsolate {
    async fn process(
        &mut self,
        config: &WorkerConfig,
    ) -> Result<Arc<WorkerdProcess>, IsolationError> {
        self.grace = Duration::from_millis(config.shutdown_grace_ms);
        let deadline = Instant::now() + Duration::from_millis(config.timeout_ms.max(1));
        loop {
            if let Some(process) = self.shared.running(&mut self.joined).await {
                return Ok(process);
            }
            match self.shared.turn() {
                Turn::Running => {}
                Turn::Wait(mut result) => {
                    let result = result.wait_for(Option::is_some);
                    match tokio::time::timeout_at(deadline, result).await {
                        Ok(Ok(err)) => return Err(err.clone().expect("a failed start")),
                        // It started, or nobody starts it any more.
                        Ok(Err(_)) => {}
                        Err(_) => {
                            return Err(IsolationError::new(
                                WORKERD_SPAWN_FAILED,
                                "the process was not ready in time",
                            ))
                        }
                    }
                }
                Turn::Start(starting) => {
                    return match self.start(config).await {
                        Ok(process) => {
                            let process = Arc::new(process);
                            self.shared.started(&process, &mut self.joined);
                            Ok(process)
                        }
                        Err(err) => {
                            starting.failed(err.clone());
                            Err(err)
                        }
                    };
                }
            }
        }
    }

    async fn start(&self, config: &WorkerConfig) -> Result<WorkerdProcess, IsolationError> {
        let worker_dir = config.worker_dir.clone().ok_or_else(|| {
            IsolationError::new(WORKERD_SPAWN_FAILED, "the version has no directory")
        })?;
        crate::outside_links::refuse_outside_links_off_runtime(&worker_dir).await?;
        let checked = config.clone();
        let app = tokio::task::spawn_blocking(move || {
            let kind = checked.kind.clone().unwrap_or(ExecutionKind::FetchHandler);
            check_workerd_app(&worker_dir, &kind, &checked, WorkerdFiles::Present)
        })
        .await
        .map_err(|err| {
            IsolationError::new(
                WORKERD_SPAWN_FAILED,
                format!("the configuration was not read: {err}"),
            )
        })??
        .ok_or_else(|| {
            IsolationError::new(WORKERD_CONFIG_INVALID, "the version is not complete")
        })?;
        self.runtime.warn_ignored(&self.worker, &app.ignored);
        let secrets = self.resolve_secrets(&app).await;
        WorkerdProcess::start(
            &self.runtime.binary,
            &app,
            secrets,
            config,
            ProcessIdentity {
                worker: self.worker.clone(),
                console: self.runtime.console.clone(),
                memory_guard: self.runtime.memory_guard.clone(),
            },
        )
        .await
    }

    async fn resolve_secrets(&self, app: &WorkerdApp) -> Vec<(String, String)> {
        let mut resolved = Vec::new();
        for name in &app.secrets {
            let value = match &self.runtime.secrets {
                Some(vault) => vault.resolve_secret(&self.worker.worker, name).await,
                None => None,
            };
            match value {
                Some(value) => resolved.push((name.clone(), value)),
                None => tracing::warn!(
                    worker = %self.worker.worker,
                    secret = %name,
                    "app secret not injected: absent from the vault or the vault is unavailable; the worker starts without the variable"
                ),
            }
        }
        resolved
    }

    async fn stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<edger_core::StreamedResponse, IsolationError> {
        let process = self.process(config).await?;
        visit::run(process, req, config, &self.runtime.streams).await
    }

    async fn buffered(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let mut streamed = self.stream(req, config).await?;
        let mut body = Vec::new();
        while let Some(chunk) =
            std::future::poll_fn(|cx| streamed.body.as_mut().poll_next(cx)).await
        {
            body.extend_from_slice(&chunk?);
        }
        self.truncated |= streamed
            .production_complete
            .is_some_and(|state| state.is_truncated());
        Ok(SerializedResponse {
            status: streamed.status,
            headers: streamed.headers,
            body: (!body.is_empty()).then(|| body.into()),
        })
    }
}

impl Drop for WorkerdIsolate {
    /// A slot dropped without `terminate`: a cancelled request, or one that was
    /// still running when its version was recycled.
    fn drop(&mut self) {
        let Some(process) = self.shared.leave(&mut self.joined) else {
            return;
        };
        // Without a runtime the drop of the process kills it.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let grace = self.grace;
            runtime.spawn(async move {
                process.stop(grace).await;
            });
        }
    }
}

#[async_trait]
impl Isolate for WorkerdIsolate {
    async fn prepare(&mut self, config: &WorkerConfig) -> Result<(), IsolationError> {
        self.process(config).await.map(|_| ())
    }

    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.buffered(req, config).await
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.buffered(req, config).await
    }

    async fn serve_static_spa(
        &mut self,
        path: &str,
        base_href: Option<&str>,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        crate::static_spa::serve_static_spa(path, base_href, config)
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Err(IsolationError::new(
            "NOT_IMPLEMENTED",
            "WorkerdIsolate does not run Wasm",
        ))
    }

    async fn execute_fetch_stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        self.stream(req, config).await.map(WorkerResponse::Streamed)
    }

    async fn execute_routes_stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        self.stream(req, config).await.map(WorkerResponse::Streamed)
    }

    fn take_response_truncation(&mut self) -> bool {
        std::mem::take(&mut self.truncated)
    }

    async fn terminate(&mut self) -> Result<(), IsolationError> {
        self.terminate_with_report().await.map(|_| ())
    }

    /// Only the last slot ends the process, and only its report names it.
    async fn terminate_with_report(&mut self) -> Result<TerminationReport, IsolationError> {
        let was_member = self.joined;
        let Some(process) = self.shared.leave(&mut self.joined) else {
            return Ok(TerminationReport {
                outcome: if was_member {
                    TerminationOutcome::Completed
                } else {
                    TerminationOutcome::NotRunning
                },
                process_id: None,
                drained_count: None,
            });
        };
        let process_id = Some(process.id().to_string());
        let outcome = if process.stop(self.grace).await {
            TerminationOutcome::Completed
        } else {
            TerminationOutcome::TimedOut
        };
        Ok(TerminationReport {
            outcome,
            process_id,
            drained_count: None,
        })
    }
}
