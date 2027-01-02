//! The apps that keep data on workerd (EDG-153): which version may open them,
//! which apps need a process without any visit, and how much they take.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use edger_core::{CoreError, Isolate, IsolationError, WorkerRef};
use edger_isolation::workerd::{
    check_workerd_app, clear_removed_workerd_data, has_workerd_data, runs_on_workerd,
    workerd_data_bytes, workerd_data_keys, workerd_data_sizes, DataAccess, DataOwner, DataRemoval,
    KeptProcess, MigrationOutcome, MigrationReport, ProcessEnd, WorkerdDataSize, WorkerdFiles,
    WorkerdRuntime, WorkerdStore, WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION,
    WORKERD_MIGRATION_FAILED, WORKERD_NOT_DELIVERED,
};
use edger_worker::IsolateFactory;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::leadership::{Leadership, LeadershipRole};
use crate::manifest_index_stub::{Installation, ManifestIndex};
use crate::observability::{
    OperationalEventInput, OperationalEventLevel, OperationalEventSource, OperationalStore,
};
use crate::workerd_backup::{Copies, CopyError, CopyKind, DataCopy, Kept, KEEP};

/// How often the apps that need a process are looked at: how late one starts
/// again after it died, and how late a new default version starts by itself.
const TICK: Duration = Duration::from_millis(250);
/// The wait after a start that failed, doubled on each one in a row.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A process that ends before this counts as a start that failed.
const STEADY: Duration = Duration::from_secs(60);
/// How often each of these processes is asked, while it has no visit, whether it
/// still answers. A visit that finds the app in a loop notices it by itself.
const ASK_EVERY: Duration = Duration::from_secs(30);
/// The same for an app that was in a loop, for [`HUNG_STEADY`]: it is found out
/// as soon as it does it again.
const ASK_HUNG_EVERY: Duration = Duration::from_secs(1);
const HUNG_STEADY: Duration = Duration::from_secs(60 * 60);
/// The first wait of an app that was in a loop, and how many times longer than
/// the loop the wait becomes: it then has less than 5% of one core.
const HUNG_RETRY_MIN: Duration = Duration::from_secs(10);
const HUNG_REST: u32 = 20;
/// A start that failed after this may have been in a loop as well.
const SLOW_START: Duration = Duration::from_secs(5);
const MEASURE_EVERY: Duration = Duration::from_secs(60);
/// (EDG-211) How often the time of the last copy of each app is looked at.
const COPY_LOOK: Duration = Duration::from_secs(5);
/// The wait after a scheduled copy that failed.
const COPY_RETRY: Duration = Duration::from_secs(5 * 60);
const COPY_EVERY_VAR: &str = "EDGER_WORKERD_BACKUP_EVERY";
const COPY_EVERY_MIN: Duration = Duration::from_secs(60);
const COPIES_KEPT_VAR: &str = "EDGER_WORKERD_BACKUP_KEEP";
const COPIES_KEPT_MAX: usize = 1000;
/// How long this EdgeR waits for its processes to leave the data when it ends:
/// the 10 s of the visits, the 1 s of the process, and a margin.
const GIVE_BACK_LIMIT: Duration = Duration::from_secs(12);

/// Only the version that the route without a version serves, and only in the
/// EdgeR that leads. One on standby may know an older default version, so it
/// waits even when nobody has the data.
pub struct DefaultVersionOwner {
    index: ManifestIndex,
    leadership: Leadership,
    events: OperationalStore,
}

impl DefaultVersionOwner {
    pub fn new(index: ManifestIndex, leadership: Leadership, events: OperationalStore) -> Self {
        Self {
            index,
            leadership,
            events,
        }
    }
}

impl DataOwner for DefaultVersionOwner {
    fn access(&self, name: &str, version: &str) -> DataAccess {
        match self.leadership.role() {
            LeadershipRole::Stopping => return DataAccess::Never,
            LeadershipRole::Standby => return DataAccess::NotYet,
            LeadershipRole::Leader => {}
        }
        if self.index.served_version(name).as_deref() == Some(version) {
            DataAccess::Open
        } else {
            DataAccess::OtherVersion
        }
    }

    fn migrated(&self, report: &MigrationReport) {
        let (level, outcome, code) = match report.outcome {
            MigrationOutcome::Applied => (OperationalEventLevel::Info, "ok", None),
            MigrationOutcome::Cancelled => (OperationalEventLevel::Info, "cancelled", None),
            MigrationOutcome::Failed => (
                OperationalEventLevel::Warn,
                "failed",
                Some(WORKERD_MIGRATION_FAILED.to_owned()),
            ),
        };
        self.events.record(OperationalEventInput {
            version: Some(report.version.clone()),
            code,
            ..data_event(
                "workerd.migrations",
                level,
                &report.worker,
                outcome,
                report.duration,
                format!("{} files applied", report.applied),
            )
        });
    }
}

