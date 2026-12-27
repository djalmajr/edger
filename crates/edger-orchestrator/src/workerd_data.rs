//! The apps that keep data on workerd (EDG-153): which version may open them,
//! which apps need a process without any visit, and how much they take.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use edger_core::{Isolate, IsolationError, WorkerRef};
use edger_isolation::workerd::{
    has_workerd_data, workerd_data_sizes, DataAccess, DataOwner, WorkerdDataSize, WorkerdRuntime,
    WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION, WORKERD_NOT_DELIVERED,
};
use edger_worker::IsolateFactory;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::leadership::{Leadership, LeadershipRole};
use crate::manifest_index_stub::ManifestIndex;

/// How often the apps that need a process are looked at: how late one starts
/// again after it died, and how late a new default version starts by itself.
const TICK: Duration = Duration::from_millis(250);
/// The wait after a start that failed, doubled on each one in a row.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A process that ends before this counts as a start that failed.
const STEADY: Duration = Duration::from_secs(60);
const MEASURE_EVERY: Duration = Duration::from_secs(60);
/// How long this EdgeR waits for its processes to leave the data when it ends:
/// the 10 s of the visits, the 1 s of the process, and a margin.
const GIVE_BACK_LIMIT: Duration = Duration::from_secs(12);

/// Only the version that the route without a version serves, and only in the
/// EdgeR that leads. One on standby may know an older default version, so it
/// waits even when nobody has the data.
pub struct DefaultVersionOwner {
    index: ManifestIndex,
    leadership: Leadership,
}

impl DefaultVersionOwner {
    pub fn new(index: ManifestIndex, leadership: Leadership) -> Self {
        Self { index, leadership }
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
}

/// Where the data are and how large they were at the last look.
#[derive(Clone, Debug)]
pub struct DataFolders {
    state_root: PathBuf,
    sizes: Arc<Mutex<Vec<WorkerdDataSize>>>,
}

impl DataFolders {
    pub fn new(state_root: PathBuf) -> Self {
        Self {
            state_root,
            sizes: Arc::default(),
        }
    }

    pub fn has_data(&self, name: &str) -> bool {
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        has_workerd_data(&self.state_root, namespace.as_deref(), name)
    }

    pub fn sizes(&self) -> Vec<WorkerdDataSize> {
        self.sizes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Look at the folders now and then, away from the threads of the visits.
    pub async fn measure(self) {
        loop {
            let root = self.state_root.clone();
            match tokio::task::spawn_blocking(move || workerd_data_sizes(&root)).await {
                Ok(sizes) => {
                    *self.sizes.lock().unwrap_or_else(PoisonError::into_inner) = sizes;
                }
                Err(error) => tracing::warn!(%error, "the data of the apps were not measured"),
            }
            tokio::time::sleep(MEASURE_EVERY).await;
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

type Started = (Box<dyn Isolate>, Result<(), IsolationError>);

struct App {
    version: String,
    /// Starts in a row that did not last.
    failures: u32,
    state: State,
}

enum State {
    /// Until then nothing is tried.
    Waiting(Instant),
    Starting(JoinHandle<Started>),
    Up {
        /// A slot of the process that no request uses.
        _slot: Box<dyn Isolate>,
        process: String,
        since: Instant,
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
                failures: 0,
                state: State::Waiting(Instant::now()),
            });
            app.state = self.next(&worker, app.state, &mut app.failures).await;
            self.apps.insert(name, app);
        }
    }

    async fn next(&self, worker: &WorkerRef, state: State, failures: &mut u32) -> State {
        let running = || self.runtime.running(&worker.name, &worker.version);
        match state {
            State::Waiting(until) if Instant::now() < until => State::Waiting(until),
            State::Waiting(_) => self.start(worker),
            State::Starting(start) if !start.is_finished() => State::Starting(start),
            State::Starting(start) => {
                let error = match start.await {
                    Ok((slot, Ok(()))) => {
                        return match running() {
                            Some(process) => State::Up {
                                _slot: slot,
                                process,
                                since: Instant::now(),
                            },
                            // It ended, or was closed, right after the start.
                            None => again(failures),
                        };
                    }
                    Ok((_, Err(error))) => error,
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
                let state = again(failures);
                tracing::warn!(
                    worker = %worker.name,
                    version = %worker.version,
                    code = %error.code,
                    error = ?error.message,
                    failures = *failures,
                    "an app with a cron, a queue or a Durable Object has no process; trying again later"
                );
                state
            }
            State::Up {
                _slot,
                process,
                since,
            } => match running() {
                Some(now) if now == process => {
                    if since.elapsed() >= STEADY {
                        *failures = 0;
                    }
                    State::Up {
                        _slot,
                        process,
                        since,
                    }
                }
                // A visit already started the next one: keep that.
                Some(_) => self.start(worker),
                None if since.elapsed() >= STEADY => self.start(worker),
                None => again(failures),
            },
        }
    }

    fn start(&self, worker: &WorkerRef) -> State {
        let mut slot = self.factory.create_isolate(worker);
        let mut config = worker.config.clone();
        config.worker_dir = Some(worker.dir.clone());
        State::Starting(tokio::spawn(async move {
            let started = slot.prepare(&config).await;
            (slot, started)
        }))
    }
}

fn again(failures: &mut u32) -> State {
    let wait = RETRY_MIN * 2u32.saturating_pow((*failures).min(6));
    *failures += 1;
    State::Waiting(Instant::now() + wait.min(RETRY_MAX))
}

/// This EdgeR does not lead any more: its processes leave the data now, and
/// the next leader can open them. Call it after the role changed.
pub async fn give_data_back(runtime: &WorkerdRuntime) {
    runtime.close_stale_data();
    if !runtime.data_given_back(GIVE_BACK_LIMIT).await {
        tracing::warn!("a process still has the data of its app; it ends with this EdgeR");
    }
}
