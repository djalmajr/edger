//! Thread-safe LRU wrapper for worker instance groups.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use lru::LruCache;
use tokio::sync::futures::Notified;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::instance::WorkerInstance;
use crate::metrics::{MetricsCollector, WorkerGroupIdentity};
use crate::state::{accepts_dispatch, WorkerState};
use crate::types::WorkerCacheKey;

/// (EDG-13) Identity and process capacity captured when a group is created,
/// from its first instance. An EMPTIED group keeps it: a floored
/// generation that lost its last instance stays admitted (the same
/// generation) for the min-processes replenishment, and the stats report it
/// (`totalProcesses 0`, its `maxProcesses`) instead of dropping it — which
/// is what hid the missing floor in production. Groups created without
/// instances (test fixtures) have no origin and are reported only while
/// they still have instances, as before.
#[derive(Clone, Debug)]
pub struct GroupOrigin {
    pub identity: WorkerGroupIdentity,
    pub max_processes: usize,
}

/// Outcome of `WorkerLru::insert_group`.
pub enum GroupInsertOutcome {
    /// The caller's group became the cached group for the key, optionally
    /// evicting the least-recently-used (key, group) pair.
    Inserted {
        evicted: Option<(WorkerCacheKey, Arc<WorkerGroup>)>,
    },
    /// A concurrent insert already owns the key: the cached (winning) group
    /// is returned and the caller must discard its own group. Replacing the
    /// winner would orphan its queue and max-process capacity for the same
    /// identity.
    Existing(Arc<WorkerGroup>),
}

pub enum ReservedSlot {
    Acquired {
        instance: Arc<WorkerInstance>,
        guard: tokio::sync::OwnedMutexGuard<()>,
    },
    Wait(Arc<WorkerInstance>),
    Unavailable,
}

pub enum QueueEnterResult {
    Accepted(WorkerQueueWaiter),
    Closed,
    Full,
}

pub struct WorkerGroup {
    closed: AtomicUsize,
    /// Set the moment the group is evicted from the LRU by capacity: the
    /// group must not admit new slots or instances (they would be orphaned
    /// outside the cache), and queued waiters wake up to re-resolve the
    /// identity against the current generation. Distinct from `closed`
    /// (recycle/shutdown), which is terminal for the queue and maps to
    /// `Recycled` or `Shutdown`; eviction is a retryable `Retired`.
    evicted: AtomicBool,
    /// (EDG-13) Creation-time identity and capacity (see [`GroupOrigin`]).
    origin: Option<GroupOrigin>,
    instances: Mutex<Vec<Arc<WorkerInstance>>>,
    next_index: AtomicUsize,
    queue_waiters: AtomicUsize,
    queue_notify: Notify,
}

impl WorkerGroup {
    pub fn new(instances: Vec<Arc<WorkerInstance>>) -> Self {
        // (EDG-13) capture the origin from the first instance when the
        // group is created with members (every pool-created group has at
        // least one placeholder); an empty fixture group keeps `None`.
        let origin = instances.first().map(|instance| GroupOrigin {
            identity: WorkerGroupIdentity::from_worker_ref(&instance.worker_ref),
            max_processes: instance.worker_ref.config.max_processes,
        });
        Self {
            closed: AtomicUsize::new(0),
            evicted: AtomicBool::new(false),
            origin,
            instances: Mutex::new(instances),
            next_index: AtomicUsize::new(0),
            queue_waiters: AtomicUsize::new(0),
            queue_notify: Notify::new(),
        }
    }

    /// (EDG-13) The identity captured at creation: stable for the whole
    /// generation, including after the group is EMPTIED (no instance left
    /// to read it from). `None` for groups created without instances.
    pub fn origin(&self) -> Option<&GroupOrigin> {
        self.origin.as_ref()
    }

    /// Marks the group as evicted from the LRU by capacity and wakes queued
    /// waiters so they exit their retry loop and re-resolve the identity
    /// against the current generation. Must be called synchronously at
    /// eviction time (before any await): once set, the group admits no new
    /// slots or instances, so its instance set is fixed and the eviction
    /// drain sees every instance.
    ///
    /// The flag is stored UNDER the instances lock: `reserve_slot_with_min`
    /// and `ensure_min_processes` re-check it after acquiring the same lock,
    /// so a thread that passed the lock-free fast-path check before the mark
    /// cannot slip past it and create an instance after the mark/snapshot.
    pub fn mark_evicted(&self) {
        {
            let _instances = self.instances.lock().expect("worker group lock");
            self.evicted.store(true, Ordering::SeqCst);
        }
        self.queue_notify.notify_waiters();
    }