/// An operational event about the data of an app: how much and how long, and
/// nothing of what they are.
pub(crate) fn data_event(
    kind: &str,
    level: OperationalEventLevel,
    worker: &str,
    outcome: &str,
    duration: Duration,
    message: String,
) -> OperationalEventInput {
    OperationalEventInput {
        source: OperationalEventSource::Orchestrator,
        kind: kind.into(),
        level,
        namespace: edger_core::parse_namespaced_name(worker).0,
        worker: Some(worker.into()),
        version: None,
        process_id: None,
        request_id: None,
        trace_id: None,
        outcome: Some(outcome.into()),
        status: None,
        duration_ms: Some(duration.as_millis() as u64),
        timeout_ms: None,
        code: None,
        message: Some(message),
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    }
}

/// The event of an operation on the data of an app, in the log and in the store.
pub(crate) fn record_data_event<T>(
    events: &OperationalStore,
    kind: &str,
    name: &str,
    duration: Duration,
    result: &Result<T, CoreError>,
    message: impl FnOnce(&T) -> String,
) {
    let (level, outcome, code, message) = match result {
        Ok(done) => (OperationalEventLevel::Info, "ok", None, message(done)),
        Err(err) => {
            let code = Some(err.code.clone());
            (OperationalEventLevel::Warn, "failed", code, String::new())
        }
    };
    let event = data_event(kind, level, name, outcome, duration, message);
    events.record(OperationalEventInput { code, ..event });
}

pub(crate) const COPY_EVENT: &str = "workerd.data_backup";

pub(crate) fn copy_message(copy: &DataCopy) -> String {
    format!(
        "{} bytes, app stopped for {} ms",
        copy.bytes,
        copy.still.as_millis()
    )
}

/// (EDG-211) How often EdgeR copies the data of each app by itself; `None`: never.
pub fn copy_every_from_env() -> Option<Duration> {
    copy_every(&std::env::var(COPY_EVERY_VAR).unwrap_or_default())
}

fn copy_every(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() || value == "0" {
        return None;
    }
    let every = edger_core::config::parse_duration_string_to_ms(value).map(Duration::from_millis);
    let every = every.filter(|every| *every >= COPY_EVERY_MIN);
    if every.is_none() {
        tracing::warn!(
            "{COPY_EVERY_VAR} must be a time of 1m or more, such as 6h; the data of the apps are NOT copied by themselves"
        );
    }
    every
}

/// (EDG-236) How many scheduled copies of each app stay.
pub fn copies_kept_from_env() -> usize {
    copies_kept(&std::env::var(COPIES_KEPT_VAR).unwrap_or_default())
}

fn copies_kept(value: &str) -> usize {
    let value = value.trim();
    if value.is_empty() {
        return KEEP;
    }
    let kept = value.parse().ok();
    kept.filter(|kept| (1..=COPIES_KEPT_MAX).contains(kept))
        .unwrap_or_else(|| {
            tracing::warn!(
                "{COPIES_KEPT_VAR} must be a number from 1 to {COPIES_KEPT_MAX}; the last {KEEP} scheduled copies of each app are kept"
            );
            KEEP
        })
}

/// What is known of the data of one app.
#[derive(Clone, Debug)]
pub struct DataMeasure {
    pub size: WorkerdDataSize,
    /// In seconds since 1970, of the newest copy.
    pub copied_at: Option<i64>,
}

/// (EDG-221) What an app keeps, for a person.
#[derive(Debug)]
pub(crate) struct DataSummary {
    pub stores: Vec<WorkerdStore>,
    pub bytes: u64,
    pub last_copy: Option<jiff::Timestamp>,
}

/// Where the data are and how large they were at the last look.
#[derive(Clone, Debug)]
pub struct DataFolders {
    state_root: PathBuf,
    scheduled: usize,
    measures: Arc<Mutex<Vec<DataMeasure>>>,
    /// (EDG-163) One copy, restore or deletion at a time.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// (EDG-221) One walk of a whole folder at a time for whoever looks at it.
    look: Arc<tokio::sync::Mutex<()>>,
}

impl DataFolders {
    pub fn new(state_root: PathBuf) -> Self {
        Self {
            state_root,
            scheduled: KEEP,
            measures: Arc::default(),
            turn: Arc::default(),
            look: Arc::default(),
        }
    }

    /// (EDG-236) With another number of scheduled copies of each app.
    pub fn keeping_scheduled(self, scheduled: usize) -> Self {
        Self { scheduled, ..self }
    }

    pub(crate) fn state_root(&self) -> &Path {
        &self.state_root
    }

    pub fn has_data(&self, name: &str) -> bool {
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        has_workerd_data(&self.state_root, namespace.as_deref(), name)
    }

