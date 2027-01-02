//! From one `edger` to the next on the same volume (EDG-115).
//!
//! [`BootRole::take`] decides at boot, before anything is written. A leader
//! starts the cron right away. An instance on standby serves what it loaded and
//! tries the lock every [`LOCK_POLL`]; when it gets it, it reads the whole state
//! again, runs the pending `release` commands, and only then accepts changes and
//! starts the cron.
//!
//! [`Handover::step_down`] is the other end: refuse new changes, wait for the
//! ones in progress, stop the cron, release the lock. When any of them did not
//! end in time, the lock stays with the process until it exits: something may
//! still be writing.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use edger_core::{CoreError, WorkerRef};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_secrets::SecretMarks;
use crate::cron::{CronScheduler, CronSchedulerConfig};
use crate::deploy;
use crate::instance::Takeover;
use crate::leadership::{
    HeldLock, LeaderLock, Leadership, LeadershipRole, LockAttempt, StandbyAttempt, TakeoverLock,
};
use crate::manifest_index_stub::ManifestIndex;
use crate::manifest_loader::load_manifests_at_takeover;
use crate::pipeline::OrchestratorState;
use crate::server::ServerState;
use crate::sqld_provision::{
    SqldOwner, SqldProvisionError, SqldProvisionMetadata, SQLD_TOKEN_SECRET,
};
use crate::sqld_registry::{SqldRegistryError, SqldRegistryState};

/// How often an instance on standby tries the lock. One `flock` call.
pub const LOCK_POLL: Duration = Duration::from_millis(250);

/// How often an instance that may not open the lock file says so.
const DENIED_WARN_EVERY: Duration = Duration::from_secs(60);

const LOCK_DENIED: &str = "the leader lock is there and cannot be opened: another instance may be the leader; on standby until its permissions are fixed";

/// The wait after a failed takeover, doubled on each failure up to the maximum.
/// The lock is free meanwhile, for another instance on standby.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// (EDG-122) How long the app secrets or the database records may be the only
/// thing that holds a takeover, counted from when the leader left. Without them
/// every process starts again; without a leader nothing can be changed, not even
/// to repair them.
const OUTSIDE_STATE_WAIT: Duration = Duration::from_secs(60);

/// How long a boot waits before it looks again at a taken lock, and how many
/// times. An instance on standby takes the lock for a moment only to look at it
/// (`wait_for_next_try`), and must not pass for a leader.
const LOOK_AGAIN: Duration = Duration::from_millis(20);
const LOOKS_AGAIN: usize = 3;

/// What this instance is when it starts.
#[derive(Debug)]
pub enum BootRole {
    /// `None` when the lock does not work here; the lock it holds, for the
    /// socket next to it.
    Leader(Option<(HeldLock, LeaderLock)>),
    Standby(LeaderLock),
    /// (EDG-164) Neither tries the lock nor takes a connection until its guardian
    /// asks for it. `None` without a worker root to keep the lock in.
    Spare(Option<LeaderLock>, Takeover),
}

impl BootRole {
    /// Try the lock, without waiting for a leader to leave. A lock file that is there and cannot
    /// be opened may be held, so the instance stands by. When the lock does not
    /// work (no `flock` in the file system, nowhere to create it), it leads
    /// without it, with a `warn`: that is how every instance ran before the lock,
    /// and an instance alone must go on accepting changes.
    pub fn take(worker_roots: &[PathBuf], leadership: &Leadership) -> Self {
        let Some(lock) = LeaderLock::for_worker_roots(worker_roots) else {
            tracing::warn!("no worker root to keep the leader lock in; leading without it");
            return Self::Leader(None);
        };
        let mut attempt = lock.try_acquire();
        for _ in 0..LOOKS_AGAIN {
            if !matches!(attempt, Ok(LockAttempt::Busy)) {
                break;
            }
            std::thread::sleep(LOOK_AGAIN);
            attempt = lock.try_acquire();
        }
        match attempt {
            Ok(LockAttempt::Held(held)) => {
                tracing::info!(lock = ?lock.path(), "this instance is the leader");
                Self::Leader(Some((held, lock)))
            }
            Ok(LockAttempt::Busy) => {
                tracing::info!(
                    lock = ?lock.path(),
                    "another instance is the leader; starting on standby"
                );
                leadership.set_role(LeadershipRole::Standby);
                Self::Standby(lock)
            }
            Ok(LockAttempt::Denied(error)) => {
                tracing::warn!(
                    lock = ?lock.path(),
                    %error,
                    "{LOCK_DENIED}"
                );
                leadership.set_role(LeadershipRole::Standby);
                Self::Standby(lock)
            }
            Err(error) => {
                tracing::warn!(
                    lock = ?lock.path(),
                    %error,
                    "the leader lock does not work here; leading without it: never run two instances on this volume"
                );
                Self::Leader(None)
            }
        }
    }

    /// The role of a spare instance: it touches no lock.
    pub fn spare(worker_roots: &[PathBuf], leadership: &Leadership, takeover: Takeover) -> Self {
        leadership.set_role(LeadershipRole::Standby);
        Self::Spare(LeaderLock::for_worker_roots(worker_roots), takeover)
    }

    /// Whether it starts without leading: what it loads may be old when it does.
    pub fn is_standby(&self) -> bool {
        matches!(self, Self::Standby(_) | Self::Spare(..))
    }

    /// Whether nobody else can be changing the volume.
    pub fn has_the_lock(&self) -> bool {
        matches!(self, Self::Leader(Some(_)))
    }
}

/// What the processes of this instance start from and another instance can
/// change meanwhile, as it was before the first of them started: a process then
/// never runs anything older than what is recorded here.
#[derive(Default)]
pub struct LoadedState {
    /// The revision of each version, by `(name, version)`.
    revisions: Revisions,
    /// `None` when it could not be read: then nothing is known to be the same.
    outside: Option<OutsideState>,
}

type Revisions = HashMap<(String, String), Option<String>>;

impl LoadedState {
    /// Take it right after `index` was loaded, with the vault and the managed
    /// database already registered in `server`, and before any process starts.
    pub async fn read(index: &ManifestIndex, server: &ServerState) -> Self {
        let outside = match OutsideState::read(index, server).await {
            Ok(outside) => Some(outside),
            Err(error) => {
                tracing::warn!(
                    code = %error.code,
                    error = ?error.message,
                    "cannot read the app secrets or the databases; every app process starts again if this instance leads"
                );
                None
            }
        };
        Self {
            revisions: revisions(index),
            outside,
        }
    }
}

fn revisions(index: &ManifestIndex) -> Revisions {
    index
        .worker_refs()
        .into_iter()
        .map(|worker| {
            let revision = deploy::worker_revision(&worker.dir);
            ((worker.name, worker.version), revision)
        })
        .collect()
}

