//! Isolate factory injection — production code depends only on `edger-core` trait.

use edger_core::{Isolate, IsolationError, WorkerRef};

/// Creates isolate instances for new worker entries (injected by orchestrator or tests).
pub trait IsolateFactory: Send + Sync {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate>;

    /// (EDG-152) The pool closed the admission of a version (`None`: of every
    /// version of `name`), because of a recycle or because it left the cache. A
    /// backend whose isolates share something, such as a process, must not give
    /// it to an isolate created after this call. The ones created before finish
    /// with what they have. Called with the admission lock of the pool held: it
    /// must not block.
    fn retire(&self, _name: &str, _version: Option<&str>) {}

    /// (EDG-153) A version (`None`: every version of `name`) was recycled or
    /// turned on by someone, unlike one that only left the cache. A backend that
    /// makes an app wait because it failed forgets that. It must not block.
    fn renew(&self, _name: &str, _version: Option<&str>) {}

    /// (EDG-153) Whether a process of `worker_ref` could start now. The pool asks
    /// before it starts one that no request needs; a request always tries.
    fn may_start(&self, _worker_ref: &WorkerRef) -> bool {
        true
    }

    /// (EDG-152) Whether an isolate of `worker_ref` can take another request
    /// after it failed one with `err`. Without it the pool replaces the isolate.
    fn survives(&self, _worker_ref: &WorkerRef, _err: &IsolationError) -> bool {
        false
    }

    /// (EDG-152) Whether the isolates of `worker_ref` share one start, and so
    /// the failure of it: the circuit breaker then counts one failure, and not
    /// one per isolate that waited.
    fn shares_start(&self, _worker_ref: &WorkerRef) -> bool {
        false
    }
}