    pub fn measures(&self) -> Vec<DataMeasure> {
        self.measures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// (EDG-163) Delete what a copy and a deletion that were cut left behind, once
    /// this instance leads. In another instance that leads they may be in progress,
    /// so this one gives the lock back only after the last deletion.
    pub async fn clear_leftovers(self, leadership: Leadership) {
        while !leadership.is_leader() {
            tokio::time::sleep(TICK).await;
        }
        let turn = Arc::clone(&self.turn).lock_owned().await;
        let Ok(change) = leadership.begin_change() else {
            return;
        };
        let cleared = tokio::task::spawn_blocking(move || {
            let _until_the_end = (turn, change);
            clear_removed_workerd_data(&self.state_root);
            Copies::clear_unfinished(&self.state_root, &|| !leadership.is_leader())
        });
        match cleared.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "an unfinished copy of the data of an app was not deleted");
            }
            Err(error) => {
                tracing::warn!(%error, "the unfinished copies of data were not deleted");
            }
        }
    }

    /// Look at the folders now and then, away from the threads of the visits.
    pub async fn measure(self) {
        loop {
            let root = self.state_root.clone();
            let measured = tokio::task::spawn_blocking(move || {
                let sizes = workerd_data_sizes(&root).into_iter();
                let measures = sizes.map(|size| DataMeasure {
                    copied_at: Copies::of(&root, size.key.as_ref())
                        .last()
                        .map(|time| time.as_second()),
                    size,
                });
                measures.collect()
            });
            match measured.await {
                Ok(measures) => {
                    *self.measures.lock().unwrap_or_else(PoisonError::into_inner) = measures;
                }
                Err(error) => tracing::warn!(%error, "the data of the apps were not measured"),
            }
            tokio::time::sleep(MEASURE_EVERY).await;
        }
    }

    /// (EDG-211) Copy the data of each app whose newest copy is older than `every`,
    /// one app at a time, while this instance leads. The time is the one of the copy
    /// on the disk, so a restart or another leader neither repeats nor skips one.
    pub async fn copy_every(
        self,
        every: Duration,
        runtime: Arc<WorkerdRuntime>,
        leadership: Leadership,
        events: OperationalStore,
    ) {
        tracing::info!(
            ?every,
            kept = self.scheduled,
            "the data of each app on workerd are copied by themselves"
        );
        // By the name of the folder.
        let mut failed: HashMap<String, Instant> = HashMap::new();
        loop {
            tokio::time::sleep(COPY_LOOK).await;
            if !leadership.is_leader() {
                continue;
            }
            let root = self.state_root.clone();
            let due = tokio::task::spawn_blocking(move || {
                let mut keys = workerd_data_keys(&root);
                keys.retain(|(key, _)| {
                    let last = Copies::of(&root, key.as_ref()).last();
                    let age = last.map(|last| jiff::Timestamp::now().duration_since(last));
                    // A negative age is a clock that has just gone back.
                    age.is_none_or(|age| age.unsigned_abs() >= every)
                });
                keys
            });
            let due = due.await.unwrap_or_else(|error| {
                tracing::warn!(%error, "the copies of the data were not looked at");
                Vec::new()
            });
            failed.retain(|_, since| since.elapsed() < COPY_RETRY.min(every));
            for (key, name) in due {
                if failed.contains_key(&key) {
                    continue;
                }
                // The turn first: what waits for it does not hold the shutdown.
                let turn = Arc::clone(&self.turn).lock_owned().await;
                let Ok(_change) = leadership.begin_change() else {
                    break;
                };
                let since = Instant::now();
                let copied = match &name {
                    Some(name) => {
                        let runtime = Arc::clone(&runtime);
                        self.copy(turn, CopyKind::Scheduled, runtime, leadership.clone(), name)
                            .await
                    }
                    None => Err(unavailable(
                        &key,
                        "scheduled backup",
                        &"the name of the app is too long to be read from its folder; copy it through the route",
                    )),
                };
                match &copied {
                    // Cut by the end of this EdgeR: the next one makes it.
                    Err(_) if !leadership.is_leader() => break,
                    // The data were deleted after the look.
                    Err(err) if err.code == "NOT_FOUND" => continue,
                    Err(err) => {
                        tracing::warn!(worker = name.as_ref().unwrap_or(&key), code = %err.code, "a scheduled copy of the data of an app failed");
                        failed.insert(key.clone(), Instant::now());
                    }
                    Ok(_) => {}
                }
                record_data_event(
                    &events,
                    COPY_EVENT,
                    name.as_ref().unwrap_or(&key),
                    since.elapsed(),
                    &copied,
                    |copy| format!("scheduled: {}", copy_message(copy)),
                );
            }
        }
    }
}

/// (EDG-163) The other copy or deletion has not ended.
pub(crate) const DATA_OPERATION_IN_PROGRESS: &str = "WORKERD_DATA_OPERATION_IN_PROGRESS";
/// The volume has no room for the copy.
pub(crate) const BACKUP_NO_SPACE: &str = "WORKERD_BACKUP_NO_SPACE";
/// The copy or the deletion failed, or this EdgeR has no workerd.
pub(crate) const DATA_UNAVAILABLE: &str = "WORKERD_DATA_UNAVAILABLE";
/// The app is installed, so its data may be in use.
pub(crate) const DATA_IN_USE: &str = "WORKERD_DATA_IN_USE";