/// What a process gets at its start from outside its version directory and the
/// index. Both stores are shared by the instances and no revision tells that
/// they changed.
struct OutsideState {
    /// `None` without a vault.
    secrets: Option<SecretMarks>,
    /// By `(name, namespace)`; empty without the managed database.
    databases: HashMap<(String, Option<String>), Database>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Database {
    None,
    Bound(SqldRegistryState),
    /// The registry refuses this app: its record does not verify, or it takes no
    /// such name. The app fails closed, now and after a restart; the others do
    /// not wait for it.
    Refused,
}

impl Database {
    fn from_lookup(
        app: &str,
        found: Result<Option<SqldProvisionMetadata>, SqldProvisionError>,
    ) -> Result<Self, CoreError> {
        use SqldRegistryError::{Integrity, InvalidRbacNamespace, InvalidWorker};
        match found {
            Ok(None) => Ok(Self::None),
            Ok(Some(metadata)) => Ok(Self::Bound(metadata.state)),
            Err(SqldProvisionError::Registry(
                error @ (Integrity | InvalidWorker | InvalidRbacNamespace),
            )) => {
                tracing::warn!(?app, %error, "the database record of an app cannot be used");
                Ok(Self::Refused)
            }
            Err(error) => Err(CoreError::new(
                "SQLD_UNAVAILABLE",
                format!("the database records could not be read: {error}"),
            )),
        }
    }
}

impl OutsideState {
    /// An error means that a store cannot be read now, not that it is empty.
    async fn read(index: &ManifestIndex, server: &ServerState) -> Result<Self, CoreError> {
        let secrets = match server.app_secrets().cloned() {
            None => None,
            // It may wait for a write of the other instance.
            Some(vault) => Some(
                tokio::task::spawn_blocking(move || vault.store().write_marks())
                    .await
                    .map_err(|error| {
                        CoreError::new(
                            "STORE_ERROR",
                            format!("the app secrets could not be read: {error}"),
                        )
                    })??,
            ),
        };
        let mut databases = HashMap::new();
        if let Some(service) = server.sqld_service() {
            for worker in index.worker_refs() {
                let owner = (worker.name, worker.namespace);
                if !worker.kind.uses_process_backend() || databases.contains_key(&owner) {
                    continue;
                }
                let found = service
                    .metadata(&SqldOwner::new(owner.0.clone(), owner.1.clone()))
                    .await;
                let database = Database::from_lookup(&owner.0, found)?;
                databases.insert(owner, database);
            }
        }
        Ok(Self { secrets, databases })
    }

    fn database(&self, worker: &WorkerRef) -> Database {
        self.databases
            .get(&(worker.name.clone(), worker.namespace.clone()))
            .copied()
            .unwrap_or(Database::None)
    }

    fn secret(&self, worker: &WorkerRef, name: &str) -> Option<&Vec<u8>> {
        self.secrets.as_ref()?.get(&worker.name)?.get(name)
    }

    /// Whether a process of `worker` started from `self` would get the same from
    /// `now`. Only a process keeps it: a WASM app reads both at each execution.
    fn same_for(&self, worker: &WorkerRef, now: &Self) -> bool {
        if !worker.kind.uses_process_backend() {
            return true;
        }
        let config = &worker.config;
        let mut secrets = config.secrets.iter().chain(&config.workerd_secrets);
        let database = now.database(worker);
        self.database(worker) == database
            && secrets.all(|name| {
                // The host guard uses the renewed token of a managed database,
                // not the one in the process.
                (name == SQLD_TOKEN_SECRET && database != Database::None)
                    || self.secret(worker, name) == now.secret(worker, name)
                    // (EDG-66) A version has one value for ever; only the removal
                    // of the secret takes it away.
                    || (config.secret_versions.contains_key(name)
                        && now.secret(worker, name).is_some())
            })
    }
}

/// What the leader holds, given back in this order: socket, cron, then lock.
struct Duty {
    cron: Option<CronScheduler>,
    lock: Option<HeldLock>,
    socket: Option<crate::leader_forward::LeaderSocket>,
}

#[allow(clippy::derivable_impls)] // `LeaderSocket` has no default: it is bound.
impl Default for Duty {
    fn default() -> Self {
        Self {
            cron: None,
            lock: None,
            socket: None,
        }
    }
}

/// (EDG-234) The socket next to the lock, only with workerd. A failure to
/// listen is one `warn` and everything works as before.
fn bind_leader_socket(
    state: &OrchestratorState,
    lock: &LeaderLock,
    app: &Router,
) -> Option<crate::leader_forward::LeaderSocket> {
    if state.index.js_engine() != crate::js_engine::JsEngine::Workerd {
        return None;
    }
    crate::leader_forward::LeaderSocket::bind_and_serve(lock.socket_path(), app.clone())
}

/// The task that waits for the lock, and what tells it to stop.
struct Waiting {
    stop: watch::Sender<bool>,
    task: JoinHandle<Duty>,
}

pub struct Handover {
    leadership: Leadership,
    /// Emptied by the first `step_down`; a second one waits for it.
    held: Mutex<Option<Held>>,
}

enum Held {
    Leading(Duty),
    Waiting(Waiting),
}

impl Handover {
    /// Start the duties of `role`. `cron` is `None` when the cron is disabled.
    pub async fn start(
        role: BootRole,
        loaded: LoadedState,
        state: OrchestratorState,
        app: Router,
        cron: Option<CronSchedulerConfig>,
    ) -> Self {
        let leadership = state.server.leadership();
        let successor = Successor {
            state,
            app,
            cron,
            loaded: Arc::new(loaded),
        };
        let held = match role {
            BootRole::Leader(lock) => {
                let (lock, socket) = match lock {
                    Some((held, lock)) => {
                        // Only after this instance is the leader: a socket
                        // bound on standby would serve this instance itself.
                        let socket = if leadership.role() == LeadershipRole::Leader {
                            bind_leader_socket(&successor.state, &lock, &successor.app)
                        } else {
                            None
                        };
                        (Some(held), socket)
                    }
                    None => (None, None),
                };
                Held::Leading(Duty {
                    cron: successor.start_cron().await,
                    lock,
                    socket,
                })
            }
            BootRole::Standby(lock) => {
                let (stop, stopped) = watch::channel(false);
                let task = tokio::spawn(successor.lead_when_free(lock, stopped, None));
                Held::Waiting(Waiting { stop, task })
            }
            BootRole::Spare(lock, takeover) => {
                let (stop, stopped) = watch::channel(false);
                let task = tokio::spawn(successor.lead_when_promoted(lock, stopped, takeover));
                Held::Waiting(Waiting { stop, task })
            }
        };
        Self {
            leadership,
            held: Mutex::new(Some(held)),
        }
    }

