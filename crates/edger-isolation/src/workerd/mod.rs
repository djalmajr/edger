//! workerd as the engine of the JS apps of an installation (EDG-152,
//! experimental): apps built for Cloudflare Workers.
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
//!
//! An app that keeps data (EDG-153) has one folder for all of its versions, and
//! one process at a time may have it open ([`data`]). Only the default version
//! opens it, which [`DataOwner`] tells. When it is the turn of another process,
//! the one that has the folder is closed: it takes no more requests, ends the
//! ones it has and leaves ([`process::WorkerdProcess::give_data_back`]). The next
//! one waits for the lock of the folder, which is what decides.

mod bindings;
mod config;
mod cron;
mod d1;
mod data;
mod network;
mod process;
mod scheme;
mod socket;
mod still;
mod visit;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{
    asks_for_websocket, resolve_declared_secret, AppSecretResolver, ExecutionKind, Isolate,
    IsolationError, SerializedRequest, SerializedResponse, TerminationOutcome, TerminationReport,
    WorkerConfig, WorkerRef, WorkerResponse,
};

pub use bindings::WorkerdStore;
pub use config::DatabaseChange;
pub use config::{
    check_workerd_app, has_wrangler_file, runs_on_workerd, WorkerdApp, WorkerdFiles,
    WORKERD_CONFIG_INVALID,
};
pub use d1::{MigrationOutcome, MigrationReport, WORKERD_MIGRATION_FAILED};
pub use data::{
    clear_removed_workerd_data, has_workerd_data, workerd_data_bytes, workerd_data_keys,
    workerd_data_sizes, workerd_tree_bytes, DataAccess, DataOwner, WorkerdData, WorkerdDataSize,
    WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION, WORKERD_NOT_DELIVERED,
};
use network::NetworkRules;
pub use network::{AddressCheck, WorkerdNetwork};
pub(crate) use process::spawn_tied_to_edger;
pub use process::ProcessEnd;
use process::{DataHeld, ProcessData, ProcessIdentity, ProcessNetwork, WorkerdProcess};
pub use still::{DataRemoval, StillData};
use tokio::sync::watch;
use tokio::time::Instant;
use visit::Begun;

use crate::deno_network::say_closed_network_once;
use crate::multiproc::{ConsoleLogContext, ConsoleLogSender, StreamDetachBudget};
use crate::MemoryGuard;

/// The process did not start, or was not ready in time.
pub const WORKERD_SPAWN_FAILED: &str = "WORKERD_SPAWN_FAILED";
/// The connection with the process failed: most often, the process ended.
pub const WORKERD_IO: &str = "WORKERD_IO";
/// The code of a request that ran out of time, as in the Deno process.
const TIMEOUT_CODE: &str = "UDS_TIMEOUT";

/// Processes that may end, one after the other, before they accept the connection
/// of one request.
const MAX_GONE: u32 = 2;

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two tries to get the data of an app.
const DATA_POLL: Duration = Duration::from_millis(5);
/// (EDG-163) How long a visit waits for the migrations of its app, which may
/// take minutes.
const MIGRATION_WAIT: Duration = Duration::from_secs(5);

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
    network: WorkerdNetwork,
    /// By name (with its namespace) and version. `Weak`: the slots own it.
    current: Mutex<HashMap<(String, String), Weak<SharedProcess>>>,
    warned: Mutex<HashSet<(String, String)>>,
    /// Without it, an app that keeps data does not start.
    data: Option<WorkerdData>,
    /// Who has the data of an app, or waits for them.
    data_users: Mutex<Vec<(String, String, Weak<SharedProcess>)>>,
    data_held: watch::Sender<usize>,
    /// (EDG-212) The apps whose data are being replaced: nobody opens them.
    replaced: Mutex<HashSet<String>>,
    /// (EDG-153) Until the next look of who keeps the processes.
    renewals: Mutex<HashSet<(String, Option<String>)>>,
    /// (EDG-163) By name and version.
    migrations: Mutex<HashMap<(String, String), d1::MigrationState>>,
}