/// (EDG-212) The copy does not agree with itself, so it was not restored.
pub(crate) const BACKUP_DAMAGED: &str = "WORKERD_BACKUP_DAMAGED";

pub(crate) struct RestoredData {
    pub bytes: u64,
    /// For how long no process of the app could have the data.
    pub away: Duration,
    /// The name of the data that the app had, which can be restored too.
    pub replaced: Option<String>,
}

pub(crate) struct RemovedData {
    pub bytes: u64,
    pub backups: usize,
}

fn no_data() -> CoreError {
    CoreError::new("NOT_FOUND", "this app has no data")
}

/// A failure whose reason is only for the log.
fn unavailable(name: &str, operation: &str, reason: &dyn std::fmt::Display) -> CoreError {
    let reason = reason.to_string();
    tracing::warn!(
        worker = name,
        operation,
        ?reason,
        "an operation on the data of an app failed"
    );
    CoreError::new(
        DATA_UNAVAILABLE,
        "the operation on the data of the app failed; the log of EdgeR has the reason",
    )
}

fn isolation(name: &str, operation: &str, err: &IsolationError) -> CoreError {
    if err.code == WORKERD_DATA_BUSY {
        CoreError::new(&err.code, &err.message)
    } else {
        unavailable(name, operation, &err.message)
    }
}

