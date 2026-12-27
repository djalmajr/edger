//! EDG-152: what the pool tells a backend whose isolates share a process: when
//! a version stops taking new isolates, and whether a failed one stays. And how
//! the circuit breaker counts a start that many requests share.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{
    create_worker_ref, Isolate, IsolationError, SerializedRequest, SerializedResponse,
    WorkerConfig, WorkerManifest, WorkerRef,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerError, WorkerPool};

#[derive(Clone, Default)]
struct Backend {
    /// What the pool asked for, in order.
    calls: Arc<Mutex<Vec<String>>>,
    created: Arc<AtomicUsize>,
    /// What a process would need is with somebody else.
    taken: Arc<AtomicBool>,
}

struct Slot(usize);

#[async_trait]
impl Isolate for Slot {
    /// Answers its number, or fails with the code in the path.
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        match req.uri.trim_start_matches('/') {
            "" => Ok(SerializedResponse {
                status: 200,
                headers: vec![],
                body: Some(self.0.to_string().into()),
            }),
            code => Err(IsolationError::new(code, "asked for")),
        }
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

impl IsolateFactory for Backend {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        let call = format!("create {}@{}", worker.name, worker.version);
        self.calls.lock().unwrap().push(call);
        Box::new(Slot(self.created.fetch_add(1, Ordering::SeqCst)))
    }

    fn retire(&self, name: &str, version: Option<&str>) {
        let call = format!("retire {name}@{}", version.unwrap_or("*"));
        self.calls.lock().unwrap().push(call);
    }

    fn renew(&self, name: &str, version: Option<&str>) {
        let call = format!("renew {name}@{}", version.unwrap_or("*"));
        self.calls.lock().unwrap().push(call);
    }

    fn may_start(&self, _worker: &WorkerRef) -> bool {
        !self.taken.load(Ordering::SeqCst)
    }

    fn survives(&self, _worker: &WorkerRef, err: &IsolationError) -> bool {
        err.code == "KEEPS"
    }
}

fn worker(name: &str) -> WorkerRef {
    let manifest: WorkerManifest = serde_json::from_value(serde_json::json!({
        "name": name, "version": "1.0.0", "entrypoint": "index.js", "ttl": "5m",
    }))
    .unwrap();
    create_worker_ref(format!("/apps/{name}").into(), manifest).unwrap()
}

fn pool(backend: &Backend, max_size: usize) -> WorkerPool {
    let config = PoolConfig {
        max_size,
        ..PoolConfig::default()
    };
    WorkerPool::with_factory(config, Arc::new(backend.clone()))
}

/// The number of the isolate that answered, or the code of the error.
async fn ask(pool: &WorkerPool, worker: &WorkerRef, code: &str) -> Result<String, String> {
    let request = SerializedRequest {
        method: "GET".into(),
        uri: format!("/{code}"),
        headers: vec![],
        body: None,
        request_id: "r".into(),
        base_href: None,
    };
    match pool.fetch_worker(worker, request, None).await {
        Ok(response) => Ok(String::from_utf8(response.body.unwrap().to_vec()).unwrap()),
        Err(WorkerError::Isolation(err)) => Err(err.code),
        Err(err) => panic!("{err}"),
    }
}

#[tokio::test]
async fn a_recycle_closes_the_version_before_the_next_isolate_exists() {
    let backend = Backend::default();
    let pool = pool(&backend, 8);
    let worker = worker("app");
    assert_eq!(ask(&pool, &worker, "").await.unwrap(), "0");
    pool.recycle_worker("app", Some("1.0.0")).await;
    assert_eq!(ask(&pool, &worker, "").await.unwrap(), "1");
    pool.recycle_worker("app", None).await;
    assert_eq!(
        *backend.calls.lock().unwrap(),
        [
            "create app@1.0.0",
            "retire app@1.0.0",
            "renew app@1.0.0",
            "create app@1.0.0",
            "retire app@*",
            "renew app@*",
        ]
    );
}

#[tokio::test]
async fn a_version_that_leaves_the_cache_is_closed_too() {
    let backend = Backend::default();
    let pool = pool(&backend, 1);
    ask(&pool, &worker("first"), "").await.unwrap();
    ask(&pool, &worker("second"), "").await.unwrap();
    let calls = backend.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&"retire first@1.0.0".to_owned()),
        "{calls:?}"
    );
    assert!(!calls.contains(&"retire second@1.0.0".to_owned()));
    // Nobody changed it.
    assert!(!calls.iter().any(|call| call.starts_with("renew")));
}

