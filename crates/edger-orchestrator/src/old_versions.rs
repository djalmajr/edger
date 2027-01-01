//! Old versions leave by themselves (EDG-222).
//!
//! When another version starts to answer for an app, the versions that are off and
//! are not among the newest ones leave the disk. Which ones is said by
//! [`ManifestIndex::old_versions`] alone, and asked again with the index locked
//! when each of them leaves, because somebody may have put it back meanwhile.
//! Only the folder of the version leaves: never the data nor the secrets.
//!
//! [`ManifestIndex::old_versions`]: crate::manifest_index_stub::ManifestIndex::old_versions

use edger_core::{ApiKeyPrincipal, CoreError, WorkerRef};
use edger_isolation::workerd::workerd_tree_bytes;
use serde::Serialize;

use crate::admin_api::version_event_input;
use crate::deploy::delete_worker_and;
use crate::deployments::{actor_of, ActorKind, DeployAction, DeploymentRecord};
use crate::manifest_index_stub::{KeepRule, VERSION_KEPT};
use crate::observability::OperationalEventLevel;
use crate::pipeline::OrchestratorState;

/// How many of the newest versions of an app stay when nobody says.
pub const DEFAULT_KEEP: u32 = 5;
pub const KEEP_VARIABLE: &str = "EDGER_KEEP_VERSIONS";

/// What [`KEEP_VARIABLE`] says; zero keeps every version. A value that cannot be
/// read keeps them too: what was deleted does not come back.
pub fn keep_from(value: Option<&str>) -> u32 {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_KEEP;
    };
    value.parse().unwrap_or_else(|_| {
        tracing::warn!(
            var = KEEP_VARIABLE,
            value = %value,
            "invalid value (expected how many versions to keep, 0 for all); no old version is removed"
        );
        0
    })
}

/// Who made the change that these versions leave for.
#[derive(Clone, Debug)]
pub(crate) struct Author {
    kind: ActorKind,
    name: String,
    key_id: Option<i64>,
}

