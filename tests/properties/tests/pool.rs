//! The queue of the processes under any sequence of visits, starts that fail,
//! recycles, evictions, clients that leave and time that passes.
//!
//! The pool is the real one. The processes are not: each start and each answer
//! waits until the sequence lets it go. One thread and a paused clock, so a
//! sequence always runs in the same way.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{
    create_worker_ref, ExecutionKind, Isolate, IsolationError, SerializedRequest,
    SerializedResponse, WorkerConfig, WorkerManifest, WorkerRef, WorkerResponse,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerError, WorkerPool};
use tear_pbt::prelude::*;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const APPS: [&str; 2] = ["shop", "blog"];
const QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
enum Action {
    /// A visit to one of the apps, and the turns between the choice of the
    /// version that answers and the queue: the server reads the body there.
    Visit(usize, usize),
    /// The oldest process that is starting starts, or fails.
    Start,
    FailedStart,
    /// The oldest request that a process has gets its answer.
    Answer,
    /// New files, and the recycle that follows them.
    Replace(usize),
    /// The processes that the app keeps without visits.
    Prewarm(usize),
    /// The client of one of the visits leaves.
    Leave(usize),
    /// Time passes, in seconds.
    Wait(u64),
    /// The other tasks run a little, or until nothing is left to do.
    Turn(usize),
    Settle,
}

fn action() -> Gen<Action> {
    use Action::*;
    let app = || gens::usize_range(0..=1);
    gens::frequency([
        (
            8,
            gens::tuple((app(), gens::constant_from(vec![0, 0, 1, 3])))
                .map(|(app, turns)| Visit(app, turns)),
        ),
        (3, gens::constant(Start)),
        (1, gens::constant(FailedStart)),
        (3, gens::constant(Answer)),
        (3, app().map(Replace)),
        (1, app().map(Prewarm)),
        (1, gens::usize_range(0..=7).map(Leave)),
        (2, gens::constant_from(vec![1, 6, 11, 11]).map(Wait)),
        (4, gens::usize_range(1..=4).map(Turn)),
        (4, gens::constant(Settle)),
    ])
}

/// What happened to each visit, and what the processes are doing.
#[derive(Default)]
struct Seen {
    /// The revision of the files of the process that ran the request, per visit.
    ran: Vec<Vec<u64>>,
    /// The files that a recycle put in place, per app, and the visit that began
    /// to run on older ones.
    replaced: [u64; 2],
    ran_on_old_files: Option<usize>,
    /// The starts and the requests in progress, per app.
    busy: [usize; 2],
    fail_next_start: bool,
}

#[derive(Clone)]
struct Lab {
    seen: Arc<Mutex<Seen>>,
    starts: Arc<Semaphore>,
    answers: Arc<Semaphore>,
}

/// Counts a start or a request of an app while it lasts, also when it is dropped
/// halfway.
struct Busy(Arc<Mutex<Seen>>, usize);

impl Busy {
    fn new(seen: &Arc<Mutex<Seen>>, app: usize) -> Self {
        seen.lock().unwrap().busy[app] += 1;
        Self(seen.clone(), app)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.lock().unwrap().busy[self.1] -= 1;
    }
}

struct Process {
    app: usize,
    /// The revision of the files that it was created with, whatever the visit
    /// that it gets asks for.
    files: u64,
    lab: Lab,
}

#[async_trait]
impl Isolate for Process {
    async fn prepare(&mut self, _config: &WorkerConfig) -> Result<(), IsolationError> {
        let _busy = Busy::new(&self.lab.seen, self.app);
        self.lab.starts.acquire().await.unwrap().forget();
        if std::mem::take(&mut self.lab.seen.lock().unwrap().fail_next_start) {
            return Err(IsolationError::new(
                "TEST_START_FAIL",
                "the files are broken",
            ));
        }
        Ok(())
    }

    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let _busy = Busy::new(&self.lab.seen, self.app);
        let visit: usize = req.uri[1..].parse().unwrap();
        {
            let mut seen = self.lab.seen.lock().unwrap();
            seen.ran[visit].push(self.files);
            if self.files < seen.replaced[self.app] {
                seen.ran_on_old_files = Some(visit);
            }
        }
        self.lab.answers.acquire().await.unwrap().forget();
        Ok(SerializedResponse {
            status: 200,
            headers: vec![],
            body: Some(self.files.to_string().into()),
        })
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no static app here")
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

impl IsolateFactory for Lab {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        let app = APPS.iter().position(|name| *name == worker.name).unwrap();
        Box::new(Process {
            app,
            files: worker.config.env["REVISION"].parse().unwrap(),
            lab: self.clone(),
        })
    }
}