impl WorkerdRuntime {
    pub fn new(binary: impl Into<PathBuf>, streams: WorkerdStreams) -> Self {
        Self {
            binary: binary.into(),
            streams,
            console: None,
            secrets: None,
            memory_guard: None,
            network: WorkerdNetwork::default(),
            current: Mutex::default(),
            warned: Mutex::default(),
            data: None,
            data_users: Mutex::default(),
            data_held: watch::Sender::new(0),
            replaced: Mutex::default(),
            renewals: Mutex::default(),
            migrations: Mutex::default(),
        }
    }

    pub fn with_data(mut self, data: WorkerdData) -> Self {
        self.data = Some(data);
        self
    }

    pub fn with_network(mut self, network: WorkerdNetwork) -> Self {
        self.network = network;
        self
    }

    fn crons(&self) -> bool {
        self.data.as_ref().is_some_and(|data| data.crons)
    }

    /// Whether `worker` could open the data of its app now, or keeps none. The
    /// pool asks before it starts a process that no visit needs.
    pub fn may_start(&self, worker: &WorkerRef) -> bool {
        !worker.config.workerd_data.opens_folder(self.crons())
            || self.access(&worker.name, &worker.version) == DataAccess::Open
    }

    /// Whether the version may open the data of its app now. Every process asks
    /// here, and not the owner: a restore keeps all of them away for a moment.
    fn access(&self, name: &str, version: &str) -> DataAccess {
        let Some(data) = &self.data else {
            return DataAccess::Never;
        };
        match data.owner.access(name, version) {
            DataAccess::Open if self.replaced().contains(name) => DataAccess::NotYet,
            access => access,
        }
    }

    fn replaced(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.replaced.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The process that new slots of the version get, while it runs.
    pub fn running(&self, name: &str, version: &str) -> Option<KeptProcess> {
        let key = (name.to_owned(), version.to_owned());
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = current.get(&key).and_then(Weak::upgrade)?;
        drop(current);
        let members = shared.members();
        let process = members.process.as_ref().filter(|_| !members.closed)?;
        process.is_alive().then(|| KeptProcess(Arc::clone(process)))
    }

    /// Close the processes that have data of an app and may not have them any
    /// more: another version is the default one, or this EdgeR is ending.
    pub fn close_stale_data(&self) {
        self.close_data(|name, version, _| self.access(name, version) != DataAccess::Open);
    }

    /// Wait until no process of this EdgeR has data, because it ended and left
    /// their lock free; whether that came in time.
    pub async fn data_given_back(&self, limit: Duration) -> bool {
        let mut held = self.data_held.subscribe();
        let none = held.wait_for(|held| *held == 0);
        let given_back = tokio::time::timeout(limit, none).await.is_ok();
        given_back
    }

    fn close_data(&self, stale: impl Fn(&str, &str, &Arc<SharedProcess>) -> bool) {
        let users = {
            let mut users = self
                .data_users
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            users.retain(|(_, _, shared)| shared.strong_count() > 0);
            users.clone()
        };
        for (name, version, shared) in users {
            if let Some(shared) = shared.upgrade() {
                if stale(&name, &version, &shared) {
                    shared.close();
                }
            }
        }
    }

    /// The process that slots of the version share from now on.
    fn shared(&self, name: &str, version: &str) -> Arc<SharedProcess> {
        let key = (name.to_owned(), version.to_owned());
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = current.get(&key).and_then(Weak::upgrade);
        shared
            .filter(|shared| !shared.members().closed)
            .unwrap_or_else(|| {
                let shared = Arc::new(SharedProcess::default());
                current.retain(|_, shared| shared.strong_count() > 0);
                current.insert(key, Arc::downgrade(&shared));
                shared
            })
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
        WorkerdIsolate {
            runtime: Arc::clone(self),
            worker: ConsoleLogContext {
                namespace: worker.namespace.clone(),
                worker: worker.name.clone(),
                version: worker.version.clone(),
            },
            shared: self.shared(&worker.name, &worker.version),
            joined: false,
            grace: Duration::ZERO,
            truncated: false,
        }
    }

    /// No slot created from here on uses the process that `name` (one version,
    /// or all) uses now. The slots that have it keep it until they leave, except
    /// when it has data, which the next process needs.
    pub fn retire(&self, name: &str, version: Option<&str>) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        current.retain(|(app, at), shared| {
            if app != name || version.is_some_and(|version| version != at) {
                return true;
            }
            if let Some(shared) = shared.upgrade() {
                shared.retire();
            }
            false
        });
    }

