//! EDG-152: what the pool tells a backend whose isolates share a process: when
//! a version stops taking new isolates, and whether a failed one stays.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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
            "create app@1.0.0",
            "retire app@*",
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
