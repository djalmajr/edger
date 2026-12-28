//! EDG-121 / EDG-120: what the pool answers to a visit whose version is recycled
//! before a process receives it, and how long that visit may wait.
//!
//! Mock isolates and, but for the last test, a paused clock.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{
    create_worker_ref, ExecutionKind, Isolate, IsolationError, SerializedRequest,
    SerializedResponse, WorkerConfig, WorkerManifest, WorkerRef, WorkerResponse,
};
use edger_worker::{IsolateFactory, PoolConfig, Visit, WorkerError, WorkerPool};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// Every start and every request waits for a permit.
#[derive(Clone)]
struct Lab {
    starting: Arc<AtomicUsize>,
    starts: Arc<Semaphore>,
    delivered: Arc<Mutex<Vec<String>>>,
    answers: Arc<Semaphore>,
    /// Message of the error of the next start.
    fail: Arc<Mutex<Option<&'static str>>>,
    /// Runs once, inside the next creation of an isolate.
    on_create: Arc<Mutex<Option<Hook>>>,
}

type Hook = Box<dyn FnOnce() + Send>;

struct Gated(Lab);

#[async_trait]
impl Isolate for Gated {
    async fn prepare(&mut self, _config: &WorkerConfig) -> Result<(), IsolationError> {
        self.0.starting.fetch_add(1, Ordering::SeqCst);
        self.0.starts.acquire().await.unwrap().forget();
        match self.0.fail.lock().unwrap().take() {
            Some(message) => Err(IsolationError::new("TEST_START_FAIL", message)),
            None => Ok(()),
        }
    }

    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.0.delivered.lock().unwrap().push(req.uri);
        self.0.answers.acquire().await.unwrap().forget();
        Ok(SerializedResponse {
            status: 200,
            headers: vec![],
            body: config.env.get("MODE").map(|mode| mode.clone().into()),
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
    fn create_isolate(&self, _worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        let hook = self.on_create.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Box::new(Gated(self.clone()))
    }
}

type Outcome = (Result<String, WorkerError>, Visit);

impl Lab {
    fn new(starts: usize, max_size: usize) -> (Self, WorkerPool) {
        let lab = Self {
            starting: Arc::default(),
            starts: Arc::new(Semaphore::new(starts)),
            delivered: Arc::default(),
            answers: Arc::new(Semaphore::new(0)),
            fail: Arc::default(),
            on_create: Arc::default(),
        };
        let config = PoolConfig {
            max_size,
            ephemeral_concurrency: 4,
            ephemeral_queue_limit: 8,
        };
        let pool = WorkerPool::with_factory(config, Arc::new(lab.clone()));
        (lab, pool)
    }

    fn delivered(&self) -> Vec<String> {
        self.delivered.lock().unwrap().clone()
    }
}

/// One process, a queue of 8 with 10 s of patience.
fn app(name: &str, version: &str, mode: &str) -> WorkerRef {
    let manifest = WorkerManifest {
        name: name.into(),
        version: Some(version.into()),
        ..Default::default()
    };
    let mut worker =
        create_worker_ref(PathBuf::from(format!("/apps/{name}@{version}")), manifest).unwrap();
    worker.kind = ExecutionKind::FetchHandler;
    worker.config.max_processes = 1;
    worker.config.ttl_ms = 600_000;
    worker.config.queue_limit = 8;
    worker.config.queue_timeout_ms = 10_000;
    worker.config.env.insert("MODE".into(), mode.into());
    worker
}

/// One attempt, with the state of the visit back.
fn attempt(
    pool: &WorkerPool,
    worker: &WorkerRef,
    uri: &str,
    mut visit: Visit,
) -> JoinHandle<Outcome> {
    let (pool, worker, uri) = (pool.clone(), worker.clone(), uri.to_string());
    tokio::spawn(async move {
        let request = SerializedRequest {
            method: "POST".into(),
            uri,
            headers: vec![],
            body: None,
            request_id: "visit".into(),
            base_href: None,
        };
        let result = pool
            .fetch_visit_stream(&worker, request, None, &mut visit)
            .await
            .map(|response| match response {
                WorkerResponse::Buffered(response) => {
                    String::from_utf8_lossy(&response.body.unwrap()).into_owned()
                }
                WorkerResponse::Streamed(_) => unreachable!("buffered isolate"),
            });
        (result, visit)
    })
}

fn recycle(pool: &WorkerPool, worker: &WorkerRef) -> JoinHandle<usize> {
    let (pool, worker) = (pool.clone(), worker.clone());
    tokio::spawn(async move {
        pool.recycle_worker(&worker.name, Some(&worker.version))
            .await
    })
}

/// A visit that never ends fails the test instead of holding it.
async fn ended(visit: JoinHandle<Outcome>) -> Outcome {
    tokio::time::timeout(Duration::from_secs(30), visit)
        .await
        .expect("the visit ends")
        .unwrap()
}

/// Runs the other tasks without moving the clock.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

fn is_recycled(outcome: &Outcome) -> bool {
    matches!(outcome.0, Err(WorkerError::Recycled))
}

#[tokio::test(start_paused = true)]
async fn a_recycle_sends_the_queue_back_and_keeps_the_delivered_request() {
    let (lab, pool) = Lab::new(1, 8);
    let old = app("shop", "1.0.0", "old");
    let holder = attempt(&pool, &old, "/holder", pool.visit());
    settle().await;
    let queued: Vec<_> = (0..8)
        .map(|n| attempt(&pool, &old, &format!("/queued-{n}"), pool.visit()))
        .collect();
    settle().await;
    assert_eq!(pool.get_metrics().worker_queue_queued, 8);

    let recycle = recycle(&pool, &old);
    for visit in queued {
        assert!(is_recycled(&ended(visit).await));
    }
    assert_eq!(pool.get_metrics().worker_queue_queued, 0);

    // The request that a process has stays with it, and runs once.
    lab.answers.add_permits(1);
    assert_eq!(ended(holder).await.0.unwrap(), "old");
    assert_eq!(recycle.await.unwrap(), 1);
    assert_eq!(lab.delivered(), ["/holder"]);
}

#[tokio::test(start_paused = true)]
async fn the_wait_has_one_limit_across_two_recycles() {
    let (_lab, pool) = Lab::new(3, 8);
    let worker = app("shop", "1.0.0", "x");
    let begin = tokio::time::Instant::now();
    let mut visit = pool.visit();
    for round in 0..2 {
        let _holder = attempt(&pool, &worker, "/holder", pool.visit());
        settle().await;
        let queued = attempt(&pool, &worker, "/queued", visit);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let _recycle = recycle(&pool, &worker);
        let outcome = ended(queued).await;
        assert!(is_recycled(&outcome), "round {round}");
        visit = outcome.1;
        assert!(pool.renew_visit(&mut visit));
    }
    let _holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let (result, _) = ended(attempt(&pool, &worker, "/queued", visit)).await;
    assert!(matches!(result, Err(WorkerError::WorkerQueueTimeout)));
    let waited = begin.elapsed();
    assert!(
        waited >= Duration::from_secs(10) && waited < Duration::from_millis(10_100),
        "{waited:?}"
    );
    assert_eq!(pool.get_metrics().worker_queue_queued, 0);
}

#[tokio::test(start_paused = true)]
async fn a_reference_older_than_the_recycle_creates_nothing() {
    for ttl_ms in [600_000, 0] {
        let (lab, pool) = Lab::new(9, 8);
        lab.answers.add_permits(9);
        let mut old = app("shop", "1.0.0", "old");
        old.config.ttl_ms = ttl_ms;
        let visit = pool.visit();
        // No group exists: the recycle has nothing to close.
        assert_eq!(pool.recycle_worker("shop", Some("1.0.0")).await, 0);

        let (result, mut visit) = ended(attempt(&pool, &old, "/", visit)).await;
        assert!(matches!(result, Err(WorkerError::Recycled)), "{ttl_ms}");
        assert!(pool.worker_group(&old).is_none());
        assert_eq!(lab.starting.load(Ordering::SeqCst), 0);

        // The new resolution brings the new configuration.
        assert!(pool.renew_visit(&mut visit));
        let mut new = app("shop", "1.0.0", "new");
        new.config.ttl_ms = ttl_ms;
        let (result, _) = ended(attempt(&pool, &new, "/", visit)).await;
        assert_eq!(result.unwrap(), "new");
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_recycled_version_sends_visits_back() {
    let (lab, pool) = Lab::new(9, 8);
    lab.answers.add_permits(9);
    let before = || pool.visit();
    let visits = [before(), before(), before(), before()];
    pool.recycle_worker("shop", Some("1.0.0")).await;
    pool.recycle_worker("@a/all", None).await;
    let apps = [
        (app("shop", "2.0.0", "x"), false),
        (app("@b/shop", "1.0.0", "x"), false),
        (app("@a/all", "3.0.0", "x"), true),
        (app("shop", "1.0.0", "x"), true),
    ];
    for ((worker, back), visit) in apps.into_iter().zip(visits) {
        let outcome = ended(attempt(&pool, &worker, "/", visit)).await;
        assert_eq!(
            is_recycled(&outcome),
            back,
            "{}@{}",
            worker.name,
            worker.version
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_recycle_during_the_start_sends_the_visit_back_whatever_the_start_gave() {
    for fail in [None, Some("files are gone")] {
        let (lab, pool) = Lab::new(0, 8);
        lab.answers.add_permits(9);
        let worker = app("shop", "1.0.0", "old");
        *lab.fail.lock().unwrap() = fail;
        let visit = attempt(&pool, &worker, "/", pool.visit());
        settle().await;
        assert_eq!(lab.starting.load(Ordering::SeqCst), 1);
        let recycle = recycle(&pool, &worker);
        settle().await;
        lab.starts.add_permits(1);
        assert!(is_recycled(&ended(visit).await), "{fail:?}");
        recycle.await.unwrap();
        assert!(lab.delivered().is_empty());
        assert!(pool.worker_group(&worker).is_none());
    }
}

/// Real threads: the recycle closes the group while the visit is creating its
/// own process in it, too late for the group to refuse and before the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_recycle_before_the_start_starts_nothing() {
    let (lab, pool) = Lab::new(9, 8);
    let mut worker = app("shop", "1.0.0", "old");
    worker.config.max_processes = 2;
    let holder = attempt(&pool, &worker, "/holder", pool.visit());
    while lab.delivered().is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let group = pool.worker_group(&worker).unwrap();
    let (runtime, closing) = (tokio::runtime::Handle::current(), pool.clone());
    *lab.on_create.lock().unwrap() = Some(Box::new(move || {
        // Another thread: a task spawned here would wait for this one.
        std::thread::spawn(move || runtime.block_on(closing.recycle_worker("shop", None)));
        let limit = std::time::Instant::now() + Duration::from_secs(5);
        while !group.is_closed() && std::time::Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(1));
        }
    }));
    let outcome = ended(attempt(&pool, &worker, "/late", pool.visit())).await;
    assert!(lab.on_create.lock().unwrap().is_none(), "the hook ran");
    assert!(is_recycled(&outcome));
    assert_eq!(lab.starting.load(Ordering::SeqCst), 1, "only the holder");
    lab.answers.add_permits(1);
    assert_eq!(ended(holder).await.0.unwrap(), "old");
}

#[tokio::test(start_paused = true)]
async fn a_visit_of_an_evicted_group_notices_the_recycle_too() {
    let (lab, pool) = Lab::new(9, 1);
    let old = app("shop", "1.0.0", "old");
    let holder = attempt(&pool, &old, "/holder", pool.visit());
    settle().await;
    let queued = attempt(&pool, &old, "/queued", pool.visit());
    settle().await;
    // Another app takes the only place of the cache, and the recycle, which
    // looks at the cache, does not find the group. The visit has not run yet.
    let other = pool.get_or_create(&app("other", "1.0.0", "x")).await;
    assert!(other.is_ok());
    assert_eq!(pool.recycle_worker("shop", Some("1.0.0")).await, 0);
    assert!(is_recycled(&ended(queued).await));
    assert!(pool.worker_group(&old).is_none());
    lab.answers.add_permits(1);
    assert_eq!(ended(holder).await.0.unwrap(), "old");
}

#[tokio::test(start_paused = true)]
async fn an_eviction_does_not_restart_the_wait() {
    let (_lab, pool) = Lab::new(9, 1);
    let worker = app("shop", "1.0.0", "x");
    let begin = tokio::time::Instant::now();
    let _first = attempt(&pool, &worker, "/first", pool.visit());
    settle().await;
    let queued = [
        attempt(&pool, &worker, "/a", pool.visit()),
        attempt(&pool, &worker, "/b", pool.visit()),
    ];
    tokio::time::sleep(Duration::from_secs(6)).await;
    // One of the two gets the process of the new group, the other one waits.
    pool.get_or_create(&app("other", "1.0.0", "x"))
        .await
        .unwrap();
    let [a, b] = queued;
    let (result, _) = tokio::select! { a = a => a.unwrap(), b = b => b.unwrap() };
    assert!(matches!(result, Err(WorkerError::WorkerQueueTimeout)));
    assert!(begin.elapsed() < Duration::from_millis(10_100));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_leaves_during_a_recycle_leaves_no_trace() {
    let (_lab, pool) = Lab::new(9, 8);
    let worker = app("shop", "1.0.0", "x");
    let _holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let queued = attempt(&pool, &worker, "/queued", pool.visit());
    settle().await;
    let group = pool.worker_group(&worker).unwrap();
    assert_eq!(group.queued_waiters(), 1);
    let _recycle = recycle(&pool, &worker);
    queued.abort();
    assert!(queued.await.unwrap_err().is_cancelled());
    settle().await;
    assert_eq!(group.queued_waiters(), 0);
    assert_eq!(pool.get_metrics().worker_queue_queued, 0);
}

#[tokio::test(start_paused = true)]
async fn a_pool_that_ends_answers_shutdown_even_after_a_recycle() {
    let (_lab, pool) = Lab::new(9, 8);
    let worker = app("shop", "1.0.0", "x");
    let _holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let queued = attempt(&pool, &worker, "/queued", pool.visit());
    settle().await;
    let _recycle = recycle(&pool, &worker);
    let stale = pool.visit();
    settle().await;
    pool.shutdown();
    let _ = ended(queued).await;
    let (result, _) = ended(attempt(&pool, &worker, "/new", stale)).await;
    assert!(matches!(result, Err(WorkerError::Shutdown)));

    // And the queue of a pool that ends, with no recycle at all.
    let (_lab, pool) = Lab::new(9, 8);
    let _holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let queued = attempt(&pool, &worker, "/queued", pool.visit());
    settle().await;
    pool.shutdown();
    let (result, _) = ended(queued).await;
    assert!(matches!(result, Err(WorkerError::Shutdown)), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn a_visit_has_a_limited_number_of_new_resolutions() {
    let (_lab, pool) = Lab::new(9, 8);
    let mut visit = pool.visit();
    let allowed = (0..1_000)
        .take_while(|_| pool.renew_visit(&mut visit))
        .count();
    assert_eq!(allowed, 32);
}

#[tokio::test(start_paused = true)]
async fn the_delivery_ends_the_wait_and_keeps_the_count_of_resolutions() {
    let (lab, pool) = Lab::new(9, 8);
    let worker = app("shop", "1.0.0", "x");
    let mut visit = pool.visit();
    while pool.renew_visit(&mut visit) {}
    let holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let first = attempt(&pool, &worker, "/first", visit);
    tokio::time::sleep(Duration::from_secs(4)).await;
    lab.answers.add_permits(1);
    ended(holder).await.0.unwrap();
    // The process runs the request far beyond the deadline of the queue.
    tokio::time::sleep(Duration::from_secs(60)).await;
    lab.answers.add_permits(1);
    let (result, visit) = ended(first).await;
    assert_eq!(result.unwrap(), "x");

    let _holder = attempt(&pool, &worker, "/holder", pool.visit());
    settle().await;
    let again = tokio::time::Instant::now();
    let (result, mut visit) = ended(attempt(&pool, &worker, "/again", visit)).await;
    assert!(matches!(result, Err(WorkerError::WorkerQueueTimeout)));
    let waited = again.elapsed();
    assert!(
        waited >= Duration::from_secs(10) && waited < Duration::from_millis(10_100),
        "{waited:?}"
    );
    assert!(!pool.renew_visit(&mut visit));
}

/// EDG-120. Real threads: the visit stops between its look at the slots and the
/// wait, and the close or the eviction happens in that window.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_close_between_the_look_at_the_slots_and_the_wait_is_not_lost() {
    for evict in [false, true] {
        let (lab, pool) = Lab::new(9, 1);
        let worker = app("shop", "1.0.0", "x");
        let _holder = attempt(&pool, &worker, "/holder", pool.visit());
        while lab.delivered().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let seam = pool.queue_wait_seam();
        seam.arm();
        let queued = attempt(&pool, &worker, "/queued", pool.visit());
        while !seam.is_paused() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let group = pool.worker_group(&worker).unwrap();
        if evict {
            pool.get_or_create(&app("other", "1.0.0", "x"))
                .await
                .unwrap();
            assert!(group.is_evicted());
        } else {
            let _recycle = recycle(&pool, &worker);
            while !group.is_closed() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        seam.release();
        // Far below the 10 s of the queue. The evicted visit starts a process
        // of the new group and waits for its answer; the other one comes back.
        let left = async {
            while group.queued_waiters() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = tokio::time::timeout(Duration::from_secs(3), left).await;
        assert!(
            in_time.is_ok(),
            "evict={evict}: the visit missed the wake-up"
        );
        assert!(!seam.timed_out());
        queued.abort();
    }
}

/// EDG-189: the recycle waits 5 s for the request that a process has, and then
/// closes the process. An answer that comes later still goes to its visitor.
#[tokio::test(start_paused = true)]
async fn an_answer_that_comes_after_the_recycle_gave_up_is_delivered() {
    for seconds in [4, 6, 60] {
        let (lab, pool) = Lab::new(9, 8);
        let old = app("shop", "1.0.0", "old");
        let slow = attempt(&pool, &old, "/slow", pool.visit());
        settle().await;
        let recycle = recycle(&pool, &old);
        settle().await;
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        lab.answers.add_permits(1);
        assert_eq!(ended(slow).await.0.unwrap(), "old", "{seconds} s");
        assert_eq!(recycle.await.unwrap(), 1);

        // The next visit starts another process.
        lab.answers.add_permits(1);
        let next = attempt(&pool, &app("shop", "1.0.0", "new"), "/next", pool.visit());
        assert_eq!(ended(next).await.0.unwrap(), "new", "{seconds} s");
        assert_eq!(lab.starting.load(Ordering::SeqCst), 2);
        assert_eq!(lab.delivered(), ["/slow", "/next"]);
    }
}