impl DataFolders {
    fn begin(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, CoreError> {
        Arc::clone(&self.turn).try_lock_owned().map_err(|_| {
            CoreError::new(
                DATA_OPERATION_IN_PROGRESS,
                "another copy, restore or deletion of the data of an app is in progress",
            )
        })
    }

    /// Copy the data of the app `name`, which goes on running. It ends early when
    /// this EdgeR does not lead any more.
    pub(crate) async fn back_up(
        &self,
        runtime: Arc<WorkerdRuntime>,
        leadership: Leadership,
        name: &str,
    ) -> Result<DataCopy, CoreError> {
        let turn = self.begin()?;
        self.copy(turn, CopyKind::Asked, runtime, leadership, name)
            .await
    }

    async fn copy(
        &self,
        turn: tokio::sync::OwnedMutexGuard<()>,
        kind: CopyKind,
        runtime: Arc<WorkerdRuntime>,
        leadership: Leadership,
        name: &str,
    ) -> Result<DataCopy, CoreError> {
        const OPERATION: &str = "backup";
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        let data = runtime
            .data_path(namespace.as_deref(), name)
            .ok_or_else(no_data)?;
        let key = data.file_name().ok_or_else(no_data)?;
        let copies = Copies::of(&self.state_root, key).keeping_scheduled(self.scheduled);
        let app = name.to_owned();
        let handle = tokio::runtime::Handle::current();
        let copied = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            let still = || {
                handle
                    .block_on(runtime.still_data(namespace.as_deref(), &app))
                    .map_err(|err| match err.code.as_str() {
                        WORKERD_DATA_BUSY => CopyError::Busy,
                        _ => CopyError::Io(std::io::Error::other(err.message)),
                    })
            };
            copies.make(kind, &data, still, &|| !leadership.is_leader())
        });
        match copied.await {
            Ok(Ok(copy)) => copy.ok_or_else(no_data),
            Ok(Err(CopyError::NoSpace)) => Err(CoreError::new(
                BACKUP_NO_SPACE,
                "the volume has no room for a copy of the data of this app",
            )),
            Ok(Err(CopyError::Busy | CopyError::Stopped)) => Err(CoreError::new(
                WORKERD_DATA_BUSY,
                "the data of this app cannot be copied now; try again shortly",
            )),
            Ok(Err(err)) => Err(unavailable(name, OPERATION, &err)),
            Err(err) => Err(unavailable(name, OPERATION, &err)),
        }
    }

    /// (EDG-212) What can be restored of the app `name`, installed or not.
    pub(crate) async fn kept(
        &self,
        runtime: &WorkerdRuntime,
        name: &str,
    ) -> Result<Vec<Kept>, CoreError> {
        const OPERATION: &str = "list";
        let copies = Copies::of(&self.state_root, &runtime.data_key(name));
        match tokio::task::spawn_blocking(move || copies.kept()).await {
            Ok(Ok(kept)) => Ok(kept),
            Ok(Err(err)) => Err(unavailable(name, OPERATION, &err)),
            Err(err) => Err(unavailable(name, OPERATION, &err)),
        }
    }

    /// (EDG-221) The data of the app `name`, of every version of it, and where
    /// `version`, the one that answers, keeps them.
    pub(crate) async fn summary(
        &self,
        runtime: &WorkerdRuntime,
        name: &str,
        version: Option<WorkerRef>,
    ) -> Result<DataSummary, CoreError> {
        const OPERATION: &str = "show";
        let root = self.state_root.clone();
        let copies = Copies::of(&root, &runtime.data_key(name));
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        let app = name.to_owned();
        // The wait holds no thread, and a request that left gives its place.
        let look = Arc::clone(&self.look).lock_owned().await;
        let read = tokio::task::spawn_blocking(move || {
            let _until_the_end = look;
            let stores = match version.filter(|version| runs_on_workerd(&version.kind)) {
                None => Vec::new(),
                Some(version) => check_workerd_app(
                    &version.dir,
                    &version.kind,
                    &version.config,
                    WorkerdFiles::Present,
                )?
                .map(|app| app.stores())
                .unwrap_or_default(),
            };
            Ok::<_, IsolationError>(DataSummary {
                stores,
                bytes: workerd_data_bytes(&root, namespace.as_deref(), &app),
                last_copy: copies.last(),
            })
        });
        match read.await {
            Ok(Ok(summary)) => Ok(summary),
            Ok(Err(err)) => Err(unavailable(name, OPERATION, &err)),
            Err(err) => Err(unavailable(name, OPERATION, &err)),
        }
    }

    /// (EDG-212) Put `backup`, one of [`Self::kept`], in the place of the data of
    /// the app `name`. The app only waits for the exchange, after everything was
    /// copied and checked. What it had is kept.
    pub(crate) async fn restore(
        &self,
        runtime: Arc<WorkerdRuntime>,
        leadership: Leadership,
        name: &str,
        backup: &str,
    ) -> Result<RestoredData, CoreError> {
        const OPERATION: &str = "restore";
        let _turn = self.begin()?;
        let copies = Copies::of(&self.state_root, &runtime.data_key(name));
        let wanted = backup.to_owned();
        let made =
            tokio::task::spawn_blocking(move || copies.ready(&wanted, &|| !leadership.is_leader()));
        let ready = match made.await {
            Ok(Ok(Some(ready))) => ready,
            Ok(Ok(None)) => {
                return Err(CoreError::new(
                    "NOT_FOUND",
                    "this app has no copy with this name",
                ))
            }
            Ok(Err(CopyError::NoSpace)) => {
                return Err(CoreError::new(
                    BACKUP_NO_SPACE,
                    "the volume has no room to restore this copy",
                ))
            }
            Ok(Err(CopyError::Stopped | CopyError::Busy)) => {
                return Err(CoreError::new(
                    WORKERD_DATA_BUSY,
                    "this EdgeR is ending; nothing was restored",
                ))
            }
            Ok(Err(err @ CopyError::Unsound(..))) => {
                let _ = unavailable(name, OPERATION, &err);
                return Err(CoreError::new(
                    BACKUP_DAMAGED,
                    "this copy is damaged and was not restored; the log of EdgeR says where",
                ));
            }
            Ok(Err(err)) => return Err(unavailable(name, OPERATION, &err)),
            Err(err) => return Err(unavailable(name, OPERATION, &err)),
        };
        let bytes = ready.bytes;
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        let away = runtime
            .replace_data(namespace.as_deref(), name, ready.path().to_owned())
            .await
            .map_err(|err| isolation(name, OPERATION, &err))?;
        // The app has the copy now, whatever happens to the name of the other.
        let kept = tokio::task::spawn_blocking(move || ready.settle()).await;
        let replaced = kept
            .unwrap_or_else(|err| Err(std::io::Error::other(err)))
            .unwrap_or_else(|error| {
                tracing::warn!(
                    worker = name,
                    %error,
                    "the data that a restore replaced have no name yet; the next copy or the next start of EdgeR gives them one"
                );
                None
            });
        Ok(RestoredData {
            bytes,
            away,
            replaced,
        })
    }

    /// Delete the data of the app `name`, which no version may use.
    pub(crate) async fn remove(
        &self,
        runtime: &WorkerdRuntime,
        index: &ManifestIndex,
        name: &str,
    ) -> Result<RemovedData, CoreError> {
        const OPERATION: &str = "delete";
        let _turn = self.begin()?;
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        let unknown = AtomicBool::new(false);
        let unused = || match index.installation(name) {
            Installation::No => true,
            Installation::Installed => false,
            Installation::Unknown(directory, reason) => {
                tracing::warn!(
                    worker = name,
                    ?directory,
                    ?reason,
                    "the data of an app are not deleted: this directory may have a version of it and cannot be read; repair or remove it"
                );
                unknown.store(true, Ordering::Relaxed);
                false
            }
        };
        let removed = runtime
            .remove_data(namespace.as_deref(), name, unused)
            .await
            .map_err(|err| isolation(name, OPERATION, &err))?;
        match removed {
            DataRemoval::Removed(bytes) => Ok(RemovedData {
                bytes,
                backups: Copies::of(&self.state_root, &runtime.data_key(name))
                    .list()
                    .len(),
            }),
            DataRemoval::Nothing => Err(no_data()),
            DataRemoval::InUse if unknown.load(Ordering::Relaxed) => Err(CoreError::new(
                DATA_IN_USE,
                "a version of this app may be installed in a directory that cannot be read; the log of EdgeR says which one",
            )),
            DataRemoval::InUse => Err(CoreError::new(
                DATA_IN_USE,
                "a version of this app is installed; delete the app before its data",
            )),
        }
    }
}

