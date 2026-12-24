//! What one visit keeps between the resolution of its app and the delivery to a
//! process, across the recycles that happen in between (EDG-121).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tokio::time::Instant;

/// New resolutions one visit may ask for. Each one needs another recycle of the
/// same version, so this only bounds an app that is recycled without a pause.
const MAX_RETRIES: u32 = 32;

/// Created by `WorkerPool::visit` BEFORE the app is resolved, so a recycle that
/// lands after the resolution is always noticed.
#[derive(Debug)]
pub struct Visit {
    /// Moves only with a new resolution: a repeat with the same `WorkerRef`
    /// has to notice a recycle that happened while a process ran the request.
    pub(crate) epoch: u64,
    /// Set at the first entry in a queue, and one for every queue until the
    /// delivery to a process, which ends the wait.
    pub(crate) queue_deadline: Option<Instant>,
    /// Of the whole request: a delivery does not give them back.
    retries: u32,
}

impl Visit {
    pub(crate) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            queue_deadline: None,
            retries: 0,
        }
    }

    /// A process has the request. The time it runs is not a wait: a transport
    /// retry that finds the app busy waits with its own deadline.
    pub(crate) fn delivered(&mut self) {
        self.queue_deadline = None;
    }

    /// `false` when the visit used all its retries.
    pub(crate) fn renew(&mut self, epoch: u64) -> bool {
        if self.retries >= MAX_RETRIES {
            return false;
        }
        self.retries += 1;
        self.epoch = epoch;
        true
    }
}

#[derive(Debug, Default)]
struct NameRecycles {
    /// Last recycle of every version of the name at once.
    all: u64,
    versions: HashMap<String, u64>,
}

/// When each version was last recycled, in recycles of the pool. It answers
/// whether a `WorkerRef` resolved at some epoch may already be out of date.
#[derive(Debug, Default)]
pub(crate) struct RecycleLog {
    epoch: AtomicU64,
    names: Mutex<HashMap<String, NameRecycles>>,
}

impl RecycleLog {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn record(&self, name: &str, version: Option<&str>) {
        let mut names = self.names.lock().expect("recycle log lock");
        let epoch = self.epoch() + 1;
        let entry = names.entry(name.to_string()).or_default();
        match version {
            Some(version) => {
                entry.versions.insert(version.to_string(), epoch);
            }
            None => {
                entry.versions.clear();
                entry.all = epoch;
            }
        }
        self.epoch.store(epoch, Ordering::SeqCst);
    }

    pub(crate) fn recycled_since(&self, name: &str, version: &str, epoch: u64) -> bool {
        if self.epoch() == epoch {
            return false;
        }
        let names = self.names.lock().expect("recycle log lock");
        names.get(name).is_some_and(|entry| {
            entry.all > epoch || entry.versions.get(version).is_some_and(|at| *at > epoch)
        })
    }
}