#[tokio::test]
async fn an_isolate_stays_only_after_an_error_that_it_survives() {
    let backend = Backend::default();
    let pool = pool(&backend, 8);
    let worker = worker("app");
    assert_eq!(ask(&pool, &worker, "").await.unwrap(), "0");
    for _ in 0..3 {
        assert_eq!(ask(&pool, &worker, "KEEPS").await.unwrap_err(), "KEEPS");
        assert_eq!(ask(&pool, &worker, "").await.unwrap(), "0");
    }
    assert_eq!(ask(&pool, &worker, "BREAKS").await.unwrap_err(), "BREAKS");
    assert_eq!(ask(&pool, &worker, "").await.unwrap(), "1");
}

/// A backend whose starts take `takes` and then fail, until `works` is set.
#[derive(Clone)]
struct Starts {
    shared: bool,
    takes: Duration,
    works: Arc<AtomicBool>,
    begun: Arc<AtomicUsize>,
    /// Of the failure.
    code: &'static str,
}

struct Starting(Starts);

#[async_trait]
impl Isolate for Starting {
    async fn prepare(&mut self, _config: &WorkerConfig) -> Result<(), IsolationError> {
        self.0.begun.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.0.takes).await;
        if self.0.works.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(IsolationError::new(self.0.code, "it never loads"))
    }

    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Slot(0).execute_fetch(req, config).await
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

impl IsolateFactory for Starts {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Starting(self.clone()))
    }

    fn shares_start(&self, _worker: &WorkerRef) -> bool {
        self.shared
    }
}

const COOLDOWN: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(1);

struct Breaker {
    starts: Starts,
    pool: WorkerPool,
}

impl Breaker {
    fn new(shared: bool, takes: Duration) -> Self {
        let starts = Starts {
            shared,
            takes,
            works: Arc::default(),
            begun: Arc::default(),
            code: "HANGS",
        };
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(starts.clone()));
        Self { starts, pool }
    }

    /// `visits` at once to `name`, one tick from now: what each one got.
    async fn round(&self, name: &str, visits: usize, code: &str) -> Vec<String> {
        // The paused clock would give the end of a start and the next one the
        // same instant.
        tokio::time::sleep(TICK).await;
        let mut app = worker(name);
        app.config.max_processes = visits;
        app.config.cooldown_ms = COOLDOWN.as_millis() as u64;
        let request = SerializedRequest {
            method: "GET".into(),
            uri: format!("/{code}"),
            headers: vec![],
            body: None,
            request_id: "r".into(),
            base_href: None,
        };
        let visits: Vec<_> = (0..visits)
            .map(|_| {
                let (pool, app, request) = (self.pool.clone(), app.clone(), request.clone());
                tokio::spawn(async move {
                    match pool.fetch_worker(&app, request, None).await {
                        Ok(_) => "ok".to_owned(),
                        Err(WorkerError::Isolation(err)) => err.code,
                        Err(WorkerError::CircuitOpen { .. }) => "open".to_owned(),
                        Err(err) => panic!("{err}"),
                    }
                })
            })
            .collect();
        let mut answers = Vec::new();
        for visit in visits {
            answers.push(visit.await.unwrap());
        }
        answers.dedup();
        answers
    }
}

#[tokio::test(start_paused = true)]
async fn a_shared_start_that_hangs_opens_the_breaker_at_the_third_failure() {
    // Shorter than the cooldown, exactly as long, and longer.
    for takes in [COOLDOWN / 3, COOLDOWN, COOLDOWN * 2] {
        let app = Breaker::new(true, takes);
        for round in 1..=3 {
            assert_eq!(
                app.round("app", 8, "").await,
                ["HANGS"],
                "{takes:?} {round}"
            );
        }
        let begun = app.starts.begun.load(Ordering::SeqCst);
        assert_eq!(app.round("app", 8, "").await, ["open"], "{takes:?}");
        assert_eq!(app.starts.begun.load(Ordering::SeqCst), begun);
        // Of this version, and not of the backend.
        assert_eq!(app.round("neighbor", 8, "").await, ["HANGS"]);
    }
}