/// Keeps one process of each app that has something to do without a visit: a
/// cron, a queue to consume, or a Durable Object, whose alarm may fire.
pub struct Keeper {
    index: ManifestIndex,
    leadership: Leadership,
    runtime: Arc<WorkerdRuntime>,
    factory: Arc<dyn IsolateFactory>,
    crons: bool,
    /// By the name of the app.
    apps: HashMap<String, App>,
}

/// The slot, the process, and how the start went.
type Started = (
    Box<dyn Isolate>,
    Option<KeptProcess>,
    Result<(), IsolationError>,
);

struct App {
    version: String,
    failures: Failures,
    state: State,
}

impl App {
    /// The version was changed or turned on again: what failed before says
    /// nothing about it, not even the start or the process that is still there.
    fn renew(&mut self) {
        self.failures = Failures::default();
        let runs = matches!(&self.state, State::Up { process, .. } if process.end().is_none());
        if !runs {
            self.state = State::Waiting(Instant::now());
        }
    }
}

/// The processes of an app that failed one after the other, and how long the
/// next one waits.
#[derive(Clone, Copy, Debug, Default)]
struct Failures {
    in_a_row: u32,
    /// One of them kept the CPU for itself, and not because of a visit.
    hung: bool,
}

impl Failures {
    fn wait(&mut self, first: Duration, longest: Duration) -> Duration {
        let wait = first * 2u32.saturating_pow(self.in_a_row.min(16));
        self.in_a_row += 1;
        wait.min(longest)
    }

    /// It ended, or did not start.
    fn next_wait(&mut self) -> Duration {
        self.wait(RETRY_MIN, RETRY_MAX)
    }

    /// It kept the CPU for up to `busy`. The app may do that again at each start,
    /// so the wait grows until it is [`HUNG_REST`] times as long. With `visited`,
    /// it may as well have been the work of a visit: nothing to look for.
    fn next_wait_after(&mut self, busy: Duration, visited: bool) -> Duration {
        self.hung |= !visited;
        self.wait(HUNG_RETRY_MIN, (busy * HUNG_REST).max(RETRY_MIN))
    }

    /// The process runs since `up`. One that hung may have to wait for the next
    /// time of its cron to do it again, so that is not forgotten soon.
    fn after_running(&mut self, up: Duration) {
        if up >= if self.hung { HUNG_STEADY } else { STEADY } {
            *self = Self::default();
        }
    }

    fn ask_every(&self) -> Duration {
        if self.hung {
            ASK_HUNG_EVERY
        } else {
            ASK_EVERY
        }
    }
}

enum State {
    /// Until then nothing is tried.
    Waiting(Instant),
    Starting(JoinHandle<Started>, Instant),
    Up {
        /// A slot of the process that no request uses.
        _slot: Box<dyn Isolate>,
        process: KeptProcess,
        since: Instant,
        asked: Instant,
    },
}

impl Keeper {
    pub fn new(
        index: ManifestIndex,
        leadership: Leadership,
        runtime: Arc<WorkerdRuntime>,
        factory: Arc<dyn IsolateFactory>,
        crons: bool,
    ) -> Self {
        Self {
            index,
            leadership,
            runtime,
            factory,
            crons,
            apps: HashMap::new(),
        }
    }

