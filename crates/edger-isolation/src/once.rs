//! What is said once for each version of an app, for the life of the process, and not
//! once for each process that it starts.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

pub(crate) struct OncePerVersion(Mutex<BTreeSet<(String, String)>>);

impl OncePerVersion {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(BTreeSet::new()))
    }

    /// Whether nobody asked for this version before.
    pub(crate) fn first(&self, worker: &str, version: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((worker.to_string(), version.to_string()))
    }
}