#[tokio::test(start_paused = true)]
async fn failures_further_apart_than_a_cooldown_are_not_in_a_row() {
    for (apart, last) in [(COOLDOWN, "open"), (COOLDOWN + TICK, "HANGS")] {
        let app = Breaker::new(true, COOLDOWN);
        for _ in 0..2 {
            app.round("app", 8, "").await;
            tokio::time::sleep(apart - TICK).await;
        }
        assert_eq!(app.round("app", 8, "").await, ["HANGS"], "{apart:?}");
        // The third in a row opens it; otherwise the row is two long.
        assert_eq!(app.round("app", 8, "").await, [last], "{apart:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_good_start_ends_the_row() {
    // Short enough for the good start not to outlast the cooldown: the time
    // alone would end the row.
    let app = Breaker::new(true, COOLDOWN / 3);
    for _ in 0..2 {
        assert_eq!(app.round("app", 1, "").await, ["HANGS"]);
    }
    // It starts, and its isolate falls with the request.
    app.starts.works.store(true, Ordering::SeqCst);
    assert_eq!(app.round("app", 1, "BREAKS").await, ["BREAKS"]);
    app.starts.works.store(false, Ordering::SeqCst);
    for _ in 0..3 {
        assert_eq!(app.round("app", 1, "").await, ["HANGS"]);
    }
    assert_eq!(app.round("app", 1, "").await, ["open"]);
}

#[tokio::test(start_paused = true)]
async fn without_a_shared_start_the_window_is_still_the_one_of_the_first_failure() {
    let app = Breaker::new(false, COOLDOWN);
    for _ in 0..6 {
        assert_eq!(app.round("app", 1, "").await, ["HANGS"]);
    }
    let app = Breaker::new(false, COOLDOWN / 3);
    for _ in 0..3 {
        assert_eq!(app.round("app", 1, "").await, ["HANGS"]);
    }
    assert_eq!(app.round("app", 1, "").await, ["open"]);
    // Each isolate has its own start, and each failure counts.
    let app = Breaker::new(false, COOLDOWN);
    assert_eq!(app.round("app", 3, "").await, ["HANGS"]);
    assert_eq!(app.round("app", 3, "").await, ["open"]);
}

/// (EDG-153) The process was closed before it received the request.
#[tokio::test]
async fn a_request_that_no_process_received_is_resolved_again() {
    let backend = Backend::default();
    let pool = pool(&backend, 8);
    let app = worker("app");
    let request = SerializedRequest {
        method: "POST".into(),
        uri: "/WORKERD_NOT_DELIVERED".into(),
        headers: vec![],
        body: None,
        request_id: "r".into(),
        base_href: None,
    };
    for _ in 0..5 {
        let buffered = pool.fetch_worker(&app, request.clone(), None).await;
        assert!(matches!(buffered, Err(WorkerError::Recycled)));
        let streamed = pool.fetch_worker_stream(&app, request.clone(), None).await;
        assert!(matches!(streamed, Err(WorkerError::Recycled)));
    }
    // It is not a result of the app, and its slot was replaced.
    for group in pool.get_metrics().worker_groups {
        let counted = (
            group.request_total,
            group.requests_error_total,
            group.requests_cancelled_total,
        );
        assert_eq!(counted, (0, 0, 0));
    }
    assert_eq!(ask(&pool, &app, "").await.unwrap(), "10");
}

#[tokio::test]
async fn nothing_starts_ahead_of_a_visit_when_it_could_not_run() {
    let backend = Backend::default();
    let pool = pool(&backend, 8);
    let mut app = worker("app");
    app.config.min_processes = 2;
    app.config.max_processes = 2;
    backend.taken.store(true, Ordering::SeqCst);
    assert_eq!(pool.prewarm_worker(&app).await.unwrap(), 0);
    assert_eq!(backend.created.load(Ordering::SeqCst), 0);
    // A visit always tries: it may wait.
    ask(&pool, &app, "").await.unwrap();
    backend.taken.store(false, Ordering::SeqCst);
    assert!(pool.prewarm_worker(&app).await.unwrap() > 0);
}

/// Data that are with another process say nothing about the app.
#[tokio::test(start_paused = true)]
async fn data_that_are_taken_never_open_the_breaker() {
    for code in ["WORKERD_DATA_BUSY", "WORKERD_DATA_OTHER_VERSION"] {
        let mut app = Breaker::new(true, TICK);
        app.starts.code = code;
        app.pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(app.starts.clone()));
        for _ in 0..6 {
            assert_eq!(app.round("app", 4, "").await, [code]);
        }
    }
}