    pub fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::SeqCst)
    }

    pub fn instances_snapshot(&self) -> Vec<Arc<WorkerInstance>> {
        self.instances.lock().expect("worker group lock").clone()
    }

    pub fn len(&self) -> usize {
        self.instances.lock().expect("worker group lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn next_round_robin(&self, len: usize) -> usize {
        self.next_index.fetch_add(1, Ordering::Relaxed) % len.max(1)
    }

    pub fn queued_waiters(&self) -> usize {
        self.queue_waiters.load(Ordering::SeqCst)
    }

    pub fn notify_slot_released(&self) {
        self.queue_notify.notify_one();
    }

    pub fn close_queue(&self) {
        self.closed.store(1, Ordering::SeqCst);
        self.queue_notify.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) != 0
    }

    /// The next wake-up of the queue. Create it BEFORE looking at the state of
    /// the group and await it after: `notify_waiters` (close, eviction) keeps
    /// no permit and only reaches the futures that already exist (EDG-120).
    pub fn wait_for_slot_release(&self) -> Notified<'_> {
        self.queue_notify.notified()
    }

    pub fn try_enter_queue(
        self: &Arc<Self>,
        limit: usize,
        metrics: Arc<MetricsCollector>,
        worker_identity: WorkerGroupIdentity,
    ) -> QueueEnterResult {
        if self.is_closed() {
            return QueueEnterResult::Closed;
        }
        if limit == 0 {
            return QueueEnterResult::Full;
        }

        let mut queued = self.queue_waiters.load(Ordering::SeqCst);
        loop {
            if self.is_closed() {
                return QueueEnterResult::Closed;
            }
            if queued >= limit {
                return QueueEnterResult::Full;
            }
            match self.queue_waiters.compare_exchange(
                queued,
                queued + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    metrics.set_worker_queue_queued((queued + 1) as u64);
                    return QueueEnterResult::Accepted(WorkerQueueWaiter {
                        group: Arc::clone(self),
                        metrics,
                        started: Instant::now(),
                        active: true,
                        worker_identity,
                    });
                }
                Err(actual) => queued = actual,
            }
        }
    }

    pub fn remove_instance(&self, instance_id: Uuid) -> bool {
        let mut instances = self.instances.lock().expect("worker group lock");
        instances.retain(|instance| instance.id() != instance_id);
        instances.is_empty()
    }

    pub fn ensure_min_processes<F>(&self, target: usize, mut create: F) -> Vec<Arc<WorkerInstance>>
    where
        F: FnMut() -> Arc<WorkerInstance>,
    {
        let mut instances = self.instances.lock().expect("worker group lock");
        instances.retain(|instance| instance.state() != WorkerState::Terminated);

        // An evicted group must not grow: new instances would be orphaned
        // outside the cache. Prewarm of the identity applies to the current
        // generation instead.
        if !self.is_evicted() {
            while instances.len() < target {
                instances.push(create());
            }
        }

        instances.clone()
    }

    pub fn reserve_slot<F>(&self, max_processes: usize, create: F) -> ReservedSlot
    where
        F: FnMut() -> Arc<WorkerInstance>,
    {
        self.reserve_slot_with_min(max_processes, 0, create)
    }

    pub fn reserve_slot_with_min<F>(
        &self,
        max_processes: usize,
        min_processes: usize,
        mut create: F,
    ) -> ReservedSlot
    where
        F: FnMut() -> Arc<WorkerInstance>,
    {
        if self.is_closed() {
            return ReservedSlot::Unavailable;
        }
        // Fast path (lock-free): an evicted group admits no slots — creating
        // or reusing instances here would orphan processes outside the LRU.
        // The caller's retry re-resolves the identity against the current
        // (readmitted) group.
        if self.is_evicted() {
            return ReservedSlot::Unavailable;
        }

        let mut instances = self.instances.lock().expect("worker group lock");
        // Linearized re-check under the same lock `mark_evicted` takes: a
        // mark that lands between the fast path and this point is always
        // observed here, so no instance can be created after the mark.
        if self.is_evicted() {
            return ReservedSlot::Unavailable;
        }
        instances.retain(|instance| instance.state() != WorkerState::Terminated);

        if instances.is_empty() {
            let instance = create();
            let guard = instance
                .dispatch_lock()
                .try_lock_owned()
                .expect("new worker instance dispatch lock must be free");
            instances.push(Arc::clone(&instance));
            return ReservedSlot::Acquired { instance, guard };
        }

        if instances.len() < min_processes.min(max_processes.max(1)) {
            let instance = create();
            let guard = instance
                .dispatch_lock()
                .try_lock_owned()
                .expect("new worker instance dispatch lock must be free");
            instances.push(Arc::clone(&instance));
            return ReservedSlot::Acquired { instance, guard };
        }

        let len = instances.len();
        let offset = self.next_round_robin(len);
        let mut wait_candidate = None;
        let mut reclaim: Vec<Uuid> = Vec::new();

        for step in 0..len {
            let instance = Arc::clone(&instances[(offset + step) % len]);
            match instance.dispatch_lock().try_lock_owned() {
                Ok(guard) => {
                    if instance.state() == WorkerState::Creating
                        || accepts_dispatch(instance.state())
                    {
                        return ReservedSlot::Acquired { instance, guard };
                    }
                    // Lock is free but the instance can neither accept dispatch
                    // nor is it starting up — it is wedged (e.g. stuck in
                    // `Terminating` after a termination task was cancelled
                    // mid-cleanup). It holds a slot yet can never serve nor be
                    // waited on, which would otherwise make this report
                    // `Unavailable` forever. Reclaim it so a fresh instance can
                    // take its slot below (defense in depth).
                    drop(guard);
                    reclaim.push(instance.id());
                }
                Err(_) => {
                    if wait_candidate.is_none() {
                        wait_candidate = Some(instance);
                    }
                }
            }
        }

        if !reclaim.is_empty() {
            instances.retain(|instance| !reclaim.contains(&instance.id()));
        }

        if instances.len() < max_processes.max(1) {
            let instance = create();
            let guard = instance
                .dispatch_lock()
                .try_lock_owned()
                .expect("new worker instance dispatch lock must be free");
            instances.push(Arc::clone(&instance));
            return ReservedSlot::Acquired { instance, guard };
        }

        wait_candidate
            .map(ReservedSlot::Wait)
            .unwrap_or(ReservedSlot::Unavailable)
    }
}

