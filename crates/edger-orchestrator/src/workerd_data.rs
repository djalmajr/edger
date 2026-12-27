//! The apps that keep data on workerd (EDG-153): which version may open them,
//! which apps need a process without any visit, and how much they take.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use edger_core::{Isolate, IsolationError, WorkerRef};
use edger_isolation::workerd::{
    has_workerd_data, workerd_data_sizes, DataAccess, DataOwner, KeptProcess, ProcessEnd,
    WorkerdDataSize, WorkerdRuntime, WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION,
    WORKERD_NOT_DELIVERED,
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
}