impl Author {
    pub(crate) fn new(principal: &ApiKeyPrincipal, session: bool) -> Self {
        let kind = actor_of(principal, session);
        Self {
            kind,
            name: principal.name.clone(),
            key_id: (kind == ActorKind::Key).then_some(principal.id as i64),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OldVersion {
    pub name: String,
    pub version: String,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct NotRemoved {
    pub name: String,
    pub version: String,
    pub code: String,
}

/// The space of each version on the disk.
pub(crate) async fn measure(workers: Vec<WorkerRef>) -> Result<Vec<OldVersion>, CoreError> {
    let measured = tokio::task::spawn_blocking(move || {
        let measured = workers.into_iter().map(|worker| OldVersion {
            bytes: workerd_tree_bytes(&worker.dir),
            name: worker.name,
            version: worker.version,
        });
        measured.collect()
    });
    measured.await.map_err(stopped)
}

fn stopped(error: tokio::task::JoinError) -> CoreError {
    CoreError::new(
        "DEPLOY_INTERNAL",
        format!("the removal of old versions did not complete: {error}"),
    )
}

/// The versions of `name` that leave in the background after `previous` gave its
/// place to another one, as the answer of that change tells them. Call it when the
/// change is done and has no mutation slot any more.
pub(crate) fn remove_after_a_change(
    state: &OrchestratorState,
    name: &str,
    previous: Option<&str>,
    author: Author,
) -> Vec<String> {
    let keep = state.server.keep_versions();
    // Without one that answered before, no version took the place of another.
    let Some(previous) = previous else {
        return Vec::new();
    };
    if state.index.public_default_version(name).as_deref() == Some(previous) {
        return Vec::new();
    }
    let rule = KeepRule {
        keep,
        previous: Some(previous.to_owned()),
    };
    let old = match state.index.old_versions(name, &rule) {
        Ok(old) => old,
        Err(error) => {
            tracing::warn!(worker = %name, error = %error, "the old versions of the app were not looked at");
            return Vec::new();
        }
    };
    let versions: Vec<String> = old.iter().map(|worker| worker.version.clone()).collect();
    if !old.is_empty() {
        let state = state.clone();
        crate::leadership::in_background(async move {
            remove(&state, old, &rule, &author).await;
        });
    }
    versions
}

/// Remove each one, if it is still old by `rule`. One that is not any more stays
/// and is in neither list; an error stops none of the others.
pub(crate) async fn remove(
    state: &OrchestratorState,
    old: Vec<WorkerRef>,
    rule: &KeepRule,
    author: &Author,
) -> (Vec<OldVersion>, Vec<NotRemoved>) {
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for worker in old {
        let (name, version) = (worker.name.clone(), worker.version.clone());
        // It is off, and a visit from before that may still be there.
        state.pool.recycle_worker(&name, Some(&version)).await;
        match remove_one(state, worker, rule).await {
            Ok(bytes) => {
                state.pool.recycle_worker(&name, Some(&version)).await;
                record(state, &name, &version, bytes, author).await;
                removed.push(OldVersion {
                    name,
                    version,
                    bytes,
                });
            }
            Err(error) if [VERSION_KEPT, "NOT_FOUND"].contains(&error.code.as_str()) => {}
            Err(error) => {
                tracing::warn!(worker = %name, version = %version, error = %error, "an old version was not removed");
                state
                    .server
                    .operational_events()
                    .record(version_event_input(
                        "worker.version_removed",
                        &name,
                        &version,
                        OperationalEventLevel::Warn,
                        "failed",
                        Some(error.code.clone()),
                        format!("an old version was not removed: {error}"),
                    ));
                failed.push(NotRemoved {
                    name,
                    version,
                    code: error.code,
                });
            }
        }
    }
    (removed, failed)
}

async fn remove_one(
    state: &OrchestratorState,
    worker: WorkerRef,
    rule: &KeepRule,
) -> Result<u64, CoreError> {
    let (index, rule) = (state.index.clone(), rule.clone());
    let errors = state.server.worker_errors();
    let change = crate::leadership::current_change();
    let task = tokio::task::spawn_blocking(move || {
        let _change = change;
        let bytes = workerd_tree_bytes(&worker.dir);
        let version = Some(worker.version.as_str());
        delete_worker_and(&index, &worker.name, version, Some(&rule), || {
            errors.forget(&worker.name, version);
        })?;
        Ok(bytes)
    });
    task.await.map_err(stopped)?
}

async fn record(state: &OrchestratorState, name: &str, version: &str, bytes: u64, author: &Author) {
    tracing::info!(worker = %name, version = %version, bytes, "an old version was removed");
    state
        .server
        .operational_events()
        .record(version_event_input(
            "worker.version_removed",
            name,
            version,
            OperationalEventLevel::Info,
            "completed",
            None,
            format!("old version removed: {bytes} bytes"),
        ));
    let Some(store) = state.server.deployments() else {
        return;
    };
    let default = state.index.public_default_version(name);
    let row = DeploymentRecord {
        app: name.to_owned(),
        version: Some(version.to_owned()),
        previous_default: default.clone(),
        default,
        action: DeployAction::Removed,
        actor_kind: author.kind,
        actor_name: author.name.clone(),
        actor_key_id: author.key_id,
        via: "cleanup".into(),
        note: None,
    };
    if let Err(failure) = store.record(row).await {
        tracing::warn!(
            app = %name,
            reason = failure.reason,
            "deployments history: the row was not written"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::manifest_loader::{load_manifests_from_dirs, persist_default_version};

    /// Between the look at the versions and the moment when one leaves, somebody may
    /// put it back in its place. Its files are out of theirs by then.
    #[test]
    fn a_version_that_is_back_in_use_stays_with_its_files() {
        let root = tempfile::tempdir().unwrap();
        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            let dir = root.path().join(format!("hello@{version}"));
            fs::create_dir_all(&dir).unwrap();
            let manifest = format!(
                "name: hello\nversion: {version}\nentrypoint: index.ts\nsecrets: [TOKEN]\nsecretVersions: {{ TOKEN: 3 }}\n"
            );
            fs::write(dir.join("manifest.yaml"), manifest).unwrap();
            fs::write(dir.join("index.ts"), "").unwrap();
            fs::write(
                dir.join(".edger-enabled"),
                format!("enabled={}", version == "3.0.0"),
            )
            .unwrap();
        }
        let load = || load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        let index = load();
        let rule = KeepRule {
            keep: 1,
            previous: None,
        };
        let old = index.old_versions("hello", &rule).unwrap();
        assert_eq!(old.len(), 2);
        let after = KeepRule {
            keep: 1,
            previous: Some("1.0.0".into()),
        };
        let old = index.old_versions("hello", &after).unwrap();
        assert_eq!(old.len(), 1, "the one before stays, also when it is off");
        assert_eq!(old[0].version, "2.0.0");

        persist_default_version(&index, "hello", "1.0.0").unwrap();
        let remove =
            |version: &str| delete_worker_and(&index, "hello", Some(version), Some(&rule), || {});
        assert_eq!(remove("1.0.0").unwrap_err().code, VERSION_KEPT);
        assert!(root.path().join("hello@1.0.0/index.ts").is_file());
        assert_eq!(
            index.resolve_worker("hello", None).unwrap().version,
            "1.0.0"
        );

        remove("2.0.0").unwrap();
        assert!(!root.path().join("hello@2.0.0").exists());
        // Only the ones that stay still ask for their version of the secret.
        let asked = index.asked_secret_versions("hello", "TOKEN").unwrap();
        assert_eq!(asked[&3], ["1.0.0", "3.0.0"]);
        assert_eq!(load().worker_refs().len(), 2);
    }

    #[test]
    fn a_value_that_cannot_be_read_removes_nothing() {
        assert_eq!(keep_from(None), 5);
        assert_eq!(keep_from(Some(" ")), 5);
        assert_eq!(keep_from(Some(" 12 ")), 12);
        for value in ["0", "-1", "five", "5.0"] {
            assert_eq!(keep_from(Some(value)), 0, "{value:?}");
        }
    }
}
