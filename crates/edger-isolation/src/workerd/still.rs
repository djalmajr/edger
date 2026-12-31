//! The data of an app while nobody writes them (EDG-163): for a moment, to copy
//! them with the app running, or for good, to delete them.
//!
//! No order of copying is right while an app writes: a file of R2 is deleted as
//! soon as another takes its place, so the index and the files have to be seen
//! at the same instant. What is on the disk at one instant is always complete,
//! because it is what a power cut would leave. So the process is stopped
//! (`SIGSTOP`) for as long as it takes to note what there is, and nobody else
//! may have the folder: whoever has the lock is that process.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use edger_core::IsolationError;
use tokio::time::Instant;

use super::data::{self, DataFolder, LockedFolder};
use super::process::{Stopped, WorkerdProcess};
use super::{WorkerdRuntime, WORKERD_SPAWN_FAILED};

/// Between two tries to have the data still.
const TRY_AGAIN: Duration = Duration::from_millis(20);
/// A process that ends has 10 s for its visits and 1 s for itself.
const STILL_LIMIT: Duration = Duration::from_secs(15);

/// Nobody writes the data of the app until this is dropped.
pub struct StillData {
    path: PathBuf,
    _how: Still,
}

enum Still {
    /// No process has them, and none can take them.
    Locked(#[allow(dead_code)] LockedFolder),
    /// The process that has them does not run.
    Stopped(#[allow(dead_code)] Stopped),
}

impl StillData {
    /// The folder of the app.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

/// While it lives, no process opens the data of the app.
struct Away<'a>(&'a WorkerdRuntime, String);

impl<'a> Away<'a> {
    fn keep(runtime: &'a WorkerdRuntime, name: &str) -> Self {
        runtime.replaced().insert(name.to_owned());
        Self(runtime, name.to_owned())
    }
}

impl Drop for Away<'_> {
    fn drop(&mut self) {
        self.0.replaced().remove(&self.1);
    }
}

/// How the deletion of the data of an app went.
#[derive(Debug, Eq, PartialEq)]
pub enum DataRemoval {
    /// It had none.
    Nothing,
    /// The app may use them.
    InUse,
    /// The bytes that they took on the disk.
    Removed(u64),
}

fn unusable(err: impl std::fmt::Display) -> IsolationError {
    IsolationError::new(
        WORKERD_SPAWN_FAILED,
        format!("the data folder of the app cannot be used: {err}"),
    )
}

impl WorkerdRuntime {
    /// Where the data of the app are, when it has any.
    pub fn data_path(&self, namespace: Option<&str>, name: &str) -> Option<PathBuf> {
        self.data.as_ref()?.existing(namespace, name)
    }

    /// The name of the folder of the app, which its copies have too.
    pub fn data_key(&self, name: &str) -> std::ffi::OsString {
        let (namespace, _) = edger_core::parse_namespaced_name(name);
        data::data_key(namespace.as_deref(), name).into()
    }