    pub async fn run(mut self) {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            self.look().await;
        }
    }

    async fn look(&mut self) {
        self.runtime.close_stale_data();
        // Before the index is read: what changed after that is seen next time.
        let renewed = self.runtime.take_renewals();
        let wanted: HashMap<_, _> = if self.leadership.is_leader() {
            let apps = self.index.workerd_apps_without_visits(self.crons);
            apps.into_iter()
                .map(|worker| (worker.name.clone(), worker))
                .collect()
        } else {
            HashMap::new()
        };
        self.apps.retain(|name, app| {
            wanted
                .get(name)
                .is_some_and(|worker| worker.version == app.version)
        });
        for (name, worker) in wanted {
            let mut app = self.apps.remove(&name).unwrap_or_else(|| App {
                version: worker.version.clone(),
                failures: Failures::default(),
                state: State::Waiting(Instant::now()),
            });
            if renewed.has(&name, &app.version) {
                app.renew();
            }
            app.state = self.next(&worker, app.state, &mut app.failures).await;
            self.apps.insert(name, app);
        }
    }

    async fn next(&self, worker: &WorkerRef, state: State, failures: &mut Failures) -> State {
        match state {
            State::Waiting(until) if Instant::now() < until => State::Waiting(until),
            State::Waiting(_) => self.start(worker),
            State::Starting(start, since) if !start.is_finished() => State::Starting(start, since),
            State::Starting(start, since) => {
                let error = match start.await {
                    Ok((slot, Some(process), Ok(()))) => {
                        let now = Instant::now();
                        return State::Up {
                            _slot: slot,
                            process,
                            since: now,
                            asked: now,
                        };
                    }
                    // Closed right after the start.
                    Ok((_, None, Ok(()))) => return State::Waiting(Instant::now()),
                    Ok((_, _, Err(error))) => error,
                    Err(error) => IsolationError::new("DEPLOY_INTERNAL", error.to_string()),
                };
                let others = [
                    WORKERD_DATA_BUSY,
                    WORKERD_DATA_OTHER_VERSION,
                    WORKERD_NOT_DELIVERED,
                ];
                if others.contains(&error.code.as_str()) {
                    return State::Waiting(Instant::now());
                }
                let took = since.elapsed();
                let wait = if took >= SLOW_START {
                    failures.next_wait_after(took, false)
                } else {
                    failures.next_wait()
                };
                tracing::warn!(
                    worker = %worker.name,
                    version = %worker.version,
                    code = %error.code,
                    error = ?error.message,
                    failures = failures.in_a_row,
                    retry_ms = wait.as_millis() as u64,
                    "an app with a cron, a queue or a Durable Object has no process; trying again later"
                );
                State::Waiting(Instant::now() + wait)
            }
            State::Up {
                _slot,
                process,
                since,
                mut asked,
            } => {
                let wait = match process.end() {
                    None => {
                        failures.after_running(since.elapsed());
                        // With a visit open, at the first look without one.
                        if asked.elapsed() >= failures.ask_every() && process.ask() {
                            asked = Instant::now();
                        }
                        return State::Up {
                            _slot,
                            process,
                            since,
                            asked,
                        };
                    }
                    // For the next one, which starts now.
                    Some(ProcessEnd::Closed) => return self.start(worker),
                    Some(ProcessEnd::Died) if since.elapsed() >= STEADY => Duration::ZERO,
                    Some(ProcessEnd::Died) => failures.next_wait(),
                    Some(ProcessEnd::Hung { silent, visited }) => {
                        let wait = failures.next_wait_after(silent, visited);
                        tracing::warn!(
                            worker = %worker.name,
                            version = %worker.version,
                            failures = failures.in_a_row,
                            retry_ms = wait.as_millis() as u64,
                            "an app that works without visits kept the CPU for itself; its next process waits"
                        );
                        wait
                    }
                };
                // A visit already started the next one: keep that.
                if self
                    .runtime
                    .running(&worker.name, &worker.version)
                    .is_some()
                {
                    return self.start(worker);
                }
                State::Waiting(Instant::now() + wait)
            }
        }
    }

    fn start(&self, worker: &WorkerRef) -> State {
        let mut slot = self.factory.create_isolate(worker);
        let mut config = worker.config.clone();
        config.worker_dir = Some(worker.dir.clone());
        let (runtime, worker) = (Arc::clone(&self.runtime), worker.clone());
        let start = tokio::spawn(async move {
            let started = slot.prepare(&config).await;
            let process = runtime.running(&worker.name, &worker.version);
            (slot, process, started)
        });
        State::Starting(start, Instant::now())
    }
}