    /// (EDG-153) Someone changed or turned on `name` (one version, or all): what
    /// was learned from its processes may not be true any more.
    pub fn renew(&self, name: &str, version: Option<&str>) {
        let renewed = (name.to_owned(), version.map(str::to_owned));
        self.renewals().insert(renewed);
        let mut migrations = self.migrations.lock();
        let migrations = migrations.as_mut().unwrap_or_else(|err| err.get_mut());
        for ((app, at), state) in migrations.iter_mut() {
            if app == name && version.is_none_or(|version| version == at) {
                state.renew();
            }
        }
    }

    /// (EDG-163) What is known about the migrations of a version.
    fn migration_state<T>(
        &self,
        worker: &ConsoleLogContext,
        with: impl FnOnce(&mut d1::MigrationState) -> T,
    ) -> T {
        let mut all = self
            .migrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        with(
            all.entry((worker.worker.clone(), worker.version.clone()))
                .or_default(),
        )
    }

    /// What [`Self::renew`] was told since the last call.
    pub fn take_renewals(&self) -> Renewals {
        Renewals(std::mem::take(&mut *self.renewals()))
    }

    fn renewals(&self) -> std::sync::MutexGuard<'_, HashSet<(String, Option<String>)>> {
        self.renewals.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One `warn` per version for what is accepted and not applied.
    fn warn_ignored(&self, worker: &ConsoleLogContext, app: &WorkerdApp) {
        let version = (worker.worker.clone(), worker.version.clone());
        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
        if !warned.insert(version) {
            return;
        }
        if !app.ignored.is_empty() {
            tracing::warn!(
                worker = %worker.worker,
                version = %worker.version,
                fields = ?app.ignored,
                "fields of the wrangler configuration that only say how to publish on Cloudflare are ignored"
            );
        }
    }
}

/// The versions of [`WorkerdRuntime::renew`].
#[derive(Debug, Default)]
pub struct Renewals(HashSet<(String, Option<String>)>);

impl Renewals {
    pub fn has(&self, name: &str, version: &str) -> bool {
        self.0
            .iter()
            .any(|(app, at)| app == name && at.as_deref().is_none_or(|at| at == version))
    }
}

/// A process that has to be there without any visit.
pub struct KeptProcess(Arc<WorkerdProcess>);

impl KeptProcess {
    /// `None` while it runs.
    pub fn end(&self) -> Option<ProcessEnd> {
        self.0.ending()
    }

    /// Kill it unless it answers. A visit that ends badly asks the same, but an
    /// app in a loop may have none. With a visit open nothing is asked (`false`),
    /// and one that begins before the answer keeps the process alive.
    pub fn ask(&self) -> bool {
        self.0.ask_at_rest()
    }
}

#[derive(Default)]
struct Members {
    slots: usize,
    process: Option<Arc<WorkerdProcess>>,
    /// The start in progress. It says why it failed to the slots that wait for
    /// it, and to nobody else: the next one that needs the process tries again.
    starting: Option<watch::Receiver<Start>>,
    /// The pool gave the version up: nothing starts from here again.
    retired: bool,
    /// The process has the data of the app, or waits for them.
    data: bool,
    /// (EDG-153) The data are for another process now. Unless it was retired
    /// too, a slot goes on with the next one.
    closed: bool,
}

/// How the start in progress goes, for the slots that wait for it.
#[derive(Clone, Default)]
enum Start {
    #[default]
    Loading,
    /// Another process had the data of the app, and maybe still has.
    WaitingForData,
    Failed(IsolationError),
}

impl Start {
    /// The error of a slot whose time ended while it waited. The start has about
    /// the same deadline, so it may have failed in the meantime.
    fn out_of_time(&self) -> IsolationError {
        match self {
            Self::Loading => {
                IsolationError::new(WORKERD_SPAWN_FAILED, "the process was not ready in time")
            }
            Self::WaitingForData => data::busy(),
            Self::Failed(err) => err.clone(),
        }
    }
}