    /// Stop leading, or waiting to. New changes are refused from the first
    /// moment; the ones in progress, or the `release` of a takeover, have
    /// `limit` to end (`None`: as long as they take, while somebody waits for
    /// them; see [`Leadership::changes_ended`]). Then the cron stops within
    /// its own limits and the lock is released.
    pub async fn step_down(&self, limit: Option<Duration>) {
        let deadline = limit.map(|limit| Instant::now() + limit);
        self.leadership.set_role(LeadershipRole::Stopping);
        let mut held = self.held.lock().await;
        let (mut duty, mut clean) = match held.take() {
            None => return,
            Some(Held::Leading(duty)) => (duty, true),
            Some(Held::Waiting(Waiting { stop, task })) => {
                if !task.is_finished() {
                    deploy::stop_releases();
                }
                let released = within(deadline, deploy::boot_release_ended()).await;
                let _ = stop.send(true);
                (task.await.unwrap_or_default(), released)
            }
        };
        if !self.leadership.changes_ended(deadline).await {
            tracing::warn!("changes still in progress at the shutdown deadline");
            clean = false;
        }
        // (EDG-234) The socket goes first: a standby must not forward to a
        // leader that is already giving the lock back.
        let forwarded = match duty.socket.take() {
            Some(socket) => Some(socket.stop().await),
            None => None,
        };
        if let Some(mut cron) = duty.cron.take() {
            clean &= cron.shutdown().await;
        }
        match duty.lock.take() {
            None => {}
            Some(lock) if clean => {
                drop(lock);
                tracing::info!("leader lock released");
            }
            Some(lock) => {
                // The kernel releases it when the process ends.
                std::mem::forget(lock);
                tracing::warn!("the leader lock stays with this process until it exits");
            }
        }
        // Only now: a client that reads slowly does not keep the next leader
        // out. In the same drain as the connections of the port.
        if let Some(forwarded) = forwarded {
            if !forwarded.wait_until_done(deadline).await {
                tracing::warn!("forwarded visits still in progress at the shutdown deadline");
            }
        }
    }
}

/// Whether `work` ended by `deadline`.
async fn within(deadline: Option<Instant>, work: impl Future<Output = ()>) -> bool {
    match deadline {
        None => {
            work.await;
            true
        }
        Some(deadline) => tokio::time::timeout_at(deadline, work).await.is_ok(),
    }
}

/// An instance that is not the leader yet.
struct Successor {
    state: OrchestratorState,
    app: Router,
    cron: Option<CronSchedulerConfig>,
    loaded: Arc<LoadedState>,
}

impl Successor {
    async fn start_cron(&self) -> Option<CronScheduler> {
        let config = self.cron.clone()?;
        Some(
            CronScheduler::start(
                config,
                self.state.index.clone(),
                self.app.clone(),
                self.state.server.cron_metrics(),
            )
            .await,
        )
    }

    /// (EDG-164) A spare: nothing until the guardian asks for it. Then the lock
    /// is most likely free, and the connections wait for the takeover.
    async fn lead_when_promoted(
        mut self,
        lock: Option<LeaderLock>,
        mut stop: watch::Receiver<bool>,
        takeover: Takeover,
    ) -> Duty {
        tokio::select! {
            _ = stop.changed() => return Duty::default(),
            _ = takeover.promoted() => {}
        }
        match lock {
            Some(lock) => self.lead_when_free(lock, stop, Some(takeover)).await,
            None => {
                tracing::warn!("no worker root to keep the leader lock in; leading without it");
                self.lead_without_lock(stop, takeover).await
            }
        }
    }

    /// Where the lock does not work: the active one led without it too, and it is
    /// gone. As [`BootRole::take`] does.
    async fn lead_without_lock(
        &mut self,
        mut stop: watch::Receiver<bool>,
        takeover: Takeover,
    ) -> Duty {
        let mut retry = RETRY_MIN;
        let mut unread_since = None;
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return Duty::default(),
                taken = self.take_over(false, &mut unread_since, Some(&takeover)) => match taken {
                    Ok(unread) => {
                        return self.lead(None, unread, None, Some(&takeover)).await;
                    }
                    Err(error) => tracing::warn!(
                        code = %error.code,
                        error = ?error.message,
                        "cannot read the state again; still on standby with the apps already loaded"
                    ),
                }
            }
            tokio::select! {
                _ = stop.changed() => return Duty::default(),
                () = tokio::time::sleep(retry) => {}
            }
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    /// The last step of a takeover: accept changes, then connections, and start
    /// the cron. No duty when the instance is stopping.
    async fn lead(
        &self,
        held: Option<TakeoverLock>,
        unread: Option<CoreError>,
        socket_lock: Option<&LeaderLock>,
        takeover: Option<&Takeover>,
    ) -> Duty {
        if !self
            .state
            .server
            .leadership()
            .set_role(LeadershipRole::Leader)
        {
            // Stopping: nothing is bound, so no listener or file is left.
            return Duty::default();
        }
        // The socket only from here on: bound while the role is still
        // `Standby`, a visit of this instance could go to its own socket
        // and again from there, without end.
        let socket = socket_lock.and_then(|lock| bind_leader_socket(&self.state, lock, &self.app));
        if let Some(takeover) = takeover {
            takeover.open();
        }
        if let Some(error) = unread {
            tracing::warn!(
                code = %error.code,
                error = ?error.message,
                waited_s = OUTSIDE_STATE_WAIT.as_secs(),
                "the app secrets or the database records still cannot be read; leading without them, and every app process starts again: restore the file of the vault (EDGER_APP_SECRETS_DB) or of the database registry (EDGER_SQLD_REGISTRY_DB); this instance uses it from then on, and the apps that need it start with it after a recycle"
            );
        }
        let duty = Duty {
            cron: self.start_cron().await,
            lock: held.map(TakeoverLock::lead),
            socket,
        };
        deploy::prewarm_in_background(
            &self.state.index,
            &self.state.pool,
            &self.state.server.operational_events(),
        );
        duty
    }

