//! EDG-119: a visit that arrives while the only process of an app is still
//! starting, in a prewarm or in a refill of the `minProcesses` floor, is
//! served when that turn ends, not at its queue deadline. No worker here
//! declares `warmup` (`tests/warmup.rs` covers that case).
//!
//! Mock isolates and a paused clock: a visit that is not woken fails with
//! `WorkerQueueTimeout` as soon as the clock has nothing else to do.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use edger_core::{
    create_worker_ref, ExecutionKind, Isolate, IsolationError, SerializedRequest,
    SerializedResponse, WorkerConfig, WorkerManifest, WorkerRef,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tokio::sync::Semaphore;

/// The start of every process waits for a permit; `fail` makes it fail.
#[derive(Clone)]
struct Starts {
    created: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
    permits: Arc<Semaphore>,
    fail: Arc<AtomicBool>,
}

struct SlowStart {
    id: usize,
    starts: Starts,
}

#[async_trait]
impl Isolate for SlowStart {
    async fn prepare(&mut self, _config: &WorkerConfig) -> Result<(), IsolationError> {
        self.starts.waiting.fetch_add(1, Ordering::SeqCst);
        self.starts.permits.acquire().await.unwrap().forget();
        if self.starts.fail.swap(false, Ordering::SeqCst) {
            return Err(IsolationError::new("TEST_START_FAIL", "test: no start"));
        }
        Ok(())
    }

    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: 200,
            headers: vec![],
            body: Some(format!("process-{}", self.id).into()),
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

    async fn terminate(&mut self) -> Result<(), IsolationError> {
        Ok(())
    }
}

impl IsolateFactory for Starts {
    fn create_isolate(&self, _worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(SlowStart {
            id: self.created.fetch_add(1, Ordering::SeqCst) + 1,
            starts: self.clone(),
        })
    }
}

struct Lab {
    starts: Starts,
    pool: WorkerPool,
    worker: WorkerRef,
}

impl Lab {
    /// One app with exactly one process.
    fn new(max_requests: u32) -> Self {
        tokio::time::pause();
        let starts = Starts {
            created: Arc::default(),
            waiting: Arc::default(),
            permits: Arc::new(Semaphore::new(0)),
            fail: Arc::default(),
        };
        let mut worker = create_worker_ref(
            PathBuf::from("/workers/slow"),
            WorkerManifest {
                name: "slow".into(),
                ..Default::default()
            },
        )
        .unwrap();
        worker.kind = ExecutionKind::FetchHandler;
        worker.config.min_processes = 1;
        worker.config.max_processes = 1;
        worker.config.ttl_ms = 600_000;
        worker.config.max_requests = max_requests;
        let pool = WorkerPool::with_factory(
            PoolConfig {
                max_size: 8,
                ephemeral_concurrency: 4,
                ephemeral_queue_limit: 8,
            },
            Arc::new(starts.clone()),
        );
        Self {
            starts,
            pool,
            worker,
        }
    }

    fn prewarm(&self) -> tokio::task::JoinHandle<Result<usize, edger_worker::WorkerError>> {
        let (pool, worker) = (self.pool.clone(), self.worker.clone());
        tokio::spawn(async move { pool.prewarm_worker(&worker).await })
    }

    fn visit(&self) -> tokio::task::JoinHandle<Result<String, edger_worker::WorkerError>> {
        let (pool, worker) = (self.pool.clone(), self.worker.clone());
        tokio::spawn(async move {
            let request = SerializedRequest {
                method: "GET".into(),
                uri: "/".into(),
                headers: vec![],
                body: None,
                request_id: "visit".into(),
                base_href: None,
            };
            let response = pool
                .fetch_worker(&worker, request, Some(ExecutionKind::FetchHandler))
                .await?;
            Ok(String::from_utf8_lossy(&response.body.unwrap()).into_owned())
        })
    }

    /// Runs the other tasks, without moving the clock, until `count`
    /// processes asked to start.
    async fn starting(&self, count: usize) {
        for _ in 0..10_000 {
            if self.starts.waiting.load(Ordering::SeqCst) >= count {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("process {count} never asked to start");
    }

    async fn settle(&self) {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn a_visit_during_the_prewarm_is_served_when_the_process_is_ready() {
    let lab = Lab::new(0);
    let prewarm = lab.prewarm();
    lab.starting(1).await;
    let visits = [lab.visit(), lab.visit(), lab.visit()];
    lab.settle().await;
    lab.starts.permits.add_permits(1);

    assert_eq!(prewarm.await.unwrap().unwrap(), 1);
    for visit in visits {
        assert_eq!(visit.await.unwrap().unwrap(), "process-1");
    }
}

#[tokio::test]
async fn a_visit_during_a_floor_refill_is_served_when_the_process_is_ready() {
    // The process ends after one request, and the floor starts another one.
    let lab = Lab::new(1);
    lab.starts.permits.add_permits(1);
    assert_eq!(lab.prewarm().await.unwrap().unwrap(), 1);
    assert_eq!(lab.visit().await.unwrap().unwrap(), "process-1");
    lab.starting(2).await;
    let visit = lab.visit();
    lab.settle().await;
    lab.starts.permits.add_permits(1);

    assert_eq!(visit.await.unwrap().unwrap(), "process-2");
}

#[tokio::test]
async fn a_visit_during_a_prewarm_that_fails_starts_its_own_process() {
    let lab = Lab::new(0);
    lab.starts.fail.store(true, Ordering::SeqCst);
    let prewarm = lab.prewarm();
    lab.starting(1).await;
    let visit = lab.visit();
    lab.settle().await;
    lab.starts.permits.add_permits(2);

    assert!(prewarm.await.unwrap().is_err());
    assert_eq!(visit.await.unwrap().unwrap(), "process-2");
}