/// This EdgeR does not lead any more: its processes leave the data now, and
/// the next leader can open them. Call it after the role changed.
pub async fn give_data_back(runtime: &WorkerdRuntime) {
    runtime.close_stale_data();
    if !runtime.data_given_back(GIVE_BACK_LIMIT).await {
        tracing::warn!("a process still has the data of its app; it ends with this EdgeR");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(waits: impl IntoIterator<Item = Duration>) -> Vec<u64> {
        waits.into_iter().map(|wait| wait.as_secs()).collect()
    }

    #[test]
    fn only_a_time_of_a_minute_or_more_turns_the_scheduled_copies_on() {
        for (value, seconds) in [("6h", 21_600), (" 30m ", 1_800), ("1m", 60), ("90", 90)] {
            assert_eq!(copy_every(value), Some(Duration::from_secs(seconds)));
        }
        for value in ["", " ", "0", "59s", "1d", "-1h", "0h", "daily"] {
            assert_eq!(copy_every(value), None, "{value}");
        }
    }

    #[test]
    fn a_number_of_copies_that_is_not_understood_keeps_the_default() {
        for (value, kept) in [("1", 1), (" 24 ", 24), ("1000", 1000)] {
            assert_eq!(copies_kept(value), kept);
        }
        for value in ["", " ", "0", "-1", "1001", "2.5", "all", "24h"] {
            assert_eq!(copies_kept(value), KEEP, "{value}");
        }
    }

    #[test]
    fn a_process_that_ends_again_and_again_waits_up_to_a_minute() {
        let mut failures = Failures::default();
        let waits = (0..9).map(|_| failures.next_wait());
        assert_eq!(seconds(waits), [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        failures.after_running(Duration::from_secs(59));
        assert_eq!(failures.next_wait(), RETRY_MAX);
        failures.after_running(Duration::from_secs(60));
        assert_eq!(failures.next_wait(), RETRY_MIN);
    }

    #[test]
    fn a_loop_that_comes_back_waits_twenty_times_as_long_as_it_ran() {
        let mut failures = Failures::default();
        assert_eq!(failures.ask_every(), ASK_EVERY);
        let busy = Duration::from_secs(6);
        let waits = (0..7).map(|_| {
            let wait = failures.next_wait_after(busy, false);
            // The next process, for as long as it runs before a cron comes back.
            failures.after_running(Duration::from_secs(120));
            wait
        });
        assert_eq!(seconds(waits), [10, 20, 40, 80, 120, 120, 120]);
        assert_eq!(failures.ask_every(), ASK_HUNG_EVERY);
        failures.after_running(HUNG_STEADY);
        assert_eq!(failures.ask_every(), ASK_EVERY);
        assert_eq!(failures.next_wait(), RETRY_MIN);
    }

    /// The wait is the same, because the loop may be in the app and not in the
    /// visit, but the process is not asked more often.
    #[test]
    fn a_kill_that_a_visit_asked_for_does_not_bring_more_questions() {
        let mut failures = Failures::default();
        let busy = Duration::from_secs(35);
        assert_eq!(failures.next_wait_after(busy, true), HUNG_RETRY_MIN);
        assert_eq!(failures.ask_every(), ASK_EVERY);
        assert_eq!(failures.next_wait_after(busy, false), HUNG_RETRY_MIN * 2);
        assert_eq!(failures.ask_every(), ASK_HUNG_EVERY);
        // Nor does it end the search for a loop that was already seen.
        failures.next_wait_after(busy, true);
        assert_eq!(failures.ask_every(), ASK_HUNG_EVERY);
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_cut_copy_left_goes_away_when_the_instance_leads() {
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join(".edger/workerd-backups");
        let left = [
            backups.join("a/.new-1/links"),
            backups.join("b/.new-2/copy"),
            root.path().join(".edger/workerd-removed/a"),
        ];
        let stays = backups.join("a/20261227T133038100Z/r2");
        for path in left.iter().chain([&stays]) {
            std::fs::create_dir_all(path).unwrap();
        }
        let there = || left.iter().filter(|path| path.exists()).count();
        let leadership = Leadership::default();
        leadership.set_role(LeadershipRole::Standby);
        let folders = DataFolders::new(root.path().to_owned());
        let clearing = tokio::spawn(folders.clone().clear_leftovers(leadership.clone()));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(there(), 3);
        // A copy of this instance is not a leftover.
        let turn = folders.begin().unwrap();
        leadership.set_role(LeadershipRole::Leader);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(there(), 3);
        drop(turn);
        clearing.await.unwrap();
        assert_eq!(there(), 0);
        assert!(stays.exists());
    }

    /// The next leader may be making a copy, which looks the same.
    #[tokio::test]
    async fn nothing_is_cleared_after_this_instance_gave_the_lock_back() {
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join(".edger/workerd-backups");
        for app in ["a", "b"] {
            let copy = backups.join(app).join(".new-1/copy");
            std::fs::create_dir_all(&copy).unwrap();
            for file in 0..20_000 {
                std::fs::write(copy.join(file.to_string()), "").unwrap();
            }
        }
        let left = || -> usize {
            ["a", "b"]
                .iter()
                .filter_map(|app| std::fs::read_dir(backups.join(app).join(".new-1/copy")).ok())
                .map(Iterator::count)
                .sum()
        };
        let folders = DataFolders::new(root.path().to_owned());

        // It stops leading while the clearing waits for its turn.
        let leadership = Leadership::default();
        let turn = folders.begin().unwrap();
        let clearing = tokio::spawn(folders.clone().clear_leftovers(leadership.clone()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        leadership.set_role(LeadershipRole::Stopping);
        drop(turn);
        clearing.await.unwrap();
        assert_eq!(left(), 40_000);

        // Between two apps it looks again.
        Copies::clear_unfinished(root.path(), &|| true).unwrap();
        assert_eq!(left(), 40_000);

        // In the middle of a folder, the lock waits for its end.
        let leadership = Leadership::default();
        let clearing = tokio::spawn(folders.clear_leftovers(leadership.clone()));
        while left() == 40_000 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        leadership.set_role(LeadershipRole::Stopping);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        assert!(leadership.changes_ended(Some(deadline)).await);
        let then = left();
        clearing.await.unwrap();
        assert_eq!(left(), then);
    }
}