    /// Wait for the lock, take over and return the duties. Told to stop, it
    /// returns none, except after the last step of the takeover. With `takeover`
    /// the first try is at once. When this instance does not lead, it still reads
    /// the state again, for it may have loaded it long ago, and the connections
    /// wait for that too.
    async fn lead_when_free(
        mut self,
        lock: LeaderLock,
        mut stop: watch::Receiver<bool>,
        takeover: Option<Takeover>,
    ) -> Duty {
        let mut looks = takeover.as_ref().map_or(0, |_| LOOKS_AGAIN + 1);
        let mut retry = RETRY_MIN;
        let mut warned = false;
        // Since when the outside state cannot be read, without a leader.
        let mut unread_since: Option<Instant> = None;
        // The boot, or the first look of a spare, already said it.
        let mut warn_denied_at = Instant::now() + DENIED_WARN_EVERY;
        // What to open, and when to try, while the state is the one of the start.
        let mut outdated = takeover.clone();
        let mut read_at = Instant::now();
        let mut read_retry = RETRY_MIN;
        loop {
            let pause = match looks {
                0 => LOCK_POLL,
                _ if looks > LOOKS_AGAIN => Duration::ZERO,
                _ => LOOK_AGAIN,
            };
            tokio::select! {
                biased;
                _ = stop.changed() => return Duty::default(),
                () = tokio::time::sleep(pause) => {}
            }
            let attempt = lock.try_from_standby();
            if let Some(takeover) = takeover.as_ref().filter(|_| looks > 0) {
                looks -= 1;
                match &attempt {
                    Ok(StandbyAttempt::Held(_)) => {}
                    // As at the start: most likely only a look, of another
                    // instance on standby.
                    Ok(StandbyAttempt::Trying) if looks > 0 => continue,
                    Ok(StandbyAttempt::Denied(error)) => {
                        looks = 0;
                        tracing::warn!(lock = ?lock.path(), %error, "{LOCK_DENIED}");
                    }
                    Ok(StandbyAttempt::Leader | StandbyAttempt::Trying) => {
                        tracing::info!("another instance has the leader lock; on standby");
                        looks = 0;
                    }
                    Err(error) => {
                        tracing::warn!(
                            lock = ?lock.path(),
                            %error,
                            "the leader lock does not work here; leading without it: never run two instances on this volume"
                        );
                        return self.lead_without_lock(stop, takeover.clone()).await;
                    }
                }
            }
            if let Some(waiting) = outdated.as_ref().filter(|_| {
                !matches!(attempt, Ok(StandbyAttempt::Held(_))) && Instant::now() >= read_at
            }) {
                let read = tokio::select! {
                    biased;
                    _ = stop.changed() => return Duty::default(),
                    read = self.catch_up() => read,
                };
                match read {
                    Ok(()) => {
                        waiting.open();
                        outdated = None;
                    }
                    Err(error) => {
                        tracing::warn!(
                            code = %error.code,
                            error = ?error.message,
                            retry_ms = read_retry.as_millis() as u64,
                            "cannot read the state again; on standby with the apps already loaded"
                        );
                        read_at = Instant::now() + read_retry;
                        read_retry = (read_retry * 2).min(RETRY_MAX);
                    }
                }
            }
            let held = match attempt {
                Ok(StandbyAttempt::Held(held)) => held,
                Ok(StandbyAttempt::Leader) => {
                    // There is a leader again.
                    unread_since = None;
                    warn_denied_at = Instant::now();
                    continue;
                }
                // (EDG-148) It has the lock for as long as it reads the state: the
                // leader is still away.
                Ok(StandbyAttempt::Trying) => continue,
                Ok(StandbyAttempt::Denied(error)) => {
                    if Instant::now() >= warn_denied_at {
                        tracing::warn!(lock = ?lock.path(), %error, "{LOCK_DENIED}");
                        warn_denied_at = Instant::now() + DENIED_WARN_EVERY;
                    }
                    continue;
                }
                Err(error) => {
                    // There was a leader, so this is not the case of an instance
                    // alone: go on waiting.
                    if !warned {
                        tracing::warn!(%error, "cannot try the leader lock; still on standby");
                        warned = true;
                    }
                    continue;
                }
            };
            tracing::info!("the leader left; reading the state again");
            let taken = tokio::select! {
                biased;
                cut_release = async {
                    let _ = stop.changed().await;
                    deploy::boot_release_running()
                } => {
                    if cut_release {
                        // Only its shell gets killed, so what it started may
                        // still be writing.
                        std::mem::forget(held);
                    }
                    return Duty::default();
                }
                taken = self.take_over(true, &mut unread_since, takeover.as_ref()) => taken,
            };
            match taken {
                Ok(unread) => {
                    // The lock is held from here on, and `lead` binds the
                    // socket only after the role becomes `Leader`.
                    return self
                        .lead(Some(held), unread, Some(&lock), takeover.as_ref())
                        .await;
                }
                Err(error) => {
                    drop(held);
                    // The try that leads without the outside state is not later
                    // than its time.
                    let left = unread_since
                        .map(|since| OUTSIDE_STATE_WAIT.saturating_sub(since.elapsed()))
                        .filter(|left| !left.is_zero());
                    let wait = left.map_or(retry, |left| retry.min(left));
                    tracing::warn!(
                        code = %error.code,
                        error = ?error.message,
                        retry_ms = wait.as_millis() as u64,
                        "cannot read the state again; still on standby with the apps already loaded"
                    );
                    tokio::select! {
                        _ = stop.changed() => return Duty::default(),
                        () = wait_for_next_try(&lock, wait, &mut unread_since) => {}
                    }
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// Put in service what the last leader left on the volume. Nothing changes
    /// in this instance when it cannot be read, except for the outside state
    /// once it could not be read for [`OUTSIDE_STATE_WAIT`], counted in
    /// `unread_since`: then every process starts again, and the answer has why it
    /// could not be read.
    async fn take_over(
        &mut self,
        has_the_lock: bool,
        unread_since: &mut Option<Instant>,
        takeover: Option<&Takeover>,
    ) -> Result<Option<CoreError>, CoreError> {
        let started = Instant::now();
        // (EDG-187) Only here, before the volume is served again: never on
        // standby and never in catch_up.
        let roots: Vec<PathBuf> = self
            .state
            .index
            .all_roots()
            .into_iter()
            .filter(|(_, origin)| *origin != edger_core::WorkerOrigin::CoreBundled)
            .map(|(root, _)| root)
            .collect();
        let all_roots = self.state.index.all_roots();
        let _ = tokio::task::spawn_blocking(move || {
            if has_the_lock {
                crate::interrupted_swaps::clean_interrupted_swaps(&roots);
                crate::interrupted_uploads::clean_interrupted_uploads(&roots);
                // After them, which can put a version back (EDG-92).
                let is_of_apps = |origin| origin == edger_core::WorkerOrigin::User;
                let first_root = all_roots.iter().find(|(_, origin)| is_of_apps(*origin));
                if let Some((first_root, _)) = first_root {
                    let roots: Vec<_> = all_roots.iter().map(|(root, _)| root.clone()).collect();
                    crate::deno_cache_cleanup::clean_stale_deno_cache(first_root, &roots);
                }
            } else {
                crate::interrupted_swaps::report_interrupted_swaps(&roots);
                crate::interrupted_uploads::report_interrupted_uploads(&roots);
            }
        })
        .await;
        // Nobody else changes them any more: this instance has the lock.
        let read = OutsideState::read(&self.state.index, &self.state.server).await;
        let (now, unread) = match read {
            Ok(now) => {
                *unread_since = None;
                (Some(now), None)
            }
            Err(error) if unread_since.get_or_insert(started).elapsed() >= OUTSIDE_STATE_WAIT => {
                (None, Some(error))
            }
            Err(error) => return Err(error),
        };
        let (fresh, releases) = self.serve_the_volume(now).await?;
        if releases {
            // What is served from here on is up to date, and the versions that
            // wait for their release are not served.
            if let Some(takeover) = takeover {
                takeover.open();
            }
            deploy::run_releases_at_takeover(&fresh, &self.state.server.operational_events()).await;
            self.state.index.replace_with(&fresh)?;
            self.clear_key_cache();
        }
        Ok(unread)
    }

    /// (EDG-164) The state of the volume for an instance that does not lead: as
    /// in a takeover, and the pending releases stay with the leader. The leader
    /// may change it meanwhile, as after the start of an instance on standby.
    async fn catch_up(&mut self) -> Result<(), CoreError> {
        let now = OutsideState::read(&self.state.index, &self.state.server).await?;
        self.serve_the_volume(Some(now)).await?;
        deploy::prewarm_in_background(
            &self.state.index,
            &self.state.pool,
            &self.state.server.operational_events(),
        );
        Ok(())
    }

    /// Serve what is on the volume now, without the versions that wait for their
    /// release; the answer has all of them, and whether there is any. `now` was
    /// read before this, so a process that starts later runs nothing older.
    async fn serve_the_volume(
        &mut self,
        now: Option<OutsideState>,
    ) -> Result<(ManifestIndex, bool), CoreError> {
        let live = &self.state.index;
        let serving = live.clone();
        let loaded = Arc::clone(&self.loaded);
        let (fresh, stale, now) = tokio::task::spawn_blocking(move || {
            let fresh = load_manifests_at_takeover(&serving)?;
            // One look at the files, for the comparison and for the next one.
            let now = LoadedState {
                revisions: revisions(&fresh),
                outside: now,
            };
            let outside = now.outside.as_ref();
            let stale = stale_versions(&serving, &loaded, &fresh, &now.revisions, outside);
            Ok::<_, CoreError>((fresh, stale, now))
        })
        .await
        .map_err(|error| {
            CoreError::new(
                "DEPLOY_INTERNAL",
                format!("the state could not be read again: {error}"),
            )
        })??;

        // The apps of the last leader do not wait for the releases: only the
        // versions that need one do.
        let first = fresh.detached()?;
        let releases = deploy::hold_versions_to_release(&first);
        live.replace_with(&first)?;
        self.loaded = Arc::new(now);
        self.recycle(stale).await;
        self.clear_key_cache();
        Ok((fresh, releases))
    }

    fn clear_key_cache(&self) {
        if let Some(keys) = self.state.auth.key_service() {
            keys.clear_cache();
        }
    }

    /// Take the processes of `versions` out of service now, and let them end
    /// their visits in the background.
    async fn recycle(&self, versions: Vec<(String, String)>) {
        for (name, version) in versions {
            let pool = self.state.pool.clone();
            let mut recycle =
                Box::pin(async move { pool.recycle_worker(&name, Some(&version)).await });
            // The first poll already takes them out of the pool.
            let drained =
                std::future::poll_fn(|cx| std::task::Poll::Ready(recycle.as_mut().poll(cx))).await;
            if drained.is_pending() {
                tokio::spawn(recycle);
            }
        }
    }
}

/// Wait for the next try of a takeover. While the minute of the outside state is
/// counted, look at the lock every [`LOCK_POLL`]: a leader in between ends the
/// wait and starts the count again; another instance on standby does neither. A look gives the lock back at once.
async fn wait_for_next_try(lock: &LeaderLock, wait: Duration, unread_since: &mut Option<Instant>) {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        tokio::time::sleep_until(until.min(Instant::now() + LOCK_POLL)).await;
        if unread_since.is_some() && matches!(lock.try_from_standby(), Ok(StandbyAttempt::Leader)) {
            *unread_since = None;
            return;
        }
    }
}

/// The versions of `serving` whose processes must not go on: removed, turned
/// off, or with another configuration, other files, other secrets or another
/// database. All of them when `now` could not be read. `revisions` are of `fresh`.
fn stale_versions(
    serving: &ManifestIndex,
    loaded: &LoadedState,
    fresh: &ManifestIndex,
    revisions: &Revisions,
    now: Option<&OutsideState>,
) -> Vec<(String, String)> {
    let fresh = fresh
        .worker_refs()
        .into_iter()
        .map(|worker| ((worker.name.clone(), worker.version.clone()), worker))
        .collect::<HashMap<_, _>>();
    serving
        .worker_refs()
        .into_iter()
        .filter_map(|old| {
            let key = (old.name.clone(), old.version.clone());
            let same = fresh.get(&key).is_some_and(|new| {
                new.dir == old.dir
                    && new.kind == old.kind
                    && new.config == old.config
                    && revisions.contains_key(&key)
                    && loaded.revisions.get(&key) == revisions.get(&key)
                    && loaded
                        .outside
                        .as_ref()
                        .zip(now)
                        .is_some_and(|(then, now)| then.same_for(new, now))
            });
            (!same).then_some(key)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_secrets::AppSecretVault;
    use crate::js_engine::JsEngine;
    use crate::manifest_loader::{load_manifests_at_boot_with_engine, load_manifests_from_dirs};
    use std::path::Path;
    use zeroize::Zeroizing;

    fn write_app(root: &Path, name: &str, manifest: &str) -> PathBuf {
        let dir = root.join(name.replace(['@', '/'], "-"));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!("name: \"{name}\"\nversion: 1.0.0\n{manifest}");
        std::fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        std::fs::write(dir.join("index.ts"), "").unwrap();
        dir
    }

    const PROCESS: &str = "kind: fetch\nentrypoint: index.ts\nsecrets: [TOKEN]\n";

    fn vault(root: &tempfile::TempDir) -> AppSecretVault {
        let key = Zeroizing::new([7; 32]);
        AppSecretVault::open(root.path().join("vault.db"), key).unwrap()
    }

    fn outside(vault: &AppSecretVault, databases: &[(&str, Database)]) -> OutsideState {
        OutsideState {
            secrets: Some(vault.store().write_marks().unwrap()),
            databases: databases
                .iter()
                .map(|(name, database)| {
                    let (namespace, _) = edger_core::worker_ref::parse_namespaced_name(name);
                    ((name.to_string(), namespace), *database)
                })
                .collect(),
        }
    }

    /// The names of the versions to recycle, sorted.
    fn stale(root: &Path, then: Option<OutsideState>, now: &OutsideState) -> Vec<String> {
        let serving = load_manifests_from_dirs(&[root.to_path_buf()]).unwrap();
        stale_after(root, &serving, revisions(&serving), then, now)
    }

    fn stale_after(
        root: &Path,
        serving: &ManifestIndex,
        revisions: Revisions,
        then: Option<OutsideState>,
        now: &OutsideState,
    ) -> Vec<String> {
        let fresh = load_manifests_from_dirs(&[root.to_path_buf()]).unwrap();
        let loaded = LoadedState {
            revisions,
            outside: then,
        };
        let mut names: Vec<_> = stale_versions(
            serving,
            &loaded,
            &fresh,
            &super::revisions(&fresh),
            Some(now),
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect();
        names.sort();
        names
    }

    #[test]
    fn an_app_that_asks_for_a_version_starts_again_only_when_the_secret_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let vault = vault(&root);
        for (name, more) in [("follows", ""), ("asks", "secretVersions: { TOKEN: 1 }\n")] {
            write_app(root.path(), name, &format!("{PROCESS}{more}"));
            vault.set(name, "TOKEN", "one").unwrap();
        }
        let then = outside(&vault, &[]);
        for name in ["follows", "asks"] {
            vault.set(name, "TOKEN", "two").unwrap();
        }
        let written = stale(root.path(), Some(then), &outside(&vault, &[]));
        assert_eq!(written, ["follows"]);
        let then = outside(&vault, &[]);
        vault.delete("asks", "TOKEN").unwrap();
        let removed = stale(root.path(), Some(then), &outside(&vault, &[]));
        assert_eq!(removed, ["asks"]);
    }

    #[test]
    fn only_the_apps_whose_secrets_changed_start_again() {
        let root = tempfile::tempdir().unwrap();
        let apps = [
            "swapped",
            "twice",
            "created",
            "removed",
            "untouched",
            "@a/app",
            "@b/app",
        ];
        for name in apps {
            write_app(root.path(), name, PROCESS);
        }
        write_app(
            root.path(),
            "wasm",
            "kind: wasm\nentrypoint: index.wasm\nsecrets: [TOKEN]\n",
        );
        let vault = vault(&root);
        for name in apps.iter().filter(|name| **name != "created") {
            vault.set(name, "TOKEN", "old").unwrap();
        }
        vault.set("wasm", "TOKEN", "old").unwrap();
        // Most likely within one second, the resolution of the dates in the vault.
        vault.set("twice", "TOKEN", "first").unwrap();
        let then = outside(&vault, &[]);
        assert!(stale(root.path(), Some(outside(&vault, &[])), &then).is_empty());

        for (name, value) in [("swapped", "new"), ("twice", "second"), ("created", "new")] {
            vault.set(name, "TOKEN", value).unwrap();
        }
        vault.set("@a/app", "TOKEN", "new").unwrap();
        vault.set("wasm", "TOKEN", "new").unwrap();
        // Not one the app declares.
        vault.set("untouched", "OTHER", "new").unwrap();
        vault.delete("removed", "TOKEN").unwrap();
        assert_eq!(
            stale(root.path(), Some(then), &outside(&vault, &[])),
            ["@a/app", "created", "removed", "swapped", "twice"]
        );
    }

    // EDG-152: on workerd the wrangler file may be the only one to name them.
    #[test]
    fn a_secret_that_only_the_wrangler_file_names_starts_its_app_again() {
        let root = tempfile::tempdir().unwrap();
        for name in ["changed", "kept"] {
            let dir = write_app(root.path(), name, "");
            let config = r#"{"main":"index.ts","compatibility_date":"2026-12-01","no_bundle":true,"secrets":{"required":["TOKEN"]}}"#;
            std::fs::write(dir.join("wrangler.json"), config).unwrap();
        }
        let load = || {
            load_manifests_at_boot_with_engine(
                &[],
                None,
                &[root.path().to_path_buf()],
                Default::default(),
                JsEngine::Workerd,
            )
            .unwrap()
        };
        let vault = vault(&root);
        let (serving, then) = (load(), outside(&vault, &[]));
        vault.set("changed", "TOKEN", "new").unwrap();
        let loaded = LoadedState {
            revisions: revisions(&serving),
            outside: Some(then),
        };
        let (now, fresh) = (outside(&vault, &[]), load());
        assert_eq!(
            stale_versions(&serving, &loaded, &fresh, &revisions(&fresh), Some(&now)),
            [("changed".to_owned(), "1.0.0".to_owned())]
        );
    }

    /// (EDG-60) What the operator set on the instance that led is not in the manifest.
    #[test]
    fn an_app_whose_variables_changed_starts_again() {
        use edger_core::env_vars::EnvSettings;
        let root = tempfile::tempdir().unwrap();
        for name in ["changed", "kept"] {
            write_app(root.path(), name, PROCESS);
        }
        let vault = vault(&root);
        let state = || outside(&vault, &[]);
        let serving = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        let settings = EnvSettings {
            operator: [("DB".to_owned(), Some("other".to_owned()))].into(),
            ..Default::default()
        };
        crate::app_env::write_settings(&root.path().join("changed"), &settings).unwrap();
        let then = revisions(&serving);
        assert_eq!(
            stale_after(root.path(), &serving, then, Some(state()), &state()),
            ["changed"]
        );
    }

    #[test]
    fn a_database_that_changed_starts_its_app_again() {
        use SqldRegistryState::{Conflict, Intent, Ready};
        let root = tempfile::tempdir().unwrap();
        for name in ["bound", "broken", "@a/app", "@b/app", "kept"] {
            write_app(root.path(), name, PROCESS);
        }
        let vault = vault(&root);
        let then = outside(
            &vault,
            &[
                ("broken", Database::Bound(Ready)),
                ("@a/app", Database::Bound(Intent)),
                ("@b/app", Database::Bound(Conflict)),
                ("kept", Database::Refused),
            ],
        );
        let now = outside(
            &vault,
            &[
                ("bound", Database::Bound(Ready)),
                ("broken", Database::Refused),
                ("@a/app", Database::Bound(Ready)),
                ("@b/app", Database::Bound(Conflict)),
                ("kept", Database::Refused),
            ],
        );
        assert_eq!(
            stale(root.path(), Some(then), &now),
            ["@a/app", "bound", "broken"]
        );
    }

    /// [persist]: one bad record stays with its app; a registry that cannot be
    /// read is an error, so the takeover waits for it.
    #[test]
    fn a_bad_record_is_not_a_registry_that_cannot_be_read() {
        use SqldRegistryError::{Integrity, InvalidRbacNamespace, InvalidWorker, Storage};
        let lookup = |error| Database::from_lookup("app", Err(SqldProvisionError::Registry(error)));
        for error in [Integrity, InvalidWorker, InvalidRbacNamespace] {
            assert!(matches!(lookup(error), Ok(Database::Refused)), "{error:?}");
        }
        assert!(lookup(Storage).is_err());
        assert!(Database::from_lookup("app", Err(SqldProvisionError::Unavailable)).is_err());
        assert!(matches!(
            Database::from_lookup("app", Ok(None)),
            Ok(Database::None)
        ));
    }

    /// The host renews the token of a managed database every few hours; a token
    /// the operator wrote is a secret like the others.
    #[test]
    fn a_renewed_database_token_does_not_start_the_app_again() {
        let root = tempfile::tempdir().unwrap();
        let manifest = PROCESS.replace("TOKEN", SQLD_TOKEN_SECRET);
        for name in ["managed", "manual"] {
            write_app(root.path(), name, &manifest);
        }
        let vault = vault(&root);
        let bound = [("managed", Database::Bound(SqldRegistryState::Ready))];
        let write = |value: &str| {
            for name in ["managed", "manual"] {
                vault.set(name, SQLD_TOKEN_SECRET, value).unwrap();
            }
        };
        write("old");
        let then = outside(&vault, &bound);
        write("new");
        assert_eq!(
            stale(root.path(), Some(then), &outside(&vault, &bound)),
            ["manual"]
        );
    }

    #[test]
    fn without_the_state_of_the_boot_every_process_starts_again() {
        let root = tempfile::tempdir().unwrap();
        write_app(root.path(), "process", PROCESS);
        write_app(
            root.path(),
            "page",
            "kind: static-spa\nentrypoint: index.ts\n",
        );
        // `page` has no process: taking it out of the pool costs nothing.
        assert_eq!(
            stale(root.path(), None, &outside(&vault(&root), &[])),
            ["page", "process"]
        );
    }

    /// The other inputs of a process: its files and its manifest.
    #[test]
    fn another_revision_or_another_config_starts_the_app_again() {
        let root = tempfile::tempdir().unwrap();
        for name in ["files", "config", "kept"] {
            write_app(root.path(), name, PROCESS);
        }
        let serving = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        let before = revisions(&serving);
        deploy::bump_worker_revision(
            &crate::version_dir::open_version_dir(&root.path().join("files")).unwrap(),
        )
        .unwrap();
        write_app(
            root.path(),
            "config",
            &format!("{PROCESS}env:\n  MODE: new\n"),
        );
        let same = outside(&vault(&root), &[]);
        assert_eq!(
            stale_after(
                root.path(),
                &serving,
                before,
                Some(outside(&vault(&root), &[])),
                &same
            ),
            ["config", "files"]
        );
    }

    /// F2: with `EDGER_HTTP_DRAIN_MS=0`, work that nobody waits for and that does
    /// not end leaves the lock with the process, and the exit goes on.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_exit_without_a_limit_does_not_wait_forever_and_keeps_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let lock = LeaderLock::for_worker_roots(&[root.path().to_path_buf()]).unwrap();
        let LockAttempt::Held(held) = lock.try_acquire().unwrap() else {
            panic!("nobody holds it");
        };
        let leadership = Leadership::default();
        let handover = Handover {
            leadership: leadership.clone(),
            held: Mutex::new(Some(Held::Leading(Duty {
                cron: None,
                lock: Some(held),
                socket: None,
            }))),
        };
        let _orphan = leadership.begin_change().unwrap();
        let started = Instant::now();
        let day = Duration::from_secs(24 * 3600);
        tokio::time::timeout(day, handover.step_down(None))
            .await
            .expect("the exit waits forever");
        assert_eq!(started.elapsed().as_secs(), 300);
        assert!(matches!(lock.try_acquire().unwrap(), LockAttempt::Busy));
    }

    /// (EDG-234) A forwarded visit that is still in progress gets its answer, and
    /// does not keep the next leader out meanwhile.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_forwarded_visit_in_progress_does_not_hold_the_lock() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = tempfile::tempdir().unwrap();
        let lock = LeaderLock::for_worker_roots(&[root.path().to_path_buf()]).unwrap();
        let LockAttempt::Held(held) = lock.try_acquire().unwrap() else {
            panic!("nobody holds it");
        };
        let app = Router::new().route(
            "/slow",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                "whole"
            }),
        );
        let socket = crate::leader_forward::LeaderSocket::bind_and_serve(lock.socket_path(), app);
        let handover = Handover {
            leadership: Leadership::default(),
            held: Mutex::new(Some(Held::Leading(Duty {
                cron: None,
                lock: Some(held),
                socket: Some(socket.expect("it listens")),
            }))),
        };
        let mut visit = tokio::net::UnixStream::connect(lock.socket_path())
            .await
            .unwrap();
        visit
            .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let started = Instant::now();
        let leaving = tokio::spawn(async move {
            handover.step_down(Some(Duration::from_secs(20))).await;
        });
        while !matches!(lock.try_acquire().unwrap(), LockAttempt::Held(_)) {
            assert!(started.elapsed() < Duration::from_secs(1), "the lock waits");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!leaving.is_finished(), "the exit waits for the visit");
        let mut answer = String::new();
        visit.read_to_string(&mut answer).await.unwrap();
        assert!(answer.ends_with("whole"), "{answer}");
        leaving.await.unwrap();
    }

    /// EDG-122 [E4]: what holds a takeover, and for how long.
    #[cfg(unix)]
    mod unread_outside_state {
        use super::*;
        use crate::auth::ControlAuth;
        use edger_worker::{PoolConfig, WorkerPool};
        use std::sync::Arc;

        struct Mock;

        impl edger_worker::IsolateFactory for Mock {
            fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn edger_core::Isolate> {
                Box::new(edger_isolation::MockIsolate::new())
            }
        }

        struct Standby {
            root: tempfile::TempDir,
            lock: LeaderLock,
            leadership: Leadership,
            _stop: watch::Sender<bool>,
            started: Instant,
            _task: JoinHandle<Duty>,
        }

        impl Standby {
            /// On standby, with the lock free and a vault that can be read.
            async fn start(prepare: impl FnOnce(&Self)) -> Self {
                let root = tempfile::tempdir().unwrap();
                write_app(root.path(), "app", PROCESS);
                let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
                index.set_roots(vec![root.path().to_path_buf()]);
                let server = ServerState::new_unready();
                let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Mock));
                server.mark_ready(pool.clone());
                server.set_app_secrets(Arc::new(vault(&root)));
                let leadership = server.leadership();
                leadership.set_role(LeadershipRole::Standby);
                let loaded = LoadedState::read(&index, &server).await;
                assert!(loaded.outside.is_some());
                let successor = Successor {
                    state: OrchestratorState {
                        server,
                        pool,
                        index,
                        auth: ControlAuth::with_static_key("root"),
                    },
                    app: Router::new(),
                    cron: None,
                    loaded: Arc::new(loaded),
                };
                let lock = LeaderLock::for_worker_roots(&[root.path().to_path_buf()]).unwrap();
                let (stop, stopped) = watch::channel(false);
                let (go, gone) = tokio::sync::oneshot::channel::<()>();
                let waiting = lock.clone();
                let task = tokio::spawn(async move {
                    let _ = gone.await;
                    successor.lead_when_free(waiting, stopped, None).await
                });
                let standby = Self {
                    root,
                    lock,
                    leadership,
                    _stop: stop,
                    started: Instant::now(),
                    _task: task,
                };
                prepare(&standby);
                go.send(()).unwrap();
                standby
            }

            fn sql(&self, sql: &str) {
                let vault = rusqlite::Connection::open(self.root.path().join("vault.db")).unwrap();
                vault.execute_batch(sql).unwrap();
            }

            fn break_vault(&self) {
                self.sql("ALTER TABLE app_secrets RENAME COLUMN nonce TO hidden");
            }

            fn repair_vault(&self) {
                self.sql("ALTER TABLE app_secrets RENAME COLUMN hidden TO nonce");
            }

            fn break_index(&self) {
                let policies = self.root.path().join(".edger-routing");
                std::fs::create_dir_all(&policies).unwrap();
                std::fs::write(policies.join("broken.json"), "{").unwrap();
            }

            fn repair_index(&self) {
                std::fs::remove_file(self.root.path().join(".edger-routing/broken.json")).unwrap();
            }

            async fn at(&self, seconds: u64) {
                tokio::time::sleep_until(self.started + Duration::from_secs(seconds)).await;
            }

            fn leads(&self) -> bool {
                self.leadership.is_leader()
            }

            /// The whole seconds it took to lead.
            async fn led_after(&self) -> u64 {
                while !self.leads() {
                    assert!(
                        self.started.elapsed() < Duration::from_secs(3600),
                        "never led"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                self.started.elapsed().as_secs()
            }
        }

        #[tokio::test(start_paused = true)]
        async fn it_leads_without_it_after_a_minute() {
            let standby = Standby::start(Standby::break_vault).await;
            standby.at(59).await;
            assert!(!standby.leads(), "too early");
            assert!((60..=61).contains(&standby.led_after().await));
        }

        #[tokio::test(start_paused = true)]
        async fn a_vault_that_is_back_in_time_is_waited_for() {
            let standby = Standby::start(Standby::break_vault).await;
            standby.at(20).await;
            standby.repair_vault();
            assert!((20..59).contains(&standby.led_after().await));
        }

        #[tokio::test(start_paused = true)]
        async fn another_failure_holds_it_for_as_long_as_it_lasts() {
            let standby = Standby::start(Standby::break_index).await;
            standby.at(1800).await;
            assert!(!standby.leads(), "it leads on a state it could not read");
            standby.repair_index();
            assert!((1800..=1831).contains(&standby.led_after().await));
        }

        /// Class variant: both. The minute ends the wait for the vault only.
        #[tokio::test(start_paused = true)]
        async fn an_unread_vault_does_not_cover_another_failure() {
            let standby = Standby::start(|standby| {
                standby.break_vault();
                standby.break_index();
            })
            .await;
            standby.at(600).await;
            assert!(!standby.leads());
            standby.repair_index();
            assert!((600..=631).contains(&standby.led_after().await));
        }

        /// The minute is of one failure in a row: it starts again when the vault
        /// was read in between.
        #[tokio::test(start_paused = true)]
        async fn a_read_in_between_starts_the_minute_again() {
            let standby = Standby::start(|standby| {
                standby.break_vault();
                standby.break_index();
            })
            .await;
            standby.at(20).await;
            standby.repair_vault();
            // Read at least once until here: a try comes every 30 s at most.
            standby.at(55).await;
            standby.break_vault();
            standby.repair_index();
            standby.at(110).await;
            assert!(!standby.leads(), "the first failure was counted");
            assert!((110..=150).contains(&standby.led_after().await));
        }

        /// The same leader between two tries: it is seen all the same.
        #[tokio::test(start_paused = true)]
        async fn a_leader_between_two_tries_starts_the_minute_again() {
            let standby = Standby::start(Standby::break_vault).await;
            standby.at(34).await;
            let LockAttempt::Held(leader) = standby.lock.try_acquire().unwrap() else {
                panic!("the wait between two tries holds the lock");
            };
            standby.at(58).await;
            assert!(!standby.leads());
            drop(leader);
            standby.at(117).await;
            assert!(!standby.leads(), "the time before that leader was counted");
            assert!((118..=120).contains(&standby.led_after().await));
        }

        /// EDG-148: another instance on standby, whose reads of the vault take 5 s
        /// each, is not a leader.
        #[tokio::test(start_paused = true)]
        async fn another_instance_on_standby_does_not_start_the_minute_again() {
            let standby = Standby::start(Standby::break_vault).await;
            let lock = standby.lock.clone();
            let other = tokio::spawn(async move {
                let mut tries = 0;
                loop {
                    if let Ok(StandbyAttempt::Held(held)) = lock.try_from_standby() {
                        tries += 1;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        drop(held);
                    }
                    if tries > 6 {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            });
            standby.at(59).await;
            assert!(!standby.leads(), "too early");
            // Its last read may be in the way.
            assert!((60..=66).contains(&standby.led_after().await));
            other.await.unwrap();
        }

        /// [boundary]
        #[tokio::test(start_paused = true)]
        async fn the_minute_is_over_at_sixty_seconds_and_not_before() {
            let root = tempfile::tempdir().unwrap();
            let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
            index.set_roots(vec![root.path().to_path_buf()]);
            let server = ServerState::new_unready();
            server.set_app_secrets(Arc::new(vault(&root)));
            let loaded = Arc::new(LoadedState::read(&index, &server).await);
            let mut successor = Successor {
                state: OrchestratorState {
                    server,
                    pool: WorkerPool::with_factory(PoolConfig::default(), Arc::new(Mock)),
                    index,
                    auth: ControlAuth::with_static_key("root"),
                },
                app: Router::new(),
                cron: None,
                loaded,
            };
            rusqlite::Connection::open(root.path().join("vault.db"))
                .unwrap()
                .execute_batch("DROP TABLE app_secrets")
                .unwrap();
            let mut since = None;
            assert!(successor.take_over(true, &mut since, None).await.is_err());
            assert!(since.is_some());
            tokio::time::advance(OUTSIDE_STATE_WAIT - Duration::from_millis(1)).await;
            assert!(successor.take_over(true, &mut since, None).await.is_err());
            tokio::time::advance(Duration::from_millis(1)).await;
            let unread = successor.take_over(true, &mut since, None).await.unwrap();
            assert!(unread.is_some());
        }

        /// The other side: a leader that boots during the wait gets the lock,
        /// even when it meets a look at it.
        #[test]
        fn a_look_at_the_lock_does_not_make_a_boot_stand_by() {
            let root = tempfile::tempdir().unwrap();
            let roots = [root.path().to_path_buf()];
            let lock = LeaderLock::for_worker_roots(&roots).unwrap();
            let LockAttempt::Held(look) = lock.try_acquire().unwrap() else {
                panic!("nobody holds it");
            };
            let looking = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(2));
                drop(look);
            });
            let role = BootRole::take(&roots, &Leadership::default());
            looking.join().unwrap();
            assert!(matches!(role, BootRole::Leader(Some(_))), "{role:?}");
            // A real leader is still one.
            let second = BootRole::take(&roots, &Leadership::default());
            assert!(second.is_standby());
        }

        /// It is counted from when the leader left, and a new leader is one.
        #[tokio::test(start_paused = true)]
        async fn another_leader_starts_the_minute_again() {
            let standby = Standby::start(Standby::break_vault).await;
            standby.at(40).await;
            let LockAttempt::Held(leader) = standby.lock.try_acquire().unwrap() else {
                panic!("free between two tries");
            };
            standby.at(100).await;
            assert!(!standby.leads());
            drop(leader);
            standby.at(158).await;
            assert!(!standby.leads(), "the time of the other leader was counted");
            assert!((160..=162).contains(&standby.led_after().await));
        }

        #[test]
        fn without_the_state_of_now_every_process_starts_again() {
            let root = tempfile::tempdir().unwrap();
            for name in ["one", "two"] {
                write_app(root.path(), name, PROCESS);
            }
            let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
            let loaded = LoadedState {
                revisions: revisions(&index),
                outside: Some(outside(&vault(&root), &[])),
            };
            let now = outside(&vault(&root), &[]);
            let stale = |now| stale_versions(&index, &loaded, &index, &loaded.revisions, now);
            assert!(stale(Some(&now)).is_empty());
            assert_eq!(stale(None).len(), 2);
        }
    }
}