    async fn open_data(
        &self,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<Option<(PathBuf, DataFolder)>, IsolationError> {
        let Some(path) = self.data_path(namespace, name) else {
            return Ok(None);
        };
        let data = self.data.clone().ok_or_else(|| unusable("none"))?;
        let (namespace, name) = (namespace.map(str::to_owned), name.to_owned());
        tokio::task::spawn_blocking(move || data.open(namespace.as_deref(), &name))
            .await
            .map_err(unusable)?
            .map(|folder| Some((path, folder)))
            .map_err(unusable)
    }

    /// Stop the writes to the data of `name`, for a moment: a visit waits
    /// meanwhile, and a process that gives no answer in 5 s is killed. `None`
    /// when the app has no data.
    pub async fn still_data(
        &self,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<Option<StillData>, IsolationError> {
        let deadline = Instant::now() + STILL_LIMIT;
        while let Some((path, folder)) = self.open_data(namespace, name).await? {
            let how = match folder.try_lock().map_err(unusable)? {
                Some(locked) => Some(Still::Locked(locked)),
                None => self.stop_owner(name).await.map(Still::Stopped),
            };
            if let Some(how) = how {
                return Ok(Some(StillData { path, _how: how }));
            }
            // It starts, or ends, or applies migrations.
            if Instant::now() >= deadline {
                return Err(data::busy());
            }
            tokio::time::sleep(TRY_AGAIN).await;
        }
        Ok(None)
    }

    /// The process that has the lock of the data of `name`, stopped.
    async fn stop_owner(&self, name: &str) -> Option<Stopped> {
        for process in self.data_processes(name) {
            if let Some(stopped) = WorkerdProcess::freeze(process).await {
                return Some(stopped);
            }
        }
        None
    }

    fn data_processes(&self, name: &str) -> Vec<Arc<WorkerdProcess>> {
        let users = self.data_users.lock();
        let users = users.unwrap_or_else(std::sync::PoisonError::into_inner);
        let shared = users
            .iter()
            .filter(|(app, _, _)| app == name)
            .filter_map(|(_, _, shared)| shared.upgrade());
        shared
            .filter_map(|shared| shared.members().process.clone())
            .filter(|process| process.is_alive())
            .collect()
    }

    /// (EDG-212) Put the folder `ready`, which is on the disk already, in the place
    /// of the data of `name`, and the data that it had in the place of `ready`. An
    /// app without data gets them, and an empty folder is what leaves. The visits
    /// wait meanwhile, and the process that has the data ends as in a recycle.
    /// Says for how long no process could have them. An error may come after the
    /// exchange, when the disk fails: look at what is in `ready`.
    pub async fn replace_data(
        &self,
        namespace: Option<&str>,
        name: &str,
        ready: PathBuf,
    ) -> Result<Duration, IsolationError> {
        let data = self.data.clone().ok_or_else(|| unusable("none"))?;
        let _away = Away::keep(self, name);
        let since = Instant::now();
        loop {
            // Not one that waits for the data: it goes on when they are free again.
            self.close_data(|app, _, shared| app == name && shared.members().process.is_some());
            let (data, app) = (data.clone(), name.to_owned());
            let (namespace, ready) = (namespace.map(str::to_owned), ready.clone());
            let replaced = tokio::task::spawn_blocking(move || {
                let namespace = namespace.as_deref();
                match data.open(namespace, &app)?.try_lock()? {
                    // It is given back after the exchange.
                    Some(_locked) => data.exchange(namespace, &app, &ready).map(|()| true),
                    None => Ok(false),
                }
            });
            if replaced.await.map_err(unusable)?.map_err(unusable)? {
                self.renew(name, None);
                return Ok(since.elapsed());
            }
            if since.elapsed() >= STILL_LIMIT {
                return Err(data::busy());
            }
            tokio::time::sleep(TRY_AGAIN).await;
        }
    }

    /// Delete the data of `name`, for good. The lock comes first, then `unused`
    /// is asked, and then the folder leaves its place in one step: an app that is
    /// installed right after finds no data, never a part of them.
    pub async fn remove_data(
        &self,
        namespace: Option<&str>,
        name: &str,
        unused: impl Fn() -> bool,
    ) -> Result<DataRemoval, IsolationError> {
        let deadline = Instant::now() + STILL_LIMIT;
        while let Some((_, folder)) = self.open_data(namespace, name).await? {
            if !unused() {
                return Ok(DataRemoval::InUse);
            }
            let Some(locked) = folder.try_lock().map_err(unusable)? else {
                if Instant::now() >= deadline {
                    return Err(data::busy());
                }
                tokio::time::sleep(TRY_AGAIN).await;
                continue;
            };
            if !unused() {
                return Ok(DataRemoval::InUse);
            }
            let data = self.data.clone().ok_or_else(|| unusable("none"))?;
            let (namespace, name) = (namespace.map(str::to_owned), name.to_owned());
            let removed = tokio::task::spawn_blocking(move || {
                data.remove(namespace.as_deref(), &name, locked)
            });
            let bytes = removed.await.map_err(unusable)?.map_err(unusable)?;
            return Ok(DataRemoval::Removed(bytes));
        }
        Ok(DataRemoval::Nothing)
    }
}