fn worker(app: usize, revision: u64) -> WorkerRef {
    let name = APPS[app];
    let manifest = WorkerManifest {
        name: name.into(),
        version: Some("1.0.0".into()),
        ..Default::default()
    };
    let directory = PathBuf::from(format!("/apps/{name}@1.0.0"));
    let mut worker = create_worker_ref(directory, manifest).unwrap();
    worker.kind = ExecutionKind::FetchHandler;
    worker.config.min_processes = 1;
    worker.config.max_processes = 1 + app;
    worker.config.ttl_ms = 600_000;
    worker.config.queue_limit = 4;
    worker.config.queue_timeout_ms = QUEUE_TIMEOUT.as_millis() as u64;
    worker
        .config
        .env
        .insert("REVISION".into(), revision.to_string());
    worker
}

/// How a visit ended, and how long it took.
type End = (Result<u64, WorkerError>, Duration);

struct Client {
    app: usize,
    task: Option<JoinHandle<End>>,
}

/// What the server does with a visit: when nothing ran it because of a recycle,
/// it looks for the app again and repeats it.
async fn visit(
    pool: WorkerPool,
    app: usize,
    reading: usize,
    files: Arc<Mutex<[u64; 2]>>,
    id: usize,
) -> End {
    let arrived = Instant::now();
    let mut visit = pool.visit();
    loop {
        let revision = files.lock().unwrap()[app];
        turns(reading).await;
        let request = SerializedRequest {
            method: "POST".into(),
            uri: format!("/{id}"),
            headers: vec![],
            body: None,
            request_id: "visit".into(),
            base_href: None,
        };
        let result = pool
            .fetch_visit_stream(&worker(app, revision), request, None, &mut visit)
            .await;
        if matches!(result, Err(WorkerError::Recycled)) && pool.renew_visit(&mut visit) {
            continue;
        }
        let result = result.map(|response| match response {
            WorkerResponse::Buffered(response) => String::from_utf8_lossy(&response.body.unwrap())
                .parse()
                .unwrap(),
            WorkerResponse::Streamed(_) => unreachable!("buffered process"),
        });
        return (result, arrived.elapsed());
    }
}

/// Runs the other tasks without moving the clock.
async fn turns(count: usize) {
    for _ in 0..count {
        tokio::task::yield_now().await;
    }
}

async fn settle() {
    turns(400).await;
}

/// An app whose visits wait has a process that starts or that runs a request:
/// otherwise nothing is going to wake them.
fn nobody_waits_for_nothing(seen: &Mutex<Seen>, clients: &[Client]) -> Result<(), String> {
    let seen = seen.lock().unwrap();
    for (app, name) in APPS.iter().enumerate() {
        let waiting = clients
            .iter()
            .filter(|client| client.app == app)
            .filter(|client| client.task.as_ref().is_some_and(|task| !task.is_finished()))
            .count();
        if waiting > 0 && seen.busy[app] == 0 {
            return Err(format!("{waiting} visits to {name} wait, and nothing runs"));
        }
    }
    Ok(())
}