/// The process that the slots of a version share, with who uses it.
#[derive(Default)]
struct SharedProcess {
    members: Mutex<Members>,
    /// Changes with `Members::closed`.
    closing: watch::Sender<bool>,
    /// (EDG-216) The version was given up, so its WebSockets have to end, which
    /// nothing else makes them do. Where the process itself is ended, they end
    /// with it.
    no_sockets: watch::Sender<bool>,
}

/// What a slot does when no process runs.
enum Turn {
    /// Another slot starts one: wait for the end of that.
    Wait(watch::Receiver<Start>),
    Start(Starting),
    /// One was started in the meantime.
    Running,
}

/// The start in progress. Dropped without a result, when the request that made
/// it was cancelled, it lets one of the slots that wait start again.
struct Starting {
    shared: Arc<SharedProcess>,
    result: watch::Sender<Start>,
}

impl Starting {
    fn failed(self, err: IsolationError) {
        // Out of the members first, so that nobody who comes later sees it.
        self.shared.members().starting = None;
        self.result.send_replace(Start::Failed(err));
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

    fn retire(&self) {
        let mut members = self.members();
        members.retired = true;
        let data = members.data;
        drop(members);
        self.no_sockets.send_replace(true);
        if data {
            self.close();
        }
    }

    /// The data of the app are for another process: end this one, or its start.
    fn close(&self) {
        let mut members = self.members();
        if std::mem::replace(&mut members.closed, true) {
            return;
        }
        let process = members.process.clone();
        drop(members);
        self.closing.send_replace(true);
        if let Some(process) = process {
            process.give_data_back();
        }
    }

    /// From here on [`Self::retire`] closes it. `false` when it already did.
    fn uses_data(&self) -> bool {
        let mut members = self.members();
        members.data = true;
        !members.retired && !members.closed
    }

    async fn closed(&self) {
        let mut closing = self.closing.subscribe();
        // An error means that the sender is gone, and `self` holds it.
        let _ = closing.wait_for(|closing| *closing).await;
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
        let (result, starting) = watch::channel(Start::default());
        members.starting = Some(starting);
        Turn::Start(Starting {
            shared: Arc::clone(self),
            result,
        })
    }

    /// `false` when it was closed meanwhile, and the process is not needed.
    fn started(&self, process: &Arc<WorkerdProcess>, joined: &mut bool) -> bool {
        let mut members = self.members();
        if members.closed {
            return false;
        }
        members.process = Some(Arc::clone(process));
        if !std::mem::replace(joined, true) {
            members.slots += 1;
        }
        true
    }

    /// One more user of the process, next to the slot that asks for it.
    fn join(&self) {
        self.members().slots += 1;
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

/// Leave the process, which ends when nobody else uses it.
fn leave(shared: &SharedProcess, joined: &mut bool, grace: Duration) {
    let Some(process) = shared.leave(joined) else {
        return;
    };
    // Without a runtime the drop of the process kills it.
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            process.stop(grace).await;
        });
    }
}

/// (EDG-216) The place of a WebSocket in its process, which a slot of the pool
/// leaves long before the WebSocket ends.
struct Seat {
    shared: Arc<SharedProcess>,
    process: Arc<WorkerdProcess>,
    joined: bool,
    grace: Duration,
}