pub struct WorkerQueueWaiter {
    group: Arc<WorkerGroup>,
    metrics: Arc<MetricsCollector>,
    started: Instant,
    active: bool,
    worker_identity: WorkerGroupIdentity,
}

impl WorkerQueueWaiter {
    fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let queued = self.group.queue_waiters.fetch_sub(1, Ordering::SeqCst) - 1;
        self.metrics.set_worker_queue_queued(queued as u64);
        self.metrics
            .set_worker_group_queued(&self.worker_identity, queued as u64);
        self.metrics
            .record_worker_queue_wait(self.started.elapsed().as_millis() as u64);
    }
}

impl Drop for WorkerQueueWaiter {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct WorkerLru {
    inner: Mutex<LruCache<WorkerCacheKey, Arc<WorkerGroup>>>,
}

impl WorkerLru {
    pub fn new(max_size: usize) -> Self {
        let cap = NonZeroUsize::new(max_size.max(1)).unwrap();
        Self {
            inner: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn get_group(&self, key: &WorkerCacheKey) -> Option<Arc<WorkerGroup>> {
        let mut cache = self.inner.lock().expect("lru lock");
        cache.get(key).cloned()
    }

    /// Insert a group, returning the evicted (key, group) pair when the
    /// capacity bound pushes the least-recently-used entry out. The pool owns
    /// draining the evicted group's idle instances: their TTL timer tasks
    /// hold instance Arcs and would otherwise keep the processes alive
    /// outside the cache as orphaned copies.
    ///
    /// First insert wins: when a concurrent insert already owns the key, the
    /// cached group is returned unchanged (`Existing`) and the caller's group
    /// must be discarded, so concurrently readmitted requests for the same
    /// identity share one group (one queue, one max-process budget).
    pub fn insert_group(&self, key: WorkerCacheKey, group: Arc<WorkerGroup>) -> GroupInsertOutcome {
        let mut cache = self.inner.lock().expect("lru lock");
        if let Some(existing) = cache.get(&key) {
            return GroupInsertOutcome::Existing(Arc::clone(existing));
        }
        let evicted = if cache.len() >= cache.cap().get() {
            cache.peek_lru().map(|(k, g)| (k.clone(), Arc::clone(g)))
        } else {
            None
        };
        cache.put(key, group);
        GroupInsertOutcome::Inserted { evicted }
    }

    pub fn group_count(&self) -> usize {
        self.inner.lock().expect("lru lock").len()
    }

    pub fn len(&self) -> usize {
        self.values_snapshot().len()
    }

    pub fn is_empty(&self) -> bool {
        self.group_count() == 0
    }

    /// Remove one instance from the group holding `key`. When the removal
    /// EMPTIES the group, `keep_empty` decides whether the empty group stays
    /// admitted as the SAME generation or leaves the cache:
    ///
    /// * `true` — a floored generation (the caller verified
    ///   `min_processes > 0`, `ttl_ms > 0` and a non-shutting-down pool):
    ///   the empty group stays in the cache so the min-processes
    ///   replenishment (EDG-10) revalidates it (`Arc::ptr_eq`) and refills
    ///   it, and the next request serves the same generation through the
    ///   demand path (EDG-13);
    /// * `false` — no floor (`min_processes == 0` / `ttl_ms == 0`) or a
    ///   shutting-down pool: the group leaves the cache as before.
    ///
    /// The evicted/closed revalidation runs UNDER this lock, atomic with
    /// the removal: a close that lands after the caller's decision still
    /// pops the group here (and the close paths — `recycle_worker` /
    /// `shutdown` — remove the whole group anyway).
    pub fn remove_instance(&self, key: &WorkerCacheKey, instance_id: Uuid, keep_empty: bool) {
        let mut cache = self.inner.lock().expect("lru lock");
        let remove_group = cache
            .peek(key)
            .map(|group| group.remove_instance(instance_id))
            .unwrap_or(false);
        if remove_group {
            if keep_empty
                && cache
                    .peek(key)
                    .is_some_and(|group| !group.is_evicted() && !group.is_closed())
            {
                // (EDG-13) The emptied floored generation stays admitted:
                // `peek` only — the keep does not refresh LRU recency.
                return;
            }
            cache.pop(key);
        }
    }

    pub fn remove_worker_groups(
        &self,
        name: &str,
        version: Option<&str>,
    ) -> Vec<(WorkerCacheKey, Arc<WorkerGroup>)> {
        let mut cache = self.inner.lock().expect("lru lock");
        let keys = cache
            .iter()
            .filter(|(key, _)| {
                key.name == name && version.is_none_or(|version| key.version == version)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| cache.pop(&key).map(|group| (key, group)))
            .collect()
    }

    pub fn groups_snapshot(&self) -> Vec<Arc<WorkerGroup>> {
        self.inner
            .lock()
            .expect("lru lock")
            .iter()
            .map(|(_, group)| Arc::clone(group))
            .collect()
    }

    pub fn find_by_worker_id(&self, worker_id: Uuid) -> Option<Arc<WorkerInstance>> {
        let cache = self.inner.lock().expect("lru lock");
        cache
            .iter()
            .flat_map(|(_, group)| group.instances_snapshot())
            .find(|instance| instance.id() == worker_id)
    }

    pub fn values_snapshot(&self) -> Vec<Arc<WorkerInstance>> {
        self.inner
            .lock()
            .expect("lru lock")
            .iter()
            .flat_map(|(_, group)| group.instances_snapshot())
            .collect()
    }

    pub fn count_idle(&self) -> usize {
        self.values_snapshot()
            .iter()
            .filter(|instance| instance.state() == WorkerState::Idle)
            .count()
    }

    pub fn clear(&self) {
        self.inner.lock().expect("lru lock").clear();
    }
}