async fn run(max_size: usize, actions: &[Action]) -> Result<Vec<&'static str>, String> {
    let lab = Lab {
        seen: Arc::default(),
        starts: Arc::new(Semaphore::new(0)),
        answers: Arc::new(Semaphore::new(0)),
    };
    let config = PoolConfig {
        max_size,
        ephemeral_concurrency: 4,
        ephemeral_queue_limit: 8,
    };
    let pool = WorkerPool::with_factory(config, Arc::new(lab.clone()));
    let files = Arc::new(Mutex::new([0_u64; 2]));
    let mut clients: Vec<Client> = Vec::new();

    for action in actions {
        match *action {
            Action::Visit(app, reading) => {
                let id = clients.len();
                lab.seen.lock().unwrap().ran.push(Vec::new());
                let task = tokio::spawn(visit(pool.clone(), app, reading, files.clone(), id));
                clients.push(Client {
                    app,
                    task: Some(task),
                });
            }
            Action::Start => lab.starts.add_permits(1),
            Action::FailedStart => {
                lab.seen.lock().unwrap().fail_next_start = true;
                lab.starts.add_permits(1);
            }
            Action::Answer => lab.answers.add_permits(1),
            Action::Replace(app) => {
                files.lock().unwrap()[app] += 1;
                let pool = pool.clone();
                let recycle =
                    tokio::spawn(
                        async move { pool.recycle_worker(APPS[app], Some("1.0.0")).await },
                    );
                // It closes the queue in its first turn, and then waits for the
                // requests that the processes have.
                turns(1).await;
                drop(recycle);
                lab.seen.lock().unwrap().replaced[app] += 1;
            }
            Action::Prewarm(app) => {
                let worker = worker(app, files.lock().unwrap()[app]);
                let pool = pool.clone();
                tokio::spawn(async move { pool.prewarm_worker(&worker).await.ok() });
            }
            Action::Leave(position) => {
                if let Some(client) = clients.get_mut(position) {
                    if let Some(task) = client.task.take() {
                        task.abort();
                    }
                }
            }
            Action::Wait(seconds) => {
                settle().await;
                tokio::time::advance(Duration::from_secs(seconds)).await;
                settle().await;
            }
            Action::Turn(count) => turns(count).await,
            Action::Settle => {
                settle().await;
                nobody_waits_for_nothing(&lab.seen, &clients)?;
            }
        }
    }

    // Everything may start and answer now, and no time passes: a visit that is
    // still there after this was forgotten.
    lab.starts.add_permits(1_000);
    lab.answers.add_permits(1_000);
    settle().await;
    if let Some(id) = lab.seen.lock().unwrap().ran_on_old_files {
        return Err(format!("visit {id} began to run on files already replaced"));
    }
    let mut labels = Vec::new();
    for (id, client) in clients.into_iter().enumerate() {
        let ran = lab.seen.lock().unwrap().ran[id].clone();
        if ran.len() > 1 {
            return Err(format!("visit {id} ran {} times", ran.len()));
        }
        let Some(task) = client.task else { continue };
        if !task.is_finished() {
            return Err(format!("visit {id} waits for ever"));
        }
        let (result, took) = task.await.map_err(|error| format!("visit {id}: {error}"))?;
        labels.push(match (&result, ran.first()) {
            (Ok(revision), Some(ran)) if revision == ran => "answered",
            (Err(WorkerError::Isolation(_)), None) => "the start failed",
            (Err(WorkerError::WorkerQueueFull), None) => "the queue was full",
            (Err(WorkerError::CircuitOpen { .. }), None) => "too many failed starts",
            (Err(WorkerError::WorkerQueueTimeout), None) if took >= QUEUE_TIMEOUT => {
                "waited too long"
            }
            _ => {
                return Err(format!(
                    "visit {id} ended with {result:?} after {took:?}, run: {ran:?}"
                ))
            }
        });
    }
    if pool.get_metrics().worker_queue_queued != 0 {
        return Err("the metrics still count somebody in the queue".into());
    }
    Ok(labels)
}

/// Whatever happens around it, a visit runs at most once, never begins on
/// files already replaced, and ends without waiting for nothing.
#[tear_pbt::test(runs = 1_000)]
fn a_visit_runs_once_on_the_current_files_and_always_ends() {
    let sequence = gens::tuple((gens::usize_range(1..=2), gens::vec(action(), 1..=30)));
    property(sequence, |cx, (max_size, actions)| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        match runtime.block_on(run(max_size, &actions)) {
            Ok(labels) => labels.iter().for_each(|label| cx.collect(label)),
            Err(wrong) => panic!("{wrong}"),
        }
    })
    .cover("answered", 30.0)
    .cover("waited too long", 1.0)
    .check();
}