impl Seat {
    /// Resolves when the WebSocket has to end.
    async fn taken_back(&self) {
        let mut no_sockets = self.shared.no_sockets.subscribe();
        // An error means that the sender is gone, and `self` holds it.
        let _ = no_sockets.wait_for(|ends| *ends).await;
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        leave(&self.shared, &mut self.joined, self.grace);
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
            self.follow_data()?;
            if let Some(process) = self.shared.running(&mut self.joined).await {
                return Ok(process);
            }
            match self.shared.turn() {
                Turn::Running => {}
                Turn::Wait(mut result) => {
                    let failed = async {
                        loop {
                            if let Start::Failed(err) = &*result.borrow_and_update() {
                                return Some(err.clone());
                            }
                            result.changed().await.ok()?;
                        }
                    };
                    let outcome = tokio::time::timeout_at(deadline, failed).await;
                    match outcome {
                        Ok(Some(err)) => return Err(err),
                        // It started, or nobody starts it any more.
                        Ok(None) => {}
                        Err(_) => return Err(result.borrow().out_of_time()),
                    }
                }
                Turn::Start(starting) => {
                    let shared = Arc::clone(&self.shared);
                    let started = tokio::select! {
                        biased;
                        // The drop of the start kills what it started.
                        () = shared.closed() => continue,
                        started = self.start(config, &starting, deadline) => started,
                    };
                    return match started {
                        Ok(process) => {
                            let process = Arc::new(process);
                            if !self.shared.started(&process, &mut self.joined) {
                                continue;
                            }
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

    /// Leave a process that was closed for its data. The next one is for this
    /// slot too, unless the pool gave the version up.
    fn follow_data(&mut self) -> Result<(), IsolationError> {
        let (closed, retired) = {
            let members = self.shared.members();
            (members.closed, members.retired)
        };
        if !closed {
            return Ok(());
        }
        if retired {
            return Err(data::not_delivered());
        }
        // It ends on its own.
        drop(self.shared.leave(&mut self.joined));
        self.shared = self
            .runtime
            .shared(&self.worker.worker, &self.worker.version);
        Ok(())
    }

    /// The data of the app, once no other process has them. Whoever asks for the
    /// version that is not the default one gets nothing, and whoever has the data
    /// for another version, or for the last configuration of this one, is closed.
    #[cfg(unix)]
    async fn take_data(
        &self,
        starting: &Starting,
        deadline: Instant,
    ) -> Result<(ProcessData, bool), IsolationError> {
        let failed = |err: &dyn std::fmt::Display| {
            IsolationError::new(
                WORKERD_SPAWN_FAILED,
                format!("the data folder of the app cannot be used: {err}"),
            )
        };
        let runtime = &self.runtime;
        let data = runtime
            .data
            .clone()
            .ok_or_else(|| failed(&"this EdgeR has none"))?;
        let (name, version) = (&self.worker.worker, &self.worker.version);
        let mut waited = false;
        let mut folder = None;
        {
            let mine = Arc::downgrade(&self.shared);
            let mut users = runtime
                .data_users
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !users.iter().any(|(_, _, user)| user.ptr_eq(&mine)) {
                users.push((name.clone(), version.clone(), mine));
            }
        }
        if !self.shared.uses_data() {
            // Seen again as closed, by the caller or by the next slot.
            self.shared.close();
            return Err(data::not_delivered());
        }
        loop {
            match runtime.access(name, version) {
                DataAccess::OtherVersion => return Err(data::other_version()),
                DataAccess::Never => return Err(data::busy()),
                DataAccess::NotYet => {}
                DataAccess::Open => {
                    runtime.close_data(|other, _, shared| {
                        other == name && !Arc::ptr_eq(shared, &self.shared)
                    });
                    if folder.is_none() {
                        let (data, namespace) = (data.clone(), self.worker.namespace.clone());
                        let name = name.clone();
                        let opened = tokio::task::spawn_blocking(move || {
                            data.open(namespace.as_deref(), &name)
                        });
                        folder = Some(
                            opened
                                .await
                                .map_err(|err| failed(&err))?
                                .map_err(|err| failed(&err))?,
                        );
                    }
                    // The next look opens it again: a deletion takes the folder away.
                    let opened = folder.take();
                    let locked = opened.expect("just opened").try_lock();
                    let mut locked = locked.map_err(|err| failed(&err))?;
                    if let Some(folder) = &locked {
                        let namespace = self.worker.namespace.as_deref();
                        let in_place = data.is_in_place(namespace, name, folder);
                        if !in_place.map_err(|err| failed(&err))? {
                            locked = None;
                        }
                    }
                    if let Some(folder) = locked {
                        let held = DataHeld::new(&runtime.data_held);
                        return Ok((ProcessData { folder, held }, waited));
                    }
                }
            }
            if !std::mem::replace(&mut waited, true) {
                starting.result.send_replace(Start::WaitingForData);
            }
            if Instant::now() >= deadline {
                return Err(data::busy());
            }
            tokio::time::sleep(DATA_POLL).await;
        }
    }

    /// (EDG-163) The data, with every migration of the version applied. The ones
    /// that are missing run in a task of their own: neither the `timeout` of the
    /// app nor a visit that gives up ends them.
    #[cfg(unix)]
    async fn take_migrated_data(
        &self,
        app: &WorkerdApp,
        config: &WorkerConfig,
        starting: &Starting,
        deadline: Instant,
    ) -> Result<(ProcessData, bool), IsolationError> {
        let nothing_declared = app.migrations.iter().all(|of| of.files.is_empty());
        if nothing_declared {
            return self.take_data(starting, deadline).await;
        }
        // From when one has the lock: the version before may take its time to end.
        let mut limit = None;
        let runtime = &self.runtime;
        let mut ran = false;
        loop {
            let running = runtime.migration_state(&self.worker, |state| {
                state.refused().map(|()| state.running.clone())
            })?;
            if let Some(mut running) = running {
                starting.result.send_replace(Start::WaitingForData);
                let limit =
                    *limit.get_or_insert_with(|| deadline.min(Instant::now() + MIGRATION_WAIT));
                // It never sends: only its end is waited for.
                let ended = async { while running.changed().await.is_ok() {} };
                if tokio::time::timeout_at(limit, ended).await.is_err() {
                    return Err(data::migrating());
                }
                runtime.migration_state(&self.worker, |state| {
                    let ended = |of: &watch::Receiver<()>| of.has_changed().is_err();
                    if state.running.as_ref().is_some_and(ended) {
                        state.running = None;
                    }
                });
                ran = true;
                continue;
            }
            let (data, waited) = self.take_data(starting, deadline).await?;
            let folder = data.folder.try_clone();
            let note = tokio::task::spawn_blocking(move || folder?.read_note()).await;
            let note = note.unwrap_or_else(|err| Err(std::io::Error::other(err)));
            // Without it the databases are asked.
            let applied = note.is_ok_and(|note| d1::Applied::parse(&note).has(&app.migrations))
                || ran && runtime.migration_state(&self.worker, |state| state.has(&app.migrations));
            if applied {
                return Ok((data, waited));
            }
            let (running, ended) = watch::channel(());
            let renewed = runtime.migration_state(&self.worker, |state| {
                state.running = Some(ended);
                state.renewals()
            });
            tokio::spawn(d1::apply(
                Arc::clone(runtime),
                self.worker.clone(),
                config.clone(),
                app.migrations.clone(),
                data,
                renewed,
                running,
            ));
        }
    }

    #[cfg(not(unix))]
    async fn take_migrated_data(
        &self,
        _app: &WorkerdApp,
        _config: &WorkerConfig,
        starting: &Starting,
        deadline: Instant,
    ) -> Result<(ProcessData, bool), IsolationError> {
        self.take_data(starting, deadline).await
    }

    #[cfg(not(unix))]
    async fn take_data(
        &self,
        _starting: &Starting,
        _deadline: Instant,
    ) -> Result<(ProcessData, bool), IsolationError> {
        Err(IsolationError::new(
            WORKERD_SPAWN_FAILED,
            "an app with data needs Unix",
        ))
    }

    async fn start(
        &self,
        config: &WorkerConfig,
        starting: &Starting,
        deadline: Instant,
    ) -> Result<WorkerdProcess, IsolationError> {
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
        self.runtime.warn_ignored(&self.worker, &app);
        let secrets = self.resolve_secrets(&app, &config.secret_versions).await?;
        let crons = self.runtime.crons();
        let (data, waited) = if app.data_use().opens_folder(crons) {
            let (data, waited) = self
                .take_migrated_data(&app, config, starting, deadline)
                .await?;
            (Some(data), waited)
        } else {
            (None, false)
        };
        let names: Vec<_> = secrets.iter().map(|(name, _)| name.as_str()).collect();
        let configuration = app.render(&names, crons);
        let network = self.network(config)?;
        let started = WorkerdProcess::start(
            &self.runtime.binary,
            configuration,
            secrets,
            config,
            ProcessIdentity {
                worker: self.worker.clone(),
                console: self.runtime.console.clone(),
                memory_guard: self.runtime.memory_guard.clone(),
                network,
            },
            data,
            deadline,
        )
        .await;
        // The wait for the data took the time that the app had to load.
        started.map_err(|err| {
            if waited && Instant::now() >= deadline {
                data::busy()
            } else {
                err
            }
        })
    }

    /// The process, with this request counted in it, and its connection. A process
    /// that ends before it accepts one received nothing, so the request goes to the
    /// next one (EDG-185). After the connection it is never repeated.
    async fn begin_visit(&mut self, config: &WorkerConfig) -> Result<Begun, IsolationError> {
        let mut gone = 0;
        loop {
            let process = self.process(config).await?;
            let Some(visit) = process.begin_visit() else {
                continue;
            };
            let err = match process.connect().await {
                Ok(stream) => {
                    return Ok(Begun {
                        process,
                        visit,
                        stream,
                    })
                }
                Err(err) => err,
            };
            // Nobody listens, or nobody accepted it before the end. Any other error
            // is of EdgeR, such as no more open files, and says nothing about the
            // process.
            let unheard = matches!(
                err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset | ErrorKind::NotFound
            );
            if unheard && process.ends_soon().await {
                gone += 1;
                if gone <= MAX_GONE {
                    continue;
                }
            } else if unheard {
                // It runs and cannot be reached: without an answer it is replaced.
                process.suspect();
            }
            return Err(process.not_connected(&err));
        }
    }

    /// The limit of the process, `None` for an app that reaches every address.
    fn network(&self, config: &WorkerConfig) -> Result<Option<ProcessNetwork>, IsolationError> {
        let network = &self.runtime.network;
        let allow_net = config.allow_net.as_deref();
        let rules = network.of(allow_net).map_err(|reason| {
            IsolationError::new(WORKERD_CONFIG_INVALID, format!("allowNet: {reason}"))
        })?;
        if network.closed_by_default(allow_net) {
            say_closed_network_once(&self.worker.worker, &self.worker.version);
        }
        Ok(match rules {
            NetworkRules::Open => None,
            NetworkRules::Only(rules) => Some(ProcessNetwork {
                rules,
                check: network.check(),
            }),
        })
    }

    async fn resolve_secrets(
        &self,
        app: &WorkerdApp,
        versions: &BTreeMap<String, u32>,
    ) -> Result<Vec<(String, String)>, IsolationError> {
        let mut resolved = Vec::new();
        for name in &app.secrets {
            let vault = self.runtime.secrets.as_deref();
            let value = resolve_declared_secret(vault, &self.worker.worker, name, versions).await?;
            match value {
                Some(value) => resolved.push((name.clone(), value)),
                None => tracing::warn!(
                    worker = %self.worker.worker,
                    secret = %name,
                    "app secret not injected: absent from the vault or the vault is unavailable; the worker starts without the variable"
                ),
            }
        }
        Ok(resolved)
    }

    async fn stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        let begun = self.begin_visit(config).await?;
        let seat = asks_for_websocket(&req).then(|| {
            self.shared.join();
            Seat {
                shared: Arc::clone(&self.shared),
                process: Arc::clone(&begun.process),
                joined: true,
                grace: self.grace,
            }
        });
        visit::run(begun, req, config, &self.runtime.streams, seat).await
    }

    async fn buffered(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        // Whoever wants the whole answer cannot have a WebSocket.
        let begun = self.begin_visit(config).await?;
        let answer = visit::run(begun, req, config, &self.runtime.streams, None).await?;
        let WorkerResponse::Streamed(mut streamed) = answer else {
            return Err(IsolationError::new(WORKERD_IO, "the answer has no body"));
        };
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
        leave(&self.shared, &mut self.joined, self.grace);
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
        self.stream(req, config).await
    }

    async fn execute_routes_stream(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<WorkerResponse, IsolationError> {
        self.stream(req, config).await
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The data of another process say nothing about the app, and an error of the
    /// start would count in its circuit breaker.
    #[test]
    fn a_slot_out_of_time_says_what_it_waited_for() {
        let code = |start: Start| start.out_of_time().code;
        assert_eq!(code(Start::Loading), WORKERD_SPAWN_FAILED);
        assert_eq!(code(Start::WaitingForData), WORKERD_DATA_BUSY);
        assert_eq!(code(Start::Failed(data::busy())), WORKERD_DATA_BUSY);
    }
}
