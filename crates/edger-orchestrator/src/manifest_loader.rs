//! Filesystem manifest discovery for worker directories (story 07.01).

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use edger_core::config::fullstack_config_from_manifest;
use edger_core::{AdminWorkerInfo, CoreError, WorkerManifest, WorkerOrigin, WorkerVisibility};
use serde::{Deserialize, Serialize};

use crate::deploy::{claim_worker_mutation_slot, clear_worker_staged, WorkerMutationSlot};
use crate::js_engine::JsEngine;
use crate::manifest_index_stub::{ManifestIndex, ManifestOwner, ReservedHosts};
use crate::routing_policy::{parse_routing_policy, RoutingPolicy, RoutingPolicyTable};

const ENTRYPOINT_CANDIDATES: [&str; 6] = [
    "index.html",
    "index.ts",
    "index.js",
    "index.mjs",
    "index.wasm",
    "index.wat",
];
const MANIFEST_CANDIDATES: [&str; 2] = ["manifest.yaml", "manifest.yml"];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackageJson {
    main: Option<String>,
    module: Option<String>,
    name: Option<String>,
    version: Option<String>,
}

/// Parse `RUNTIME_WORKER_DIRS` syntax (`:` separated) into paths.
pub fn parse_runtime_worker_dirs(raw: &str) -> Vec<PathBuf> {
    raw.split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Load all worker manifests from root directories or direct worker directories.
pub fn load_manifests_from_dirs(paths: &[PathBuf]) -> Result<ManifestIndex, CoreError> {
    load_manifests_from_roots(&[], None, paths)
}

pub fn load_manifests_from_roots(
    core_bundled_roots: &[PathBuf],
    core_overlay_root: Option<&PathBuf>,
    user_roots: &[PathBuf],
) -> Result<ManifestIndex, CoreError> {
    load_index(
        core_bundled_roots,
        core_overlay_root,
        user_roots,
        ReservedHosts::default(),
        JsEngine::default(),
        OnWorkerError::Fail,
    )
}

/// [`load_manifests_from_roots`] for the boot. A version that declares one of
/// the operator's reserved hosts is indexed without it (EDG-103). A worker
/// directory that cannot be loaded (invalid manifest, unreadable file or
/// marker, symbolic link that leaves the directory, `name` reserved for a core
/// app, `name@version` or host already taken) is left out with a `warn`, and
/// the others load. For a repeated `name@version`,
/// the directory an install of that version uses wins over one whose manifest
/// was edited later; otherwise the first in path order does. An unreadable
/// worker root and an invalid routing policy still fail: they are not the
/// failure of one app.
///
/// The hosts of an app left out have no owner until it loads again: another
/// app can take them meanwhile.
pub fn load_manifests_at_boot(
    core_bundled_roots: &[PathBuf],
    core_overlay_root: Option<&PathBuf>,
    user_roots: &[PathBuf],
    reserved_hosts: ReservedHosts,
) -> Result<ManifestIndex, CoreError> {
    load_manifests_at_boot_with_engine(
        core_bundled_roots,
        core_overlay_root,
        user_roots,
        reserved_hosts,
        JsEngine::default(),
    )
}

/// [`load_manifests_at_boot`] for an installation that runs its JS apps on
/// `engine`: a version that it cannot run is left out too (EDG-152).
pub fn load_manifests_at_boot_with_engine(
    core_bundled_roots: &[PathBuf],
    core_overlay_root: Option<&PathBuf>,
    user_roots: &[PathBuf],
    reserved_hosts: ReservedHosts,
    engine: JsEngine,
) -> Result<ManifestIndex, CoreError> {
    load_index(
        core_bundled_roots,
        core_overlay_root,
        user_roots,
        reserved_hosts,
        engine,
        OnWorkerError::LeaveOut { serving: None },
    )
}

/// (EDG-115) The whole index again, from the roots and the reserved hosts of
/// `serving`, for an instance that is about to lead: another one may have
/// changed anything since `serving` was loaded, including a version replaced in
/// place, which a rescan does not see. It follows the rules of
/// [`load_manifests_at_boot`] and writes nothing. An app that `serving` has and
/// that no longer loads stays as it is there, with a `warn`: it must not go
/// down because another instance left.
pub(crate) fn load_manifests_at_takeover(
    serving: &ManifestIndex,
) -> Result<ManifestIndex, CoreError> {
    let roots_of = |wanted: WorkerOrigin| {
        serving
            .all_roots()
            .into_iter()
            .filter(|(_, origin)| *origin == wanted)
            .map(|(root, _)| root)
            .collect::<Vec<_>>()
    };
    load_index(
        &roots_of(WorkerOrigin::CoreBundled),
        roots_of(WorkerOrigin::CoreOverlay).first(),
        &roots_of(WorkerOrigin::User),
        serving.reserved_hosts(),
        serving.js_engine(),
        OnWorkerError::LeaveOut {
            serving: Some(serving),
        },
    )
}

/// What a worker directory that cannot be loaded does to the others.
#[derive(Clone, Copy)]
enum OnWorkerError<'a> {
    Fail,
    /// Left out with a `warn`, or kept as `serving` has it.
    LeaveOut {
        serving: Option<&'a ManifestIndex>,
    },
}

fn load_index(
    core_bundled_roots: &[PathBuf],
    core_overlay_root: Option<&PathBuf>,
    user_roots: &[PathBuf],
    reserved_hosts: ReservedHosts,
    engine: JsEngine,
    on_worker_error: OnWorkerError<'_>,
) -> Result<ManifestIndex, CoreError> {
    let mut index = ManifestIndex::with_reserved_hosts(reserved_hosts).with_js_engine(engine);

    for (roots, origin) in [
        (core_bundled_roots, WorkerOrigin::CoreBundled),
        (
            core_overlay_root
                .filter(|root| root.exists())
                .map(std::slice::from_ref)
                .unwrap_or(&[]),
            WorkerOrigin::CoreOverlay,
        ),
        (user_roots, WorkerOrigin::User),
    ] {
        let scanned: Vec<_> = discover_worker_dirs(roots)?
            .into_iter()
            .map(|worker_dir| {
                let manifest = scan_checked_worker_dir(&worker_dir, origin, engine);
                (worker_dir, manifest)
            })
            .collect();
        let installed = match on_worker_error {
            OnWorkerError::Fail => HashMap::new(),
            OnWorkerError::LeaveOut { .. } => installed_versions(&scanned),
        };
        for (worker_dir, manifest) in scanned {
            let loaded = manifest.and_then(|manifest| match manifest {
                Some(manifest) => {
                    load_worker_dir(&mut index, &worker_dir, manifest, origin, &installed)
                }
                None => Ok(()),
            });
            match (loaded, on_worker_error) {
                (Ok(()), _) => {}
                (Err(error), OnWorkerError::Fail) => return Err(error),
                (Err(error), OnWorkerError::LeaveOut { serving }) => {
                    let kept = serving.is_some_and(|serving| index.adopt(serving, &worker_dir));
                    tracing::warn!(
                        dir = ?worker_dir,
                        code = %error.code,
                        error = ?error.message,
                        "{}",
                        if kept {
                            "worker directory cannot be read again; its app stays as this instance already serves it"
                        } else {
                            "worker directory left out of this boot; the other workers load"
                        }
                    );
                }
            }
        }
    }

    index.set_root_config(
        core_bundled_roots.to_vec(),
        core_overlay_root.cloned(),
        user_roots.to_vec(),
    );
    reload_persisted_default_versions(&index);
    reload_persisted_routing_policies(&index)?;
    Ok(index)
}

/// `(name, version)` of every directory named as an install names it
/// (`<name>` or `<name>@<version>`), with that directory.
fn installed_versions(
    scanned: &[(PathBuf, Result<Option<WorkerManifest>, CoreError>)],
) -> HashMap<(String, String), PathBuf> {
    let mut installed = HashMap::new();
    for (worker_dir, manifest) in scanned {
        let Ok(Some(manifest)) = manifest else {
            continue;
        };
        let Ok(worker) = edger_core::create_worker_ref(worker_dir.clone(), manifest.clone()) else {
            continue;
        };
        let base = crate::deploy::sanitize_dir_name(&worker.name);
        let found = dir_name(worker_dir);
        if found == base || found == format!("{base}@{}", worker.version) {
            installed
                .entry((worker.name, worker.version))
                .or_insert_with(|| worker_dir.clone());
        }
    }
    installed
}

/// Add one parsed worker directory to the index, unless `installed`
/// gives its `name@version` to another directory.
fn load_worker_dir(
    index: &mut ManifestIndex,
    worker_dir: &Path,
    manifest: WorkerManifest,
    origin: WorkerOrigin,
    installed: &HashMap<(String, String), PathBuf>,
) -> Result<(), CoreError> {
    if !installed.is_empty() {
        let worker = edger_core::create_worker_ref(worker_dir.to_path_buf(), manifest.clone())?;
        let identity = (worker.name, worker.version);
        if let Some(owner) = installed
            .get(&identity)
            .filter(|owner| *owner != worker_dir)
        {
            return Err(CoreError::new(
                "COLLISION",
                format!(
                    "duplicate worker {}@{}: it is installed in {}",
                    identity.0,
                    identity.1,
                    owner.display()
                ),
            ));
        }
    }
    if origin == WorkerOrigin::CoreOverlay {
        // D8: bundled e overlay com a mesma `name@version` não mais
        // derrubam o boot — o bundled vence e a entrada do overlay é
        // ignorada com um aviso no log.
        let worker = edger_core::create_worker_ref(worker_dir.to_path_buf(), manifest.clone())?;
        let already_bundled = index.admin_workers().into_iter().any(|existing| {
            existing.name == worker.name
                && existing.version == worker.version
                && existing.origin == WorkerOrigin::CoreBundled
        });
        if already_bundled {
            tracing::warn!(
                worker = %worker.name,
                version = %worker.version,
                dir = %worker_dir.display(),
                "overlay core worker has the same version as the bundled one; the bundled version wins"
            );
            return Ok(());
        }
    }
    let hosts = manifest.hosts.clone();
    let refused = edger_core::create_worker_ref(worker_dir.to_path_buf(), manifest.clone())?;
    index
        .insert_with_origin(worker_dir.to_path_buf(), manifest, origin)
        .map_err(|mut error| {
            if error.code == "COLLISION" {
                let taken = hosts.iter().find_map(|host| {
                    let owner = index.host_owner(host)?;
                    (owner != refused.name).then_some((host, owner))
                });
                if let Some((host, owner)) = taken {
                    error.message = format!(
                        "duplicate host route: {host} belongs to {owner}, refused to {}@{}",
                        refused.name, refused.version
                    );
                }
            }
            error
        })
}

const DEFAULT_VERSIONS_DIR: &str = ".edger-defaults";
const ROUTING_POLICIES_DIR: &str = ".edger-routing";

/// Serializa PUT/DELETE com a troca de tabela do rescan. O rescan pode ter
/// lido o disco antes do diff de workers; a releitura que vale é a que
/// acontece com este guard, senão um PUT no meio perde a política nova.
static ROUTING_POLICY_IO: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn routing_policy_io_guard() -> Result<MutexGuard<'static, ()>, CoreError> {
    ROUTING_POLICY_IO.lock().map_err(|_| {
        CoreError::new(
            "LOCK_ERROR",
            "routing policy lock poisoned; the allowlist was left unchanged",
        )
    })
}

#[cfg(test)]
thread_local! {
    static RESCAN_BEFORE_POLICY_RESTORE: std::cell::Cell<Option<fn(&ManifestIndex)>> =
        std::cell::Cell::new(None);
}

#[cfg(test)]
pub(crate) fn set_rescan_before_policy_restore_for_test(hook: fn(&ManifestIndex)) {
    RESCAN_BEFORE_POLICY_RESTORE.with(|cell| cell.set(Some(hook)));
}

#[cfg(test)]
pub(crate) fn run_rescan_before_policy_restore_for_test(index: &ManifestIndex) {
    if let Some(hook) = RESCAN_BEFORE_POLICY_RESTORE.with(|cell| cell.take()) {
        hook(index);
    }
}

#[cfg(test)]
thread_local! {
    static CLEAR_BEFORE_POLICY_REMOVE: std::cell::Cell<Option<fn(&ManifestIndex)>> =
        std::cell::Cell::new(None);
}

#[cfg(test)]
pub(crate) fn set_clear_before_remove_for_test(hook: fn(&ManifestIndex)) {
    CLEAR_BEFORE_POLICY_REMOVE.with(|cell| cell.set(Some(hook)));
}

#[cfg(test)]
fn run_clear_before_remove_for_test(index: &ManifestIndex) {
    if let Some(hook) = CLEAR_BEFORE_POLICY_REMOVE.with(|cell| cell.take()) {
        hook(index);
    }
}

#[cfg(test)]
fn run_persist_worker_enabled_before_apply_for_test(index: &ManifestIndex) {
    if let Some(hook) = index.take_persist_worker_enabled_before_apply_hook() {
        hook(index);
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDefaultVersion {
    name: String,
    version: String,
}

/// Result of a promote: the promoted version and (EDG-98) the version the
/// unversioned route resolved to right before it.
#[derive(Debug)]
pub(crate) struct PromotedVersion {
    pub(crate) info: AdminWorkerInfo,
    pub(crate) previous_default: Option<String>,
}

pub(crate) fn persist_default_version(
    index: &ManifestIndex,
    name: &str,
    version: &str,
) -> Result<PromotedVersion, CoreError> {
    let candidate = index.validate_promotion(name, version)?;
    let source = PathBuf::from(&candidate.source);
    // Segura o slot da versão (D36) durante a escrita do ponteiro e do
    // marcador `staged`: o export de estado não pode capturar o
    // `.edger-defaults/` e a versão no meio do promote. O install já entra
    // com o slot; este aqui cobre o promote HTTP/MCP que roda sozinho.
    let _slot = claim_worker_mutation_slot(
        source.parent().unwrap_or_else(|| Path::new("")),
        name,
        version,
    )?;
    let path = default_version_path(index, name, &source)?;
    let directory = path
        .parent()
        .ok_or_else(|| CoreError::new("DEPLOY_IO", "default version path has no parent"))?;
    fs::create_dir_all(directory).map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to create default version directory {}: {error}",
                directory.display()
            ),
        )
    })?;
    let temporary = directory.join(format!(
        ".{}-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default"),
        uuid::Uuid::new_v4()
    ));
    let mut file = fs::File::create(&temporary).map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to create default version temp file {}: {error}",
                temporary.display()
            ),
        )
    })?;
    serde_json::to_writer(
        &mut file,
        &PersistedDefaultVersion {
            name: name.to_string(),
            version: version.to_string(),
        },
    )
    .map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!("failed to encode default version pointer: {error}"),
        )
    })?;
    file.write_all(b"\n")
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            CoreError::new(
                "DEPLOY_IO",
                format!(
                    "failed to persist default version temp file {}: {error}",
                    temporary.display()
                ),
            )
        })?;
    fs::rename(&temporary, &path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to atomically publish default version {}: {error}",
                path.display()
            ),
        )
    })?;
    sync_directory(directory);
    clear_worker_staged(&source)?;
    let (info, previous_default) = index.promote_worker(name, version)?;
    Ok(PromotedVersion {
        info,
        previous_default,
    })
}

/// (EDG-98) After the public default version of `name` moved from `previous` to
/// `current`, turn off every other enabled version, durably (the same
/// `.edger-enabled` marker as the toggle). Returns the versions turned off,
/// sorted by semver; empty when the default did not change, when there was no
/// default before, for the cPanel (its mutual disable already covers it) and
/// when `current` is no longer the resolved default.
///
/// The slots of EVERY indexed version are held from the re-check of the
/// default to the in-memory apply, and are released on return: a promote of
/// an indexed version cannot interleave, and a change that took no slot is
/// caught by the re-plan under the write lock. The default pointer is never
/// touched. Any failure rolls the markers back and leaves memory unchanged.
/// Call it only after the caller released its own slot.
pub(crate) fn persist_version_retirement(
    index: &ManifestIndex,
    name: &str,
    current: &str,
    previous: Option<&str>,
) -> Result<Vec<edger_core::WorkerRef>, CoreError> {
    let Some(previous) = previous.filter(|previous| name != "cpanel" && *previous != current)
    else {
        return Ok(Vec::new());
    };
    // Nothing to decide for an operation that did not become the default (a
    // staged or older install, an internal draft): do not dispute the slots for it.
    if index.public_default_version(name).as_deref() != Some(current) {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    if let Some(hook) = index.take_retirement_before_claim_hook() {
        hook(index);
    }
    let _slots = claim_all_version_slots(index, name, None)?;
    let Some(plan) = index.plan_version_retirement(name, current, previous)? else {
        return Ok(Vec::new());
    };
    let mut written = Vec::new();
    let disk_result = write_enabled_changes(name, &plan.changes, &mut written);
    #[cfg(test)]
    run_persist_worker_enabled_before_apply_for_test(index);
    let result =
        disk_result.and_then(|()| index.apply_version_retirement(name, current, previous, &plan));
    if let Err(error) = result {
        roll_back_enabled_changes(name, &written);
        return Err(error);
    }
    Ok(plan.retired)
}

/// One mutation slot per indexed version of `name`, in stable order,
/// skipping the slot the caller already holds.
fn claim_all_version_slots(
    index: &ManifestIndex,
    name: &str,
    held_slot: Option<&crate::deploy::WorkerMutationSlot>,
) -> Result<Vec<crate::deploy::WorkerMutationSlot>, CoreError> {
    let versions = index.worker_version_dirs(name)?;
    let mut slots = Vec::with_capacity(versions.len());
    for (version, dir) in &versions {
        let root = dir
            .parent()
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
        if held_slot.is_some_and(|held| held.covers(root, name, version)) {
            continue;
        }
        slots.push(claim_worker_mutation_slot(root, name, version)?);
    }
    Ok(slots)
}

/// Publish the marker of each change in order; `written` keeps what was
/// published, for the rollback.
fn write_enabled_changes<'a>(
    name: &str,
    changes: &'a [crate::manifest_index_stub::WorkerEnabledChange],
    written: &mut Vec<&'a crate::manifest_index_stub::WorkerEnabledChange>,
) -> Result<(), CoreError> {
    for change in changes {
        if !change.dir.exists() {
            tracing::warn!(
                worker = %name,
                version = %change.version,
                "skipping enabled toggle persistence: the version directory is missing"
            );
            continue;
        }
        crate::deploy::write_enabled_marker(&change.dir, change.enabled)?;
        written.push(change);
    }
    Ok(())
}

/// Roll the markers back to exactly what was on disk before the operation
/// (reverse order).
fn roll_back_enabled_changes(
    name: &str,
    written: &[&crate::manifest_index_stub::WorkerEnabledChange],
) {
    for change in written.iter().rev() {
        let rollback = match change.prior {
            Some(prior) => crate::deploy::write_enabled_marker(&change.dir, prior),
            None => crate::deploy::remove_enabled_marker(&change.dir),
        };
        if let Err(rollback_error) = rollback {
            tracing::error!(
                worker = %name,
                version = %change.version,
                error = %rollback_error,
                "failed to roll back the enabled toggle marker"
            );
        }
    }
}

/// EDG-21: shared persistence for the enable/disable mutation (Admin API
/// and MCP both reach it through the admin route; the install path calls it
/// with the slot the transaction already holds). The operator's explicit
/// choice is written inside each affected version dir (next to the revision
/// marker) with the same durable pattern as the default-version pointer, and
/// the in-memory flag moves only after the disk half succeeded, so a
/// failure at ANY step — a later marker write, the pointer read or clear,
/// a raced re-plan, a failed apply — rolls the disk half back and leaves
/// memory unchanged; memory and disk never disagree. Disabling the version
/// the default pointer names (directly, or through the cPanel mutual
/// disable) also clears the persisted pointer; without it the boot restore
/// would re-enable the version the operator just switched off.
///
/// The mutation slot of EVERY indexed version of the worker is claimed
/// before the plan is taken (sorted order, skipping the slot the caller
/// already holds — the install transaction — and keeping the fail-fast
/// `DEPLOY_IN_PROGRESS`): a stale snapshot must never decide the claim set,
/// because a version the snapshot omitted is exactly the version a
/// concurrent operation can move between the snapshot and the writes. The
/// apply re-plans under the write lock and proceeds only when the fresh
/// plan still matches the one written to disk.
///
/// `held_slot` is the mutation slot the caller already holds for one of the
/// indexed versions (the install transaction); its claim is skipped so the
/// operation does not fail on a slot it already owns. A version dir that is
/// gone from disk (a fixture without a real dir, or a removal finishing in
/// parallel) cannot carry a marker: the toggle stays in memory only and is
/// logged at `warn`, while a real I/O failure on an existing dir fails the
/// operation. Production callers need the applied change set and use
/// [`persist_worker_enabled_with_changes`]; this shorthand serves the tests.
#[cfg(test)]
pub(crate) fn persist_worker_enabled(
    index: &ManifestIndex,
    name: &str,
    version: Option<&str>,
    enabled: bool,
    held_slot: Option<&crate::deploy::WorkerMutationSlot>,
) -> Result<AdminWorkerInfo, CoreError> {
    persist_worker_enabled_with_changes(
        index,
        name,
        crate::manifest_index_stub::Toggled::One(version),
        enabled,
        held_slot,
    )
    .map(|plan| plan.info)
}

/// Return the exact applied change set so process cleanup follows only a
/// successful persistence, including cPanel's mutual disable.
pub(crate) fn persist_worker_enabled_with_changes(
    index: &ManifestIndex,
    name: &str,
    toggled: crate::manifest_index_stub::Toggled<'_>,
    enabled: bool,
    held_slot: Option<&crate::deploy::WorkerMutationSlot>,
) -> Result<crate::manifest_index_stub::WorkerEnabledPlan, CoreError> {
    // One slot per indexed version, in stable order, BEFORE the plan: a
    // stale snapshot must never decide the claim set, the state export must
    // not capture a marker mid-write, and an install or delete of any
    // version of this worker must not interleave with the marker swap.
    let _slots = claim_all_version_slots(index, name, held_slot)?;
    // Snapshot for the disk half (read lock, released before the writes).
    let plan = index.plan_toggle(name, toggled, enabled)?;
    let mut ordered = plan.changes.clone();
    ordered.sort_by(|left, right| left.version.cmp(&right.version));
    let mut written: Vec<&crate::manifest_index_stub::WorkerEnabledChange> = Vec::new();
    // Disk half from that snapshot: the markers in sorted order, then the
    // persisted default pointer when the plan turns off the version it
    // names. Any failure rolls back what was already published; memory has
    // not moved yet.
    let mut cleared_pointer: Option<(PathBuf, Vec<u8>)> = None;
    let disk_result: Result<(), CoreError> = (|| {
        write_enabled_changes(name, &ordered, &mut written)?;
        if plan.removes_default {
            let path = default_version_path(index, &plan.name, &plan.target_dir)?;
            let previous = match fs::read(&path) {
                Ok(previous) => previous,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => {
                    return Err(CoreError::new(
                        "DEPLOY_IO",
                        format!(
                            "failed to read default version pointer {}: {error}",
                            path.display()
                        ),
                    ));
                }
            };
            // The pointer is deleted only when it still names a version
            // THIS operation turns off: a pointer a concurrent promote
            // published at a version the operation does not touch is left
            // alone (the re-read runs under the held slots, so a promote of
            // one of these versions could not have claimed between the
            // snapshot and the read).
            let still_targeted = serde_json::from_slice::<PersistedDefaultVersion>(&previous)
                .ok()
                .is_some_and(|pointer| {
                    pointer.name == plan.name
                        && plan
                            .changes
                            .iter()
                            .any(|change| !change.enabled && change.version == pointer.version)
                });
            if still_targeted {
                clear_persisted_default_version(index, &plan.name, &plan.target_dir)?;
                if !previous.is_empty() {
                    cleared_pointer = Some((path, previous));
                }
            }
        }
        Ok(())
    })();
    #[cfg(test)]
    run_persist_worker_enabled_before_apply_for_test(index);
    // In-memory half: the apply re-plans under the write lock and proceeds
    // only when the fresh plan still matches the one written to disk.
    let result = match disk_result {
        Ok(()) => index.apply_persisted_worker_enabled(name, toggled, enabled, &plan),
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        // Memory was not touched, so rolling the markers back and restoring
        // a cleared pointer brings full parity.
        roll_back_enabled_changes(name, &written);
        if let Some((path, previous)) = &cleared_pointer {
            restore_persisted_default_version(path, previous);
        }
        tracing::warn!(
            worker = %name,
            version = %plan.target_version,
            error = %error,
            "enable/disable rolled back: the persisted toggle was not applied"
        );
    }
    // `changes` stays the one of the snapshot: its `prior` is from before the
    // markers were written.
    result.map(|applied| crate::manifest_index_stub::WorkerEnabledPlan {
        changes: plan.changes,
        ..applied
    })
}

/// Best-effort rollback of a cleared default-version pointer: temp file,
/// atomic rename, directory sync. The failure only logs — the disk problem
/// that broke the operation is already reported to the caller.
fn restore_persisted_default_version(path: &Path, bytes: &[u8]) {
    let Some(directory) = path.parent() else {
        return;
    };
    let temporary = directory.join(format!(
        ".{}-{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default"),
        uuid::Uuid::new_v4()
    ));
    let outcome = (|| -> std::io::Result<()> {
        fs::write(&temporary, bytes)?;
        fs::rename(&temporary, path)
    })();
    match outcome {
        Ok(()) => sync_directory(directory),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            tracing::error!(
                path = %path.display(),
                error = %error,
                "failed to restore the cleared default version pointer after a failed enable/disable"
            );
        }
    }
}

pub(crate) fn clear_persisted_default_version(
    index: &ManifestIndex,
    name: &str,
    source: &Path,
) -> Result<(), CoreError> {
    let path = default_version_path(index, name, source)?;
    match fs::remove_file(&path) {
        Ok(()) => {
            if let Some(directory) = path.parent() {
                sync_directory(directory);
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to remove default version pointer {}: {error}",
                path.display()
            ),
        )),
    }
}

pub(crate) fn reload_persisted_default_versions(index: &ManifestIndex) {
    reload_persisted_default_versions_except(index, &HashSet::new());
}

/// Same, but a pointer to a `(name, version)` in `held` is not applied:
/// restoring a pointer enables the version it names.
pub(crate) fn reload_persisted_default_versions_except(
    index: &ManifestIndex,
    held: &HashSet<(String, String)>,
) {
    index.clear_default_versions();
    let mut directories = index
        .all_roots()
        .into_iter()
        .filter_map(|(root, _)| pointer_root_for_configured_root(&root))
        .map(|root| root.join(DEFAULT_VERSIONS_DIR))
        .collect::<Vec<_>>();
    directories.sort();
    directories.dedup();
    for directory in directories {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut paths = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let pointer = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<PersistedDefaultVersion>(&bytes).ok());
            let Some(pointer) = pointer else {
                tracing::warn!(
                    path = %path.display(),
                    "ignoring malformed persisted worker default version"
                );
                continue;
            };
            if path.file_name().and_then(|name| name.to_str())
                != Some(pointer_file_name(&pointer.name).as_str())
            {
                tracing::warn!(
                    path = %path.display(),
                    worker = %pointer.name,
                    "ignoring mismatched persisted worker default version filename"
                );
                continue;
            }
            if held.contains(&(pointer.name.clone(), pointer.version.clone())) {
                tracing::warn!(
                    worker = ?pointer.name,
                    version = ?pointer.version,
                    "persisted default version is out of service after a failed release; using semver fallback"
                );
                continue;
            }
            let valid_source = index.worker_refs().into_iter().any(|worker| {
                worker.name == pointer.name
                    && worker.version == pointer.version
                    && worker.config.visibility == WorkerVisibility::Public
                    && default_version_path(index, &worker.name, &worker.dir)
                        .ok()
                        .as_ref()
                        == Some(&path)
            });
            if !valid_source {
                tracing::warn!(
                    worker = %pointer.name,
                    version = %pointer.version,
                    "persisted default version is unavailable or non-public; using semver fallback"
                );
                continue;
            }
            if let Err(error) = index.restore_promoted_worker(&pointer.name, &pointer.version) {
                tracing::warn!(
                    worker = %pointer.name,
                    version = %pointer.version,
                    error = %error,
                    "failed to restore persisted worker default version; using semver fallback"
                );
            }
        }
    }
}

fn default_version_path(
    index: &ManifestIndex,
    name: &str,
    source: &Path,
) -> Result<PathBuf, CoreError> {
    Ok(operational_root_for_source(index, source)?
        .join(DEFAULT_VERSIONS_DIR)
        .join(pointer_file_name(name)))
}

fn operational_root_for_source(index: &ManifestIndex, source: &Path) -> Result<PathBuf, CoreError> {
    let roots = index.all_roots();
    let (root, origin) = match roots
        .iter()
        .filter(|(root, _)| source == root || source.starts_with(root))
        .max_by_key(|(root, _)| root.components().count())
        .cloned()
    {
        Some((root, origin)) => (Some(root), Some(origin)),
        None => (None, None),
    };
    // D17: a raiz bundled é somente leitura na imagem; o ponteiro de default
    // de uma versão que só existe no bundled vai para a raiz de overlay, que
    // é gravável.
    let root = match (root, origin) {
        (Some(bundled), Some(WorkerOrigin::CoreBundled)) => Some(
            roots
                .iter()
                .find(|(_, origin)| *origin == WorkerOrigin::CoreOverlay)
                .map(|(root, _)| root.clone())
                .unwrap_or(bundled),
        ),
        (root, _) => root,
    };
    root.and_then(|root| pointer_root_for_configured_root(&root))
        .or_else(|| source.parent().map(Path::to_path_buf))
        .ok_or_else(|| {
            CoreError::new(
                "DEPLOY_IO",
                format!("cannot locate worker root for {}", source.display()),
            )
        })
}

/// The directory whose `.edger` has the operational state of the installation,
/// for the first worker root.
pub fn operational_state_root(first_worker_root: &Path) -> Option<PathBuf> {
    pointer_root_for_configured_root(first_worker_root)
}

pub(crate) fn pointer_root_for_configured_root(root: &Path) -> Option<PathBuf> {
    if is_worker_dir(root) {
        root.parent().map(Path::to_path_buf)
    } else {
        Some(root.to_path_buf())
    }
}

fn pointer_file_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len() * 2 + 5);
    for byte in name.bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut encoded, "{byte:02x}");
    }
    encoded.push_str(".json");
    encoded
}

fn sync_directory(directory: &Path) {
    if let Ok(file) = fs::File::open(directory) {
        let _ = file.sync_all();
    }
}

/// Grava a política e só então troca o snapshot. `policy` precisa ter saído
/// de [`parse_routing_policy`]: este caminho confere os invariantes de novo,
/// mas não vê chaves JSON duplicadas que o serde já teria colapsado.
///
/// O slot de mutação de cada versão indexada do nome cobre a janela da
/// escrita: um deploy/delete daquelas versões recebe `DEPLOY_IN_PROGRESS`,
/// e um export de estado em curso recebe `STATE_EXPORT_IN_PROGRESS`. O slot
/// não cobre o diff de workers do rescan. PUT, DELETE e a troca de tabela
/// do rescan compartilham `ROUTING_POLICY_IO`: o rescan relê o disco com
/// esse guard imediatamente antes de aplicar, então um PUT no meio do diff
/// não é coberto por um snapshot antigo. Arquivo inválido não apaga a
/// allowlist. Um `.tmp` deixado por crash continua fora do filtro de export.
pub fn persist_routing_policy(
    index: &ManifestIndex,
    policy: &RoutingPolicy,
) -> Result<(), CoreError> {
    index.validate_routing_policy(policy)?;
    let _slots = claim_policy_slots(index, &policy.name, true)?;
    index.validate_routing_policy(policy)?;
    let _policy_io = routing_policy_io_guard()?;
    let directory = routing_policy_directory(index, &policy.name)?;
    let file_name = pointer_file_name(&policy.name);
    let path = directory.join(&file_name);
    let previous = read_policy_file(&path)?;
    let mut bytes = serde_json::to_vec(policy).map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!("failed to encode routing policy: {error}"),
        )
    })?;
    bytes.push(b'\n');
    publish_atomic(&directory, &file_name, &bytes)?;
    crate::version_dir::reached(crate::version_dir::Point::PolicyPublished);
    if let Err(error) = index.apply_routing_policy(policy.clone()) {
        if let Err(restore_error) = restore_policy_file(&directory, &file_name, previous.as_deref())
        {
            return Err(CoreError::new(
                "DEPLOY_IO",
                format!(
                    "routing policy update failed ({error}) and restoring the previous policy failed ({restore_error})"
                ),
            ));
        }
        return Err(error);
    }
    Ok(())
}

/// Apaga os arquivos da política e só então tira o snapshot da memória.
/// Ausência do arquivo é sucesso. Conferência de todo caminho antes da
/// primeira remoção; se uma raiz falha depois, os arquivos já removidos
/// voltam e a allowlist permanece. O mesmo slot da persistência cobre as
/// versões ainda indexadas.
pub fn clear_persisted_routing_policy(index: &ManifestIndex, name: &str) -> Result<(), CoreError> {
    let _slots = claim_policy_slots(index, name, false)?;
    let _policy_io = routing_policy_io_guard()?;
    let mut existing = Vec::new();
    for path in routing_policy_files(index, name)? {
        if let Some(bytes) = read_policy_file(&path)? {
            existing.push((path, bytes));
        }
    }
    let mut removed = Vec::new();
    for (path, bytes) in &existing {
        #[cfg(test)]
        run_clear_before_remove_for_test(index);
        // Revalida o diretorio imediatamente antes de remover: ele pode ter
        // virado symlink entre a leitura e a remocao. Falha aqui compensa
        // como falha de remocao: restaura o que ja saiu.
        if let Err(error) = ensure_policy_file_parent_not_symlink(path) {
            return Err(rollback_policy_deletes(&removed, error));
        }
        if let Err(error) = fs::remove_file(path) {
            return Err(rollback_policy_deletes(
                &removed,
                CoreError::new(
                    "DEPLOY_IO",
                    format!(
                        "failed to remove routing policy {}: {error}",
                        path.display()
                    ),
                ),
            ));
        }
        if let Some(directory) = path.parent() {
            sync_directory(directory);
        }
        removed.push((path.clone(), bytes.clone()));
    }
    if let Err(error) = index.clear_routing_policy(name) {
        return Err(rollback_policy_deletes(&removed, error));
    }
    Ok(())
}

fn rollback_policy_deletes(removed: &[(PathBuf, Vec<u8>)], error: CoreError) -> CoreError {
    for (path, bytes) in removed.iter().rev() {
        let (Some(directory), Some(file_name)) = (
            path.parent(),
            path.file_name().and_then(|name| name.to_str()),
        ) else {
            return CoreError::new(
                "DEPLOY_IO",
                format!(
                    "routing policy delete failed ({error}) and {} has no parent directory to restore",
                    path.display()
                ),
            );
        };
        if let Err(restore_error) = publish_atomic(directory, file_name, bytes) {
            return CoreError::new(
                "DEPLOY_IO",
                format!(
                    "routing policy delete failed ({error}) and restoring {} failed ({restore_error})",
                    path.display()
                ),
            );
        }
    }
    error
}

fn reload_persisted_routing_policies(index: &ManifestIndex) -> Result<(), CoreError> {
    let policies = read_persisted_routing_policies(index)?;
    index.restore_routing_policy_table(policies)
}

/// Relê e troca a tabela com o mesmo guard de PUT/DELETE. Falha de leitura
/// não chama `restore_routing_policy_table`, então a allowlist fica.
pub(crate) fn reload_routing_policies_for_rescan(index: &ManifestIndex) -> Result<(), CoreError> {
    let _policy_io = routing_policy_io_guard()?;
    let policies = read_persisted_routing_policies(index)?;
    index.restore_routing_policy_table(policies)
}

pub(crate) fn read_persisted_routing_policies(
    index: &ManifestIndex,
) -> Result<RoutingPolicyTable, CoreError> {
    let mut directories = configured_operational_roots(index)
        .into_iter()
        .map(|root| root.join(ROUTING_POLICIES_DIR))
        .collect::<Vec<_>>();
    directories.sort();
    directories.dedup();
    let mut seen = HashSet::new();
    let mut policies = RoutingPolicyTable::default();
    for directory in directories {
        load_routing_directory(&directory, &mut policies, &mut seen)?;
    }
    Ok(policies)
}

fn load_routing_directory(
    directory: &Path,
    policies: &mut RoutingPolicyTable,
    seen: &mut HashSet<String>,
) -> Result<(), CoreError> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(CoreError::new(
                "DEPLOY_IO",
                format!(
                    "failed to read routing policy directory {}: {error}",
                    directory.display()
                ),
            ))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(CoreError::validation(
            "routingPolicy",
            format!("routing policy path is a symlink: {}", directory.display()),
        ));
    }
    if !meta.is_dir() {
        return Err(CoreError::validation(
            "routingPolicy",
            format!(
                "routing policy path is not a directory: {}",
                directory.display()
            ),
        ));
    }
    let entries = fs::read_dir(directory).map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to read routing policy directory {}: {error}",
                directory.display()
            ),
        )
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            CoreError::new(
                "DEPLOY_IO",
                format!(
                    "failed to read routing policy directory {}: {error}",
                    directory.display()
                ),
            )
        })?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(CoreError::validation(
                "routingPolicy",
                format!("routing policy file name is not UTF-8: {}", path.display()),
            ));
        };
        if name.ends_with(".tmp") {
            continue;
        }
        let file_meta = fs::symlink_metadata(&path).map_err(|error| {
            CoreError::new(
                "DEPLOY_IO",
                format!("failed to stat routing policy {}: {error}", path.display()),
            )
        })?;
        if file_meta.file_type().is_symlink() {
            return Err(CoreError::validation(
                "routingPolicy",
                format!("routing policy path is a symlink: {}", path.display()),
            ));
        }
        if !file_meta.is_file() {
            return Err(CoreError::validation(
                "routingPolicy",
                format!(
                    "routing policy path is not a regular file: {}",
                    path.display()
                ),
            ));
        }
        if !is_policy_file_name(name) {
            return Err(CoreError::validation(
                "routingPolicy",
                format!("unexpected routing policy file: {}", path.display()),
            ));
        }
        paths.push(path);
    }
    paths.sort();
    for path in paths {
        let bytes = fs::read(&path).map_err(|error| {
            CoreError::new(
                "DEPLOY_IO",
                format!("failed to read routing policy {}: {error}", path.display()),
            )
        })?;
        let policy = parse_routing_policy(&bytes).map_err(|error| {
            CoreError::new(
                &error.code,
                format!("{}: {}", path.display(), error.message),
            )
        })?;
        if path.file_name().and_then(|name| name.to_str())
            != Some(pointer_file_name(&policy.name).as_str())
        {
            return Err(CoreError::validation(
                "routingPolicy",
                format!("{} does not match the policy name", path.display()),
            ));
        }
        if !seen.insert(policy.name.clone()) {
            return Err(CoreError::new(
                "COLLISION",
                format!(
                    "duplicate routing policy for {} at {}",
                    policy.name,
                    path.display()
                ),
            ));
        }
        policies.insert(policy);
    }
    Ok(())
}

fn is_policy_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    !stem.is_empty()
        && stem.len() % 2 == 0
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn configured_operational_roots(index: &ManifestIndex) -> Vec<PathBuf> {
    let mut roots = index
        .all_roots()
        .into_iter()
        .filter_map(|(root, _)| pointer_root_for_configured_root(&root))
        .collect::<Vec<_>>();
    roots.sort();
    roots.dedup();
    roots
}

fn routing_policy_directory(index: &ManifestIndex, name: &str) -> Result<PathBuf, CoreError> {
    let workers = index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.name == name)
        .collect::<Vec<_>>();
    if workers.is_empty() {
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {name}"),
        ));
    }
    let mut roots = Vec::new();
    for worker in &workers {
        roots.push(operational_root_for_source(index, &worker.dir)?);
    }
    roots.sort();
    roots.dedup();
    if roots.len() != 1 {
        return Err(CoreError::validation(
            "routingPolicy",
            format!("routing policy for {name} resolves to multiple operational roots"),
        ));
    }
    Ok(roots.remove(0).join(ROUTING_POLICIES_DIR))
}

fn routing_policy_files(index: &ManifestIndex, name: &str) -> Result<Vec<PathBuf>, CoreError> {
    let file_name = pointer_file_name(name);
    let mut paths = Vec::new();
    if index.worker_refs().iter().any(|worker| worker.name == name) {
        if let Ok(directory) = routing_policy_directory(index, name) {
            paths.push(directory.join(&file_name));
        }
    }
    for root in configured_operational_roots(index) {
        paths.push(root.join(ROUTING_POLICIES_DIR).join(&file_name));
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn claim_policy_slots(
    index: &ManifestIndex,
    name: &str,
    require_worker: bool,
) -> Result<Vec<WorkerMutationSlot>, CoreError> {
    let mut workers = index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.name == name)
        .collect::<Vec<_>>();
    if workers.is_empty() {
        if require_worker {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker not found: {name}"),
            ));
        }
        return Ok(Vec::new());
    }
    workers.sort_by(|left, right| {
        left.version
            .cmp(&right.version)
            .then_with(|| left.dir.cmp(&right.dir))
    });
    let mut slots = Vec::with_capacity(workers.len());
    for worker in workers {
        let root = worker
            .dir
            .parent()
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
        slots.push(claim_worker_mutation_slot(
            root,
            &worker.name,
            &worker.version,
        )?);
    }
    Ok(slots)
}

/// Rejeita o diretorio `.edger-routing` quando ele e um symlink. O boot
/// (`load_routing_directory`) ja barra esse caso, mas o diretorio pode ter
/// sido trocado depois do boot; PUT/DELETE precisam repetir a barreira no
/// momento do uso, senao a escrita/remoção escapa para fora pelo link.
/// Ausencia do diretorio continua valida (sera criado pelo publish).
fn ensure_routing_directory_not_symlink(directory: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(directory) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CoreError::validation(
            "routingPolicy",
            format!("routing policy path is a symlink: {}", directory.display()),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to stat routing policy directory {}: {error}",
                directory.display()
            ),
        )),
    }
}

fn ensure_policy_file_parent_not_symlink(path: &Path) -> Result<(), CoreError> {
    if let Some(directory) = path.parent() {
        ensure_routing_directory_not_symlink(directory)?;
    }
    Ok(())
}

fn read_policy_file(path: &Path) -> Result<Option<Vec<u8>>, CoreError> {
    ensure_policy_file_parent_not_symlink(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CoreError::validation(
            "routingPolicy",
            format!("routing policy path is a symlink: {}", path.display()),
        )),
        Ok(meta) if !meta.is_file() => Err(CoreError::validation(
            "routingPolicy",
            format!(
                "routing policy path is not a regular file: {}",
                path.display()
            ),
        )),
        Ok(_) => fs::read(path).map(Some).map_err(|error| {
            CoreError::new(
                "DEPLOY_IO",
                format!("failed to read routing policy {}: {error}", path.display()),
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CoreError::new(
            "DEPLOY_IO",
            format!("failed to stat routing policy {}: {error}", path.display()),
        )),
    }
}

fn restore_policy_file(
    directory: &Path,
    file_name: &str,
    previous: Option<&[u8]>,
) -> Result<(), CoreError> {
    match previous {
        Some(bytes) => publish_atomic(directory, file_name, bytes),
        None => {
            let path = directory.join(file_name);
            ensure_policy_file_parent_not_symlink(&path)?;
            match fs::remove_file(&path) {
                Ok(()) => {
                    sync_directory(directory);
                    Ok(())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(CoreError::new(
                    "DEPLOY_IO",
                    format!(
                        "failed to remove routing policy {}: {error}",
                        path.display()
                    ),
                )),
            }
        }
    }
}

fn publish_atomic(directory: &Path, file_name: &str, bytes: &[u8]) -> Result<(), CoreError> {
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return Err(CoreError::new(
            "DEPLOY_IO",
            "routing policy file name is not safe",
        ));
    }
    ensure_routing_directory_not_symlink(directory)?;
    fs::create_dir_all(directory).map_err(|error| {
        CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to create routing policy directory {}: {error}",
                directory.display()
            ),
        )
    })?;
    // O diretorio pode ter virado symlink depois do boot (ou entre a
    // checagem acima e a criacao); `create_dir_all` segue o link sem erro,
    // entao a barreira precisa valer tambem depois de criar.
    ensure_routing_directory_not_symlink(directory)?;
    let temporary = directory.join(format!(".{file_name}-{}.tmp", uuid::Uuid::new_v4()));
    let write_result = (|| -> Result<(), CoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| {
                CoreError::new(
                    "DEPLOY_IO",
                    format!(
                        "failed to create routing policy temp file {}: {error}",
                        temporary.display()
                    ),
                )
            })?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| {
                CoreError::new(
                    "DEPLOY_IO",
                    format!(
                        "failed to persist routing policy temp file {}: {error}",
                        temporary.display()
                    ),
                )
            })?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    let path = directory.join(file_name);
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        return Err(CoreError::new(
            "DEPLOY_IO",
            format!(
                "failed to atomically publish routing policy {}: {error}",
                path.display()
            ),
        ));
    }
    sync_directory(directory);
    Ok(())
}

/// Scan worker roots and parse every enabled worker manifest, without
/// touching an index. Shared by boot loading and runtime rescan.
pub fn scan_worker_manifests(
    paths: &[PathBuf],
    engine: JsEngine,
) -> Result<Vec<(PathBuf, WorkerManifest)>, CoreError> {
    let mut manifests = Vec::new();
    for worker_dir in discover_worker_dirs(paths)? {
        if let Some(manifest) = scan_worker_dir(&worker_dir, engine)? {
            manifests.push((worker_dir, manifest));
        }
    }
    Ok(manifests)
}

/// [`scan_worker_dir`], refusing a version with a symbolic link that leaves its
/// directory (EDG-106) or that the engine cannot run (EDG-152).
fn scan_checked_worker_dir(
    worker_dir: &Path,
    origin: WorkerOrigin,
    engine: JsEngine,
) -> Result<Option<WorkerManifest>, CoreError> {
    let manifest = scan_worker_dir(worker_dir, engine)?;
    if let Some(manifest) = &manifest {
        refuse_outside_links(worker_dir, manifest, origin)?;
        refuse_unsupported(engine, worker_dir, manifest)?;
    }
    Ok(manifest)
}

/// The bundled core apps are not checked: they come with EdgeR, are served as
/// static files (each one checked when it is read) and, in a checkout of this
/// repository, `bun install` links their `node_modules` to the workspace.
pub(crate) fn refuse_outside_links(
    worker_dir: &Path,
    manifest: &WorkerManifest,
    origin: WorkerOrigin,
) -> Result<(), CoreError> {
    if origin == WorkerOrigin::CoreBundled {
        return Ok(());
    }
    edger_isolation::refuse_outside_links(worker_dir).map_err(|error| {
        let app = edger_core::create_worker_ref(worker_dir.to_path_buf(), manifest.clone())
            .map_or_else(
                |_| manifest.name.clone(),
                |worker| format!("{}@{}", worker.name, worker.version),
            );
        CoreError::new(&error.code, format!("{app}: {}", error.message))
    })
}

/// (EDG-152) Refuse a version that `engine` cannot run.
pub(crate) fn refuse_unsupported(
    engine: JsEngine,
    worker_dir: &Path,
    manifest: &WorkerManifest,
) -> Result<(), CoreError> {
    if engine != JsEngine::Workerd {
        return Ok(());
    }
    let worker = edger_core::create_worker_ref(worker_dir.to_path_buf(), manifest.clone())?;
    engine.refuse_unsupported(&worker).map_err(|error| {
        CoreError::new(
            &error.code,
            format!("{}@{}: {}", worker.name, worker.version, error.message),
        )
    })
}

/// The manifest of one worker directory, or `None` when it is disabled.
fn scan_worker_dir(
    worker_dir: &Path,
    engine: JsEngine,
) -> Result<Option<WorkerManifest>, CoreError> {
    let manifest = load_worker_manifest(worker_dir, engine)?;
    // EDG-21: a persisted `enabled=true` beats the manifest's
    // `enabled: false` — keep the dir and let `insert_with_origin`
    // apply the marker; only a dir without such a marker (or with
    // one that says false) is skipped.
    if manifest.enabled == Some(false)
        && crate::deploy::read_enabled_override(worker_dir)
            .ok()
            .flatten()
            != Some(true)
    {
        return Ok(None);
    }
    Ok(Some(manifest))
}

/// Every directory that a load takes as a version, before it reads any manifest:
/// the ones it then leaves out are here too.
pub fn discover_worker_dirs(paths: &[PathBuf]) -> Result<Vec<PathBuf>, CoreError> {
    let mut dirs = Vec::new();

    for path in paths {
        if is_worker_dir(path) {
            dirs.push(path.clone());
            continue;
        }

        let entries = fs::read_dir(path).map_err(|e| {
            CoreError::new(
                "MANIFEST_IO",
                format!("failed to read worker root {}: {e}", path.display()),
            )
        })?;

        let mut children = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            // EDG-39: the staging dirs of an install and the staging/backup
            // dirs of a files upload (live, or left by a process that died
            // mid-operation) are never a version.
            .filter(|path| !is_edger_staging_dir(path))
            .filter(|path| path.is_dir() && is_worker_dir(path))
            .collect::<Vec<_>>();
        children.sort();
        dirs.extend(children);
    }

    dirs.sort();
    Ok(dirs)
}

fn is_edger_staging_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with(".edger-install-") || name.starts_with(".edger-upload-")
        })
}

pub(crate) fn is_worker_dir(path: &Path) -> bool {
    MANIFEST_CANDIDATES
        .iter()
        .any(|name| path.join(name).is_file())
        || path.join("package.json").is_file()
        || ENTRYPOINT_CANDIDATES
            .iter()
            .any(|entry| path.join(entry).is_file())
}

/// What [`installed_dirs`] finds in a worker root.
pub(crate) struct InstalledDir {
    pub path: PathBuf,
    /// The name of its app, as the load completes it, whatever else is wrong
    /// there. `None` for a directory that the load does not take for a version,
    /// and an error when it cannot be known.
    pub app: Result<Option<String>, String>,
}

/// (EDG-163) The directories of `root`, or `root` itself when it is an app, for
/// who must not take one that does not load for one that does not exist: nothing
/// that cannot be read is skipped here, as a load does.
pub(crate) fn installed_dirs(root: &Path) -> std::io::Result<Vec<InstalledDir>> {
    let found = |path: PathBuf| {
        let app = app_on_disk(&path);
        InstalledDir { path, app }
    };
    if is_worker_dir(root) {
        return Ok(vec![found(root.to_path_buf())]);
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        // A link that leads nowhere now may be an app when its volume is back.
        let is_file = fs::metadata(&path).is_ok_and(|found| !found.is_dir());
        if is_file || is_edger_staging_dir(&path) {
            continue;
        }
        let found = found(path);
        // The one that the file system makes, which only its root can read.
        if found.app.is_err() && found.path.file_name() == Some("lost+found".as_ref()) {
            continue;
        }
        dirs.push(found);
    }
    Ok(dirs)
}

fn app_on_disk(dir: &Path) -> Result<Option<String>, String> {
    #[derive(serde::Deserialize)]
    struct Named {
        #[serde(default)]
        name: String,
    }
    let unreadable = |err: std::io::Error| err.to_string();
    drop(fs::read_dir(dir).map_err(unreadable)?);
    // `is_worker_dir` takes a file that it cannot look at for one that is not there.
    for file in MANIFEST_CANDIDATES.into_iter().chain(["package.json"]) {
        dir.join(file).try_exists().map_err(unreadable)?;
    }
    if !is_worker_dir(dir) {
        return Ok(None);
    }
    let mut identity = WorkerManifest::default();
    if let Some(path) = manifest_in_effect(dir, |_| false) {
        let text = fs::read_to_string(path).map_err(unreadable)?;
        let named: Named = serde_saphyr::from_str_with_options(&text, manifest_yaml_options())
            .map_err(|err| format!("the manifest does not parse: {err}"))?;
        identity.name = named.name;
    }
    if identity.name.is_empty() {
        let package = read_package_json(dir).map_err(|err| err.message)?;
        complete_identity(dir, &mut identity, package.as_ref(), None);
    }
    edger_core::create_worker_ref(dir.to_path_buf(), identity)
        .map(|worker| Some(worker.name))
        .map_err(|err| err.message)
}

pub(crate) fn load_worker_manifest(
    worker_dir: &Path,
    engine: JsEngine,
) -> Result<WorkerManifest, CoreError> {
    load_worker_manifest_with_name_fallback(worker_dir, None, engine)
}

/// serde-saphyr options that keep the historical `serde_yaml` 0.9 semantics
/// (EDG-22): YAML 1.1 boolean shorthands (`yes`/`no`/`on`/`off`) are not
/// inferred as booleans, `<<` merge keys stay ordinary (ignored) keys, and
/// duplicate keys keep the last value, as the historical parser did inside
/// mappings. `with_snippet: false` keeps one-line error messages (the old
/// parser's shape) in API responses.
pub(crate) fn manifest_yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
        with_snippet: false,
    }
}

pub(crate) fn load_worker_manifest_with_name_fallback(
    worker_dir: &Path,
    name_fallback: Option<&str>,
    engine: JsEngine,
) -> Result<WorkerManifest, CoreError> {
    load_without(worker_dir, name_fallback, engine, |_| false)
}

/// (EDG-140) What the load would read in `files`, the canonical directory of a
/// version, once `targets` are removed.
pub(crate) fn load_after_removal(
    files: &Path,
    targets: &[PathBuf],
    engine: JsEngine,
) -> Result<WorkerManifest, CoreError> {
    load_without(files, None, engine, |path| {
        targets.iter().any(|target| removes(target, path))
    })
}

/// The load of a directory, as if the manifests and the `package.json` that
/// `removed` answers for were not there.
fn load_without(
    worker_dir: &Path,
    name_fallback: Option<&str>,
    engine: JsEngine,
    removed: impl Fn(&Path) -> bool,
) -> Result<WorkerManifest, CoreError> {
    let has_package = !removed(&worker_dir.join("package.json"));
    for manifest_name in MANIFEST_CANDIDATES {
        let path = worker_dir.join(manifest_name);
        if path.is_file() && !removed(&path) {
            let text = fs::read_to_string(&path).map_err(|e| {
                CoreError::new(
                    "MANIFEST_IO",
                    format!("failed to read {}: {e}", path.display()),
                )
            })?;
            let declared: WorkerManifest =
                serde_saphyr::from_str_with_options(&text, manifest_yaml_options()).map_err(
                    |e| CoreError::parse(format!("failed to parse {}: {e}", path.display())),
                )?;
            let declares_what_runs = declared.kind.is_some() || declared.entrypoint.is_some();
            let package = if has_package {
                read_package_json(worker_dir)?
            } else {
                None
            };
            let mut manifest = complete_manifest(worker_dir, declared, package, name_fallback);
            engine.settle_kind(worker_dir, declares_what_runs, &mut manifest);
            return Ok(manifest);
        }
    }

    let mut manifest = if has_package && worker_dir.join("package.json").is_file() {
        load_package_json_manifest(worker_dir, name_fallback)?
    } else {
        default_manifest(worker_dir, name_fallback.map(str::to_owned), None)
    };
    engine.settle_kind(worker_dir, false, &mut manifest);
    Ok(manifest)
}

fn complete_manifest(
    worker_dir: &Path,
    mut manifest: WorkerManifest,
    package: Option<PackageJson>,
    name_fallback: Option<&str>,
) -> WorkerManifest {
    complete_identity(worker_dir, &mut manifest, package.as_ref(), name_fallback);
    // (EDG-140) A JS fullstack app that declares only `ssrEntrypoint` starts with
    // it: nothing is inferred, so `config.entrypoint` is that file for the
    // process and for the check of an install (`refuse_missing_main_file`).
    let starts_with_ssr = fullstack_config_from_manifest(&manifest)
        .is_some_and(|fullstack| fullstack.ssr_entrypoint.is_some());
    if manifest.entrypoint.is_none() && !starts_with_ssr {
        manifest.entrypoint = package
            .and_then(|package| package.module.or(package.main))
            .or_else(|| infer_entrypoint(worker_dir));
    }
    manifest
}

/// The name and the version a manifest leaves out come from `package.json`;
/// a name found in neither is `name_fallback` or the directory name.
fn complete_identity(
    worker_dir: &Path,
    manifest: &mut WorkerManifest,
    package: Option<&PackageJson>,
    name_fallback: Option<&str>,
) {
    if manifest.name.is_empty() {
        manifest.name = package
            .and_then(|package| package.name.clone())
            .or_else(|| name_fallback.map(str::to_owned))
            .unwrap_or_else(|| dir_name(worker_dir));
    }
    if manifest.version.is_none() {
        manifest.version = package.and_then(|package| package.version.clone());
    }
}

/// The name and the version the index gives a manifest completed by `package`.
/// Built from the identity alone, so that another invalid field does not hide
/// it. A `package.json` that does not parse (`Err`) fails the load, so only
/// what the manifest itself declares can differ from `owner`.
fn identity_of(
    owner: &ManifestOwner,
    worker_dir: &Path,
    manifest: &WorkerManifest,
    package: &Result<Option<PackageJson>, CoreError>,
    name_fallback: Option<&str>,
) -> (String, String) {
    let mut identity = WorkerManifest {
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        ..Default::default()
    };
    match package {
        Ok(package) => {
            complete_identity(worker_dir, &mut identity, package.as_ref(), name_fallback)
        }
        Err(_) => {
            if identity.name.is_empty() {
                identity.name = owner.name.to_owned();
            }
            identity
                .version
                .get_or_insert_with(|| owner.version.to_owned());
        }
    }
    let name = identity.name.clone();
    edger_core::create_worker_ref(worker_dir.to_path_buf(), identity)
        .map(|worker| (worker.name, worker.version))
        .unwrap_or_else(|_| (name, String::new()))
}

/// The manifest file the load would pick in `files`, without the ones
/// `removed` answers for.
fn manifest_in_effect(files: &Path, removed: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    MANIFEST_CANDIDATES
        .iter()
        .map(|name| files.join(name))
        .find(|path| path.is_file() && !removed(path))
}

fn parse_manifest(path: &Path) -> Result<WorkerManifest, CoreError> {
    let bytes = fs::read(path).map_err(|error| {
        CoreError::new(
            "MANIFEST_IO",
            format!("failed to read {}: {error}", path.display()),
        )
    })?;
    let unparsable =
        |error: String| CoreError::parse(format!("failed to parse {}: {error}", path.display()));
    let text = std::str::from_utf8(&bytes).map_err(|error| unparsable(error.to_string()))?;
    serde_saphyr::from_str_with_options(text, manifest_yaml_options())
        .map_err(|error| unparsable(error.to_string()))
}

/// Whether the manifest in effect in `dir` declares a `release` command. One
/// that does not parse declares nothing: the load refuses it, and the manifest
/// that replaces it is judged on its own. A failed read is an error.
pub(crate) fn release_on_disk(dir: &Path) -> Result<Option<String>, CoreError> {
    let Some(path) = manifest_in_effect(dir, |_| false) else {
        return Ok(None);
    };
    match parse_manifest(&path) {
        Ok(manifest) => Ok(manifest.release),
        Err(error) if error.code == "MANIFEST_IO" => Err(error),
        Err(_) => Ok(None),
    }
}

/// The files in `dir` named as a version-root manifest, in any spelling a file
/// system may take for it (`is_root_manifest_name`).
fn root_manifest_files(dir: &Path) -> Result<Vec<PathBuf>, CoreError> {
    let mut found = fs::read_dir(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| {
            CoreError::new(
                "MANIFEST_IO",
                format!("failed to list {}: {error}", dir.display()),
            )
        })?;
    found.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_root_manifest_name)
            && path.is_file()
    });
    found.sort();
    Ok(found)
}

/// EDG-24 (G2/G3): the version-root manifest names, compared by Unicode
/// case folding (see `deploy::fold_reserved_name`): on case-insensitive
/// filesystems `MANIFEST.YAML` and the long-s alias `manife\u{17F}t.yaml`
/// ARE the version-root manifest.
pub(crate) fn is_root_manifest_name(name: &str) -> bool {
    MANIFEST_CANDIDATES.contains(&crate::deploy::fold_reserved_name(name).as_str())
}

/// (EDG-109) A second manifest is dead weight until the first one goes away.
fn refuse_two_manifests<'a>(files: impl Iterator<Item = &'a PathBuf>) -> Result<(), CoreError> {
    let names: std::collections::BTreeSet<_> = files.filter_map(|path| path.file_name()).collect();
    if names.len() < 2 {
        return Ok(());
    }
    Err(CoreError::new(
        "DEPLOY_INVALID_PACKAGE",
        "the version root would have more than one manifest; keep only one, manifest.yaml or manifest.yml",
    ))
}

/// (EDG-109) Refuse a package that breaks `refuse_manifest_claims` in any of
/// its root manifests, or that has two. `package_dir` holds the package and
/// `target` is the directory it goes to; `name_fallback` stands for the name
/// of `target` while that directory is not chosen yet.
pub(crate) fn refuse_package_claims(
    index: &ManifestIndex,
    owner: &ManifestOwner,
    package_dir: &Path,
    target: &Path,
    name_fallback: Option<&str>,
) -> Result<(), CoreError> {
    let files = root_manifest_files(package_dir)?;
    let package = read_package_json(package_dir);
    let mut manifests = Vec::new();
    let mut unparsable = None;
    for path in &files {
        match parse_manifest(path) {
            Ok(manifest) => manifests.push(manifest),
            Err(error) => unparsable = Some(error),
        }
    }
    if manifest_in_effect(package_dir, |_| false).is_none() {
        manifests.push(WorkerManifest::default());
    }
    for manifest in &manifests {
        let identity = identity_of(owner, target, manifest, &package, name_fallback);
        index.refuse_manifest_claims(owner, manifest, &identity)?;
    }
    refuse_two_manifests(files.iter())?;
    unparsable.map_or(Ok(()), Err)
}

/// (EDG-109) Refuse a files upload to the version root `worker_dir` that breaks
/// `refuse_manifest_claims` in any manifest it brings, or that leaves two.
/// `staging` holds the extracted upload, `uploaded` every root manifest of it
/// that parses.
///
/// An uploaded `package.json` counts where the load uses it, that is, for what
/// the manifest in effect leaves out. When that manifest was already on disk,
/// the upload does not change its other claims and only the identity is
/// compared, so it has to parse. An uploaded manifest that does not parse is
/// left for the index load, which refuses it.
pub(crate) fn refuse_upload_claims(
    index: &ManifestIndex,
    owner: &ManifestOwner,
    worker_dir: &Path,
    staging: &Path,
    uploaded: &[WorkerManifest],
) -> Result<(), CoreError> {
    let package_uploaded = staging.join("package.json").is_file();
    let package = read_package_json(if package_uploaded {
        staging
    } else {
        worker_dir
    });
    for manifest in uploaded {
        let identity = identity_of(owner, worker_dir, manifest, &package, None);
        index.refuse_manifest_claims(owner, manifest, &identity)?;
    }
    if package_uploaded {
        let in_effect = MANIFEST_CANDIDATES
            .iter()
            .flat_map(|candidate| [staging.join(candidate), worker_dir.join(candidate)])
            .find(|path| path.is_file());
        let kept = match in_effect {
            // Already in `uploaded`, or it does not parse.
            Some(path) if path.starts_with(staging) => None,
            Some(path) => Some(parse_manifest(&path)?),
            None => Some(WorkerManifest::default()),
        };
        if let Some(manifest) = kept {
            owner.refuse_other_identity(&identity_of(
                owner, worker_dir, &manifest, &package, None,
            ))?;
        }
    }
    let brought = root_manifest_files(staging)?;
    if brought.is_empty() {
        return Ok(());
    }
    refuse_two_manifests(brought.iter().chain(&root_manifest_files(worker_dir)?))
}

/// (EDG-107) Judge a files delete by the state it leaves, when all of `targets`
/// are removed: a manifest that takes effect has to follow
/// `refuse_manifest_claims`, even one that was already on disk, and the one
/// that stays has to keep the identity. Returns the error for the targets that
/// hold a file of the identity (`holds_identity`), also when the manifest that
/// would be in effect does not parse and cannot be judged. `files` is the canonical
/// version directory and `worker_dir` the indexed path of it, whose name is the
/// last fallback.
pub(crate) fn removal_error(
    index: &ManifestIndex,
    owner: &ManifestOwner,
    files: &Path,
    worker_dir: &Path,
    targets: &[PathBuf],
) -> Option<CoreError> {
    let removed = |path: &Path| targets.iter().any(|target| removes(target, path));
    let loaded = |path: Option<&PathBuf>, package: bool| {
        let manifest = match path {
            Some(path) => parse_manifest(path)?,
            None => WorkerManifest::default(),
        };
        // `identity_of` takes a `package.json` that does not parse.
        let package = if package {
            read_package_json(files)
        } else {
            Ok(None)
        };
        let identity = identity_of(owner, worker_dir, &manifest, &package, None);
        Ok::<_, CoreError>((manifest, identity))
    };
    let before = manifest_in_effect(files, |_| false);
    let after = manifest_in_effect(files, removed);
    let package = files.join("package.json");
    let package_removed = package.is_file() && removed(&package);
    if after == before && !package_removed {
        return None;
    }
    let (manifest, identity) = match loaded(after.as_ref(), !package_removed) {
        Ok(state) => state,
        Err(error) => return Some(error),
    };
    if after != before {
        return index
            .refuse_manifest_claims(owner, &manifest, &identity)
            .err();
    }
    if loaded(before.as_ref(), true).is_ok_and(|(_, before)| before == identity) {
        return None;
    }
    owner.refuse_other_identity(&identity).err()
}

/// (EDG-116) The manifest that takes effect when `targets` are removed from the
/// version directory `files`, or `None` when the one in effect stays or the next
/// one does not parse (`removal_error` refuses that).
pub(crate) fn manifest_after_removal(files: &Path, targets: &[PathBuf]) -> Option<WorkerManifest> {
    let removed = |path: &Path| targets.iter().any(|target| removes(target, path));
    let after = manifest_in_effect(files, removed);
    if after == manifest_in_effect(files, |_| false) {
        return None;
    }
    match after {
        Some(path) => parse_manifest(&path).ok(),
        None => Some(WorkerManifest::default()),
    }
}

/// (EDG-116) Register what the manifest now in effect in `dir` declares, after a
/// files upload or delete. One that cannot be read changes nothing: what was
/// declared before and what the operation reserved stay owned.
pub(crate) fn settle_claims(index: &ManifestIndex, name: &str, version: &str, dir: &Path) {
    let manifest = match manifest_in_effect(dir, |_| false) {
        Some(path) => parse_manifest(&path),
        None => Ok(WorkerManifest::default()),
    };
    if let Ok(manifest) = manifest {
        index.settle_disk_claims(name, version, &manifest);
    }
}

/// Whether removing `target` removes a file the identity comes from.
pub(crate) fn holds_identity(files: &Path, target: &Path) -> bool {
    MANIFEST_CANDIDATES
        .iter()
        .chain(&["package.json"])
        .map(|name| files.join(name))
        .any(|path| path.is_file() && removes(target, &path))
}

/// `target` is `path`, a directory above it, or what the link `path` points at.
pub(crate) fn removes(target: &Path, path: &Path) -> bool {
    path.starts_with(target)
        || fs::canonicalize(path).is_ok_and(|resolved| resolved.starts_with(target))
}

fn load_package_json_manifest(
    worker_dir: &Path,
    name_fallback: Option<&str>,
) -> Result<WorkerManifest, CoreError> {
    let package = read_package_json(worker_dir)?.ok_or_else(|| {
        CoreError::new(
            "MANIFEST_IO",
            format!("missing package.json in {}", worker_dir.display()),
        )
    })?;
    let entrypoint = package
        .module
        .or(package.main)
        .or_else(|| infer_entrypoint(worker_dir));

    let mut manifest = default_manifest(
        worker_dir,
        package.name.or_else(|| name_fallback.map(str::to_owned)),
        package.version,
    );
    manifest.entrypoint = entrypoint;
    Ok(manifest)
}

fn read_package_json(worker_dir: &Path) -> Result<Option<PackageJson>, CoreError> {
    let path = worker_dir.join("package.json");
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|e| {
        CoreError::new(
            "MANIFEST_IO",
            format!("failed to read {}: {e}", path.display()),
        )
    })?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| CoreError::parse(format!("failed to parse {}: {e}", path.display())))
}

fn default_manifest(
    worker_dir: &Path,
    name: Option<String>,
    version: Option<String>,
) -> WorkerManifest {
    WorkerManifest {
        name: name.unwrap_or_else(|| dir_name(worker_dir)),
        version,
        entrypoint: infer_entrypoint(worker_dir),
        ..Default::default()
    }
}

pub(crate) fn infer_entrypoint(worker_dir: &Path) -> Option<String> {
    ENTRYPOINT_CANDIDATES
        .iter()
        .find(|entry| worker_dir.join(entry).is_file())
        .map(|entry| (*entry).to_string())
}

fn dir_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("worker")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // EDG-39: an install staging dir left in the worker root (a concurrent
    // rescan, or a process that died mid-install) holds a valid package at
    // its root and is never indexed; the same package in an ordinary dir is.
    #[test]
    fn leftover_install_dir_is_never_indexed() {
        let root = tempfile::tempdir().unwrap();
        for (dir, name) in [
            (".edger-install-abc123", "ghost-app"),
            ("control-app", "control-app"),
        ] {
            let path = root.path().join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("manifest.yaml"),
                format!("name: {name}\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n"),
            )
            .unwrap();
            fs::write(
                path.join("index.ts"),
                "Deno.serve(() => new Response('ok'));",
            )
            .unwrap();
        }

        let names: Vec<String> =
            scan_worker_manifests(&[root.path().to_path_buf()], JsEngine::Deno)
                .unwrap()
                .into_iter()
                .map(|(_, manifest)| manifest.name)
                .collect();
        assert!(names.contains(&"control-app".to_string()), "{names:?}");
        assert!(!names.contains(&"ghost-app".to_string()), "{names:?}");
    }

    // EDG-92: the persistent Deno cache at `<root>/.edger/deno-cache` is
    // never read as an app, even when a cache directory holds a file that
    // looks like a manifest.
    #[test]
    fn deno_cache_under_edger_is_never_read_as_an_app() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("real-app");
        fs::create_dir_all(&worker).unwrap();
        fs::write(
            worker.join("manifest.yaml"),
            "name: real-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        )
        .unwrap();
        fs::write(
            worker.join("index.ts"),
            "Deno.serve(() => new Response('ok'));",
        )
        .unwrap();
        let cache = root
            .path()
            .join(".edger/deno-cache/real-app-0123456789abcdef");
        fs::create_dir_all(&cache).unwrap();
        fs::write(
            cache.join("manifest.yaml"),
            "name: ghost-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        )
        .unwrap();

        let names: Vec<String> =
            scan_worker_manifests(&[root.path().to_path_buf()], JsEngine::Deno)
                .unwrap()
                .into_iter()
                .map(|(_, manifest)| manifest.name)
                .collect();
        assert_eq!(names, vec!["real-app".to_string()]);
    }

    fn static_worker(root: &Path, directory: &str, name: &str, version: &str) {
        let worker = root.join(directory);
        fs::create_dir_all(&worker).unwrap();
        fs::write(
            worker.join("manifest.yaml"),
            format!("name: {name}\nversion: \"{version}\"\nentrypoint: index.html\nkind: static\n"),
        )
        .unwrap();
        fs::write(worker.join("index.html"), name).unwrap();
    }

    #[test]
    fn bundled_core_default_pointer_is_stored_in_the_overlay_root() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let bundled = tempfile::tempdir().unwrap();
        let overlay = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        static_worker(bundled.path(), "webide", "webide", "1.0.0");
        static_worker(bundled.path(), "webide@2.0.0", "webide", "2.0.0");

        let index = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();

        let promoted = persist_default_version(&index, "webide", "1.0.0")
            .unwrap()
            .info;
        assert_eq!(promoted.name, "webide");
        assert_eq!(promoted.version, "1.0.0");

        // D17: o ponteiro de uma versão somente-bundled fica na raiz de
        // overlay, que é gravável na imagem.
        let pointer = overlay
            .path()
            .join(DEFAULT_VERSIONS_DIR)
            .join(pointer_file_name("webide"));
        assert!(pointer.is_file());
        assert!(!bundled.path().join(DEFAULT_VERSIONS_DIR).exists());

        // E o boot seguinte revalida o ponteiro contra `default_version_path`
        // e serve a versão promovida.
        let reloaded = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(
            reloaded.resolve_worker("webide", None).unwrap().version,
            "1.0.0"
        );
    }

    fn allowlist_policy(name: &str) -> RoutingPolicy {
        parse_routing_policy(
            format!(
                r#"{{"name":"{name}","tenantAccess":{{"mode":"allowlist","tenants":["acme"]}}}}"#
            )
            .as_bytes(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn routing_policy_persist_respects_the_mutation_plane() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        static_worker(root.path(), "app@1.0.0", "app", "1.0.0");
        static_worker(root.path(), "app@2.0.0", "app", "2.0.0");
        let index = load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
        let policy = allowlist_policy("app");

        let slot = claim_worker_mutation_slot(root.path(), "app", "2.0.0").unwrap();
        let busy = persist_routing_policy(&index, &policy).unwrap_err();
        assert_eq!(busy.code, "DEPLOY_IN_PROGRESS", "{busy}");
        assert!(index.routing_policy("app").unwrap().is_none());
        assert!(!root.path().join(ROUTING_POLICIES_DIR).exists());
        drop(slot);

        let guard = crate::deploy::begin_state_export(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        let exporting = persist_routing_policy(&index, &policy).unwrap_err();
        assert_eq!(exporting.code, "STATE_EXPORT_IN_PROGRESS", "{exporting}");
        assert!(index.routing_policy("app").unwrap().is_none());
        drop(guard);

        persist_routing_policy(&index, &policy).unwrap();
        assert_eq!(index.routing_policy("app").unwrap().as_ref(), Some(&policy));
    }

    #[test]
    fn rescan_reloads_a_persisted_policy_missing_from_memory() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        static_worker(root.path(), "app@1.0.0", "app", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
        let policy = allowlist_policy("app");
        persist_routing_policy(&index, &policy).unwrap();
        index.clear_routing_policy("app").unwrap();
        assert!(index.routing_policy("app").unwrap().is_none());

        crate::deploy::rescan_workers(&index, false).unwrap();

        assert_eq!(index.routing_policy("app").unwrap().as_ref(), Some(&policy));
    }

    #[test]
    fn rescan_keeps_a_put_that_lands_after_the_policy_read() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        static_worker(root.path(), "app@1.0.0", "app", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
        let original = allowlist_policy("app");
        persist_routing_policy(&index, &original).unwrap();
        let updated = parse_routing_policy(
            br#"{"name":"app","tenantAccess":{"mode":"allowlist","tenants":["beta"]}}"#,
        )
        .unwrap();
        POLICY_PUT_DURING_RESCAN.with(|slot| *slot.borrow_mut() = Some(updated.clone()));
        set_rescan_before_policy_restore_for_test(put_policy_during_rescan);

        crate::deploy::rescan_workers(&index, false).unwrap();

        assert_eq!(
            index.routing_policy("app").unwrap().as_ref(),
            Some(&updated)
        );
        let stored = fs::read(
            root.path()
                .join(ROUTING_POLICIES_DIR)
                .join(pointer_file_name("app")),
        )
        .unwrap();
        assert_eq!(parse_routing_policy(&stored).unwrap(), updated);
    }

    #[test]
    fn rescan_keeps_the_allowlist_when_reload_io_fails_after_the_read() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        static_worker(root.path(), "app@1.0.0", "app", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
        let policy = allowlist_policy("app");
        persist_routing_policy(&index, &policy).unwrap();
        set_rescan_before_policy_restore_for_test(plant_unexpected_policy_file);

        let err = crate::deploy::rescan_workers(&index, false).unwrap_err();

        assert_eq!(err.code, "VALIDATION_ERROR", "{err}");
        assert_eq!(index.routing_policy("app").unwrap().as_ref(), Some(&policy));
    }

    #[test]
    fn clear_rolls_back_when_a_later_root_becomes_symlink_mid_delete() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let base = tempfile::tempdir().unwrap();
        let user = base.path().join("a-user");
        let overlay = base.path().join("z-overlay");
        fs::create_dir_all(&user).unwrap();
        fs::create_dir_all(&overlay).unwrap();
        static_worker(&user, "app@1.0.0", "app", "1.0.0");
        let index =
            load_manifests_from_roots(&[], Some(&overlay), std::slice::from_ref(&user)).unwrap();
        let policy = allowlist_policy("app");
        persist_routing_policy(&index, &policy).unwrap();

        let file_name = pointer_file_name("app");
        let user_file = user.join(ROUTING_POLICIES_DIR).join(&file_name);
        let before = fs::read(&user_file).unwrap();
        let overlay_dir = overlay.join(ROUTING_POLICIES_DIR);
        fs::create_dir_all(&overlay_dir).unwrap();
        fs::write(overlay_dir.join(&file_name), &before).unwrap();

        // O hook dispara na primeira iteracao (raiz anterior) e troca a raiz
        // posterior por symlink: a revalidacao dela precisa compensar o
        // arquivo ja removido em vez de retornar direto.
        set_clear_before_remove_for_test(swap_later_routing_root_to_symlink);

        let err = clear_persisted_routing_policy(&index, "app").unwrap_err();

        assert_eq!(err.code, "VALIDATION_ERROR", "{err}");
        assert!(err.message.contains("symlink"), "{err}");
        assert_eq!(fs::read(&user_file).unwrap(), before);
        assert_eq!(index.routing_policy("app").unwrap().as_ref(), Some(&policy));
        let leftovers: Vec<_> = fs::read_dir(user.join(ROUTING_POLICIES_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        fs::remove_file(overlay.join(ROUTING_POLICIES_DIR)).unwrap();
        fs::rename(overlay.join(".edger-routing-real"), &overlay_dir).unwrap();
    }

    // EDG-21: the shared persistence writes the marker inside the version dir
    // and applies the flag in memory; a reload from disk (boot) reads the
    // marker back, in both directions.
    #[test]
    fn persist_worker_enabled_round_trips_through_a_reload() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        let marker = user
            .path()
            .join("hello@1.0.0")
            .join(crate::deploy::ENABLED_FILE);

        let info = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap();
        assert_eq!(info.status, "disabled");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=false\n");
        assert_eq!(
            index.resolve_worker("hello", None).unwrap_err().code,
            "NOT_FOUND"
        );

        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(
            reloaded.resolve_worker("hello", None).unwrap_err().code,
            "NOT_FOUND"
        );

        persist_worker_enabled(&reloaded, "hello", Some("1.0.0"), true, None).unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=true\n");
        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(
            reloaded.resolve_worker("hello", None).unwrap().version,
            "1.0.0"
        );
    }

    // EDG-21: a failed persist (unwritable version dir) leaves memory
    // unchanged and writes no marker.
    #[test]
    #[cfg(unix)]
    fn persist_worker_enabled_failure_leaves_memory_and_disk_unchanged() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        let dir = user.path().join("hello@1.0.0");
        let marker = dir.join(crate::deploy::ENABLED_FILE);

        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A real non-writable check (root would still be able to write).
        let probe = dir.join(".write-probe");
        if std::fs::write(&probe, b"x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            eprintln!(
                "skipping persist_worker_enabled_failure_leaves_memory_and_disk_unchanged: running with write-through permissions (root)"
            );
            return;
        }
        let result = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert_eq!(err.code, "DEPLOY_IO", "{err}");
        assert_eq!(
            index.resolve_worker("hello", None).unwrap().version,
            "1.0.0"
        );
        assert!(!marker.exists());

        // the failure was the permission, not the code: the retry succeeds.
        let info = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap();
        assert_eq!(info.status, "disabled");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=false\n");
    }

    // EDG-21: the cPanel special case persists every flag the operation
    // changes — the target is enabled and the other versions disabled, each
    // with its own marker.
    #[test]
    fn persist_worker_enabled_cpanel_persists_every_changed_flag() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let bundled = tempfile::tempdir().unwrap();
        let overlay = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        static_worker(overlay.path(), "cpanel@1.0.0", "cpanel", "1.0.0");
        static_worker(overlay.path(), "cpanel@2.0.0", "cpanel", "2.0.0");
        let index = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();

        // boot rule: the older version entered disabled, the newer serves.
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );

        persist_worker_enabled(&index, "cpanel", Some("1.0.0"), true, None).unwrap();
        assert_eq!(
            fs::read_to_string(
                overlay
                    .path()
                    .join("cpanel@1.0.0")
                    .join(crate::deploy::ENABLED_FILE)
            )
            .unwrap(),
            "enabled=true\n"
        );
        assert_eq!(
            fs::read_to_string(
                overlay
                    .path()
                    .join("cpanel@2.0.0")
                    .join(crate::deploy::ENABLED_FILE)
            )
            .unwrap(),
            "enabled=false\n"
        );
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );

        // restart: the markers keep the operator's choice, not the manifests.
        let reloaded = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(
            reloaded.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
    }

    /// (EDG-221) Three versions, with the middle one promoted.
    fn whole_app(root: &Path) -> ManifestIndex {
        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            static_worker(root, &format!("hello@{version}"), "hello", version);
        }
        let index = load_manifests_from_roots(&[], None, &[root.to_path_buf()]).unwrap();
        persist_default_version(&index, "hello", "2.0.0").unwrap();
        index
    }

    fn statuses(index: &ManifestIndex) -> Vec<String> {
        let workers = index.admin_workers().into_iter();
        workers.map(|worker| worker.status).collect()
    }

    #[test]
    fn an_app_off_the_air_stays_off_after_a_restart() {
        use crate::manifest_index_stub::Toggled;
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        let index = whole_app(user.path());
        let off =
            persist_worker_enabled_with_changes(&index, "hello", Toggled::EveryOff, false, None)
                .unwrap();
        assert_eq!(off.default_before.as_deref(), Some("2.0.0"));
        assert_eq!(off.default_after, None);
        assert_eq!(off.target_version, "2.0.0");
        assert_eq!(statuses(&index), ["disabled"; 3]);

        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(statuses(&reloaded), ["disabled"; 3]);
        assert!(reloaded.resolve_worker("hello", None).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn an_app_that_cannot_leave_the_air_whole_stays_as_it_was() {
        use crate::manifest_index_stub::Toggled;
        use std::os::unix::fs::PermissionsExt;
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        let index = whole_app(user.path());
        // The last one to be written, so that the others were already.
        let last = user.path().join("hello@3.0.0");
        fs::set_permissions(&last, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(last.join(".write-probe"), b"x").is_ok() {
            eprintln!("skipped: this user writes where the permission says no");
            return;
        }
        let refused =
            persist_worker_enabled_with_changes(&index, "hello", Toggled::EveryOff, false, None);
        fs::set_permissions(&last, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(refused.unwrap_err().code, "DEPLOY_IO");
        assert_eq!(statuses(&index), ["loaded"; 3]);

        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        for index in [&index, &reloaded] {
            assert_eq!(
                index.resolve_worker("hello", None).unwrap().version,
                "2.0.0"
            );
        }
        assert_eq!(statuses(&reloaded), ["loaded"; 3]);
    }

    // EDG-21: disabling the version the persisted default pointer names
    // clears the pointer, or the boot restore would re-enable the version.
    #[test]
    fn persist_worker_enabled_disabling_the_default_clears_the_pointer() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        static_worker(user.path(), "hello@2.0.0", "hello", "2.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();

        persist_default_version(&index, "hello", "1.0.0").unwrap();
        let pointer = user
            .path()
            .join(DEFAULT_VERSIONS_DIR)
            .join(pointer_file_name("hello"));
        assert!(pointer.is_file());

        persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap();
        assert!(!pointer.exists());
        assert_eq!(
            index.resolve_worker("hello", None).unwrap().version,
            "2.0.0"
        );

        // restart: no pointer, the disabled version stays disabled.
        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(reloaded.default_version("hello"), None);
        assert_eq!(
            reloaded
                .admin_workers()
                .into_iter()
                .find(|worker| worker.version == "1.0.0")
                .unwrap()
                .status,
            "disabled"
        );
    }

    // EDG-21: when the in-memory apply fails AFTER the marker write (a
    // poisoned lock), the marker is rolled back so disk and memory never
    // disagree.
    #[test]
    fn persist_worker_enabled_rolls_back_the_marker_when_the_apply_fails() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        let dir = user.path().join("hello@1.0.0");
        let marker = dir.join(crate::deploy::ENABLED_FILE);

        index.set_persist_worker_enabled_before_apply_for_test(Some(Box::new(
            |index: &ManifestIndex| index.poison_lock_for_test(),
        )));

        let err = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap_err();
        assert_eq!(err.code, "LOCK_ERROR", "{err}");
        // the marker the operation wrote is gone again; no temp file leaks.
        assert!(!marker.exists());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // a fresh load sees the untouched manifest state: the version loads
        // enabled, proving the operation left no disk trace.
        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(
            reloaded.resolve_worker("hello", None).unwrap().version,
            "1.0.0"
        );
    }

    // EDG-182: the same failure when the operation also cleared the pointer to
    // the default version: the next start has to find it as it was.
    #[test]
    fn persist_worker_enabled_restores_the_pointer_when_the_apply_fails() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        static_worker(user.path(), "hello@2.0.0", "hello", "2.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        persist_default_version(&index, "hello", "1.0.0").unwrap();
        let pointers = user.path().join(DEFAULT_VERSIONS_DIR);
        let pointer = pointers.join(pointer_file_name("hello"));
        let before = fs::read(&pointer).unwrap();

        let seen = pointer.clone();
        index.set_persist_worker_enabled_before_apply_for_test(Some(Box::new(
            move |index: &ManifestIndex| {
                assert!(!seen.exists(), "the operation clears it first");
                index.poison_lock_for_test();
            },
        )));
        let err = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap_err();
        assert_eq!(err.code, "LOCK_ERROR", "{err}");

        assert_eq!(fs::read(&pointer).unwrap(), before);
        assert_eq!(
            fs::read_dir(&pointers).unwrap().count(),
            1,
            "a file is left"
        );
        let reloaded = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        assert_eq!(reloaded.default_version("hello").as_deref(), Some("1.0.0"));
    }

    // EDG-182: a policy that the index did not take must not be on disk either,
    // or it would be in effect after the next start.
    #[test]
    fn a_routing_policy_that_is_not_applied_leaves_the_file_as_it_was() {
        use crate::version_dir::{testing, Point};
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        for had_one in [false, true] {
            let root = tempfile::tempdir().unwrap();
            static_worker(root.path(), "app@1.0.0", "app", "1.0.0");
            let index = load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
            let old = allowlist_policy("app");
            if had_one {
                persist_routing_policy(&index, &old).unwrap();
            }
            let file = routing_policy_directory(&index, "app")
                .unwrap()
                .join(pointer_file_name("app"));
            let before = fs::read(&file).ok();
            assert_eq!(before.is_some(), had_one);

            let new = parse_routing_policy(
                br#"{"name":"app","tenantAccess":{"mode":"allowlist","tenants":["other"]}}"#,
            )
            .unwrap();
            let (poisoned, seen, old_bytes) = (index.clone(), file.clone(), before.clone());
            testing::at(Point::PolicyPublished, move || {
                assert_ne!(fs::read(&seen).ok(), old_bytes, "the new one is published");
                poisoned.poison_lock_for_test();
            });
            let err = persist_routing_policy(&index, &new).unwrap_err();
            assert_eq!(err.code, "LOCK_ERROR", "{err}");
            assert_eq!(fs::read(&file).ok(), before, "had one: {had_one}");
            let left = fs::read_dir(file.parent().unwrap()).unwrap().count();
            assert_eq!(left, usize::from(had_one), "a file is left");
        }
    }

    // EDG-21 (amendment 1, finding 1): a cPanel toggle that must write TWO
    // markers rolls back the FIRST one when the SECOND write fails — memory
    // plus both markers stay exactly as before.
    #[test]
    #[cfg(unix)]
    fn persist_worker_enabled_rolls_back_all_markers_when_a_later_write_fails() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        use std::os::unix::fs::PermissionsExt;
        let bundled = tempfile::tempdir().unwrap();
        let overlay = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        static_worker(overlay.path(), "cpanel@1.0.0", "cpanel", "1.0.0");
        static_worker(overlay.path(), "cpanel@2.0.0", "cpanel", "2.0.0");
        let index = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        // boot rule: 1.0.0 disabled, 2.0.0 enabled — the enable of 1.0.0
        // writes 1.0.0=true first and 2.0.0=false second (sorted order).
        let first_dir = overlay.path().join("cpanel@1.0.0");
        let second_dir = overlay.path().join("cpanel@2.0.0");
        let first_marker = first_dir.join(crate::deploy::ENABLED_FILE);
        let second_marker = second_dir.join(crate::deploy::ENABLED_FILE);

        std::fs::set_permissions(&second_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A real non-writable check (root would still be able to write).
        let probe = second_dir.join(".write-probe");
        if std::fs::write(&probe, b"x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&second_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!(
                "skipping persist_worker_enabled_rolls_back_all_markers_when_a_later_write_fails: running with write-through permissions (root)"
            );
            return;
        }

        let result = persist_worker_enabled(&index, "cpanel", Some("1.0.0"), true, None);
        std::fs::set_permissions(&second_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert_eq!(err.code, "DEPLOY_IO", "{err}");
        // the first marker was published and had to be rolled back; the
        // second was never written; no temp file leaks in either dir.
        assert!(!first_marker.exists());
        assert!(!second_marker.exists());
        for dir in [&first_dir, &second_dir] {
            let leftovers: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
        // memory is untouched: the boot rule's state still holds.
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );
        // a fresh load confirms no disk trace of the failed operation.
        let reloaded = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(
            reloaded.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );
    }

    // EDG-21 (amendment 1, finding 2): a cPanel enable that turns off the
    // version the persisted default pointer names clears that pointer —
    // otherwise the boot restore would re-enable the version the operator
    // just switched off.
    #[test]
    fn persist_worker_enabled_cpanel_enable_clears_the_pointer_of_the_disabled_default() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let bundled = tempfile::tempdir().unwrap();
        let overlay = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        static_worker(overlay.path(), "cpanel@1.0.0", "cpanel", "1.0.0");
        static_worker(overlay.path(), "cpanel@2.0.0", "cpanel", "2.0.0");
        let index = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        let pointer = overlay
            .path()
            .join(DEFAULT_VERSIONS_DIR)
            .join(pointer_file_name("cpanel"));

        // pointer at 2.0.0 (the active version), as a promote would leave it.
        persist_default_version(&index, "cpanel", "2.0.0").unwrap();
        assert!(pointer.is_file());

        persist_worker_enabled(&index, "cpanel", Some("1.0.0"), true, None).unwrap();
        // both markers persisted and the pointer that named the version the
        // operation switched off is gone.
        assert_eq!(
            fs::read_to_string(
                overlay
                    .path()
                    .join("cpanel@1.0.0")
                    .join(crate::deploy::ENABLED_FILE)
            )
            .unwrap(),
            "enabled=true\n"
        );
        assert_eq!(
            fs::read_to_string(
                overlay
                    .path()
                    .join("cpanel@2.0.0")
                    .join(crate::deploy::ENABLED_FILE)
            )
            .unwrap(),
            "enabled=false\n"
        );
        assert!(!pointer.exists(), "the pointer must be cleared");
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );

        // reload as boot: 1.0.0 enabled, 2.0.0 disabled — the mutual disable
        // survives the restart instead of being inverted by the pointer.
        let reloaded = load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[user.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(
            reloaded.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
        assert_eq!(
            reloaded
                .admin_workers()
                .into_iter()
                .find(|worker| worker.version == "2.0.0")
                .unwrap()
                .status,
            "disabled"
        );
        assert!(reloaded.default_version("cpanel").is_none());
    }

    // EDG-21 (amendment 1, finding 3): the persist claims the slot of EVERY
    // indexed version of the worker before planning — a slot held on a
    // version the plan does not touch still fails the operation fast, so a
    // concurrent operation cannot land in memory only while the persist
    // works.
    #[test]
    fn persist_worker_enabled_claims_the_slot_of_every_indexed_version() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        static_worker(user.path(), "hello@2.0.0", "hello", "2.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        let marker = user
            .path()
            .join("hello@1.0.0")
            .join(crate::deploy::ENABLED_FILE);

        // the operation only touches 1.0.0, but 2.0.0's slot is held: the
        // claim set is every indexed version, not the plan's versions.
        let slot = claim_worker_mutation_slot(user.path(), "hello", "2.0.0").unwrap();
        let busy = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap_err();
        assert_eq!(busy.code, "DEPLOY_IN_PROGRESS", "{busy}");
        assert!(!marker.exists());
        assert_eq!(
            index.resolve_worker("hello", None).unwrap().version,
            "2.0.0"
        );
        drop(slot);

        // with the slot free the same operation completes.
        let info = persist_worker_enabled(&index, "hello", Some("1.0.0"), false, None).unwrap();
        assert_eq!(info.status, "disabled");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=false\n");
    }

    // EDG-21 (amendment 1, finding 3): the review's interleaving — A toggles
    // a version with a plan that omits v2, B toggles v2 while A is between
    // the disk half and the apply: B must fail (A holds every slot), and A's
    // end state keeps memory and disk in agreement.
    #[test]
    fn persist_worker_enabled_serializes_a_concurrent_toggle_of_an_omitted_version() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let user = tempfile::tempdir().unwrap();
        static_worker(user.path(), "hello@1.0.0", "hello", "1.0.0");
        static_worker(user.path(), "hello@2.0.0", "hello", "2.0.0");
        let index = load_manifests_from_roots(&[], None, &[user.path().to_path_buf()]).unwrap();
        let marker_1 = user
            .path()
            .join("hello@1.0.0")
            .join(crate::deploy::ENABLED_FILE);
        let marker_2 = user
            .path()
            .join("hello@2.0.0")
            .join(crate::deploy::ENABLED_FILE);

        let (tx_parked, rx_parked) = std::sync::mpsc::channel();
        let (tx_resume, rx_resume) = std::sync::mpsc::channel();
        let a_index = index.clone();
        // the hook rides with the index A operates on (per-instance, so no
        // other test's hook can fire here).
        a_index.set_persist_worker_enabled_before_apply_for_test(Some(Box::new(
            move |_index: &ManifestIndex| {
                let _ = tx_parked.send(());
                // a hook that never got to run (A failed earlier) must not
                // wedge the test: bound the wait and return.
                let _ = rx_resume.recv_timeout(std::time::Duration::from_secs(15));
            },
        )));
        let a = std::thread::spawn(move || {
            persist_worker_enabled(&a_index, "hello", Some("1.0.0"), false, None)
        });
        rx_parked
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("A parked between the disk half and the apply");
        // B targets the version A's plan omitted: with every slot held by A
        // this must fail fast instead of landing in memory only.
        let b = persist_worker_enabled(&index, "hello", Some("2.0.0"), false, None).unwrap_err();
        assert_eq!(b.code, "DEPLOY_IN_PROGRESS", "{b}");
        let _ = tx_resume.send(());
        a.join()
            .expect("A panicked")
            .expect("A completes after B is rejected");

        // A's end state: memory and disk agree for BOTH versions — B never
        // landed in memory, so 2.0.0 stays enabled and carries no marker.
        assert_eq!(
            index.resolve_worker("hello", None).unwrap().version,
            "2.0.0"
        );
        assert_eq!(fs::read_to_string(&marker_1).unwrap(), "enabled=false\n");
        assert!(!marker_2.exists());
    }

    /// (EDG-163) What a deletion for good asks before it starts.
    #[test]
    fn an_app_that_did_not_load_is_installed_whatever_its_directory_is_called() {
        use crate::manifest_index_stub::Installation;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let (apps, solo) = (root.path().join("apps"), root.path().join("solo"));
        let write = |dir: &Path, file: &str, text: &str| {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join(file), text).unwrap();
        };
        // `kind` is wrong in all of them.
        write(&apps.join("one"), "manifest.yaml", "name: odd\nkind: [1]\n");
        write(&apps.join("two"), "manifest.yml", "kind: [1]\n");
        write(&apps.join("two"), "package.json", r#"{"name":"@team/odd"}"#);
        write(&apps.join("three"), "manifest.yaml", "kind: [1]\n");
        write(&solo, "manifest.yaml", "name: alone\nkind: [1]\n");
        write(
            &apps.join("off"),
            "manifest.yaml",
            "name: sleeps\nenabled: false\n",
        );
        fs::create_dir_all(apps.join("empty@9.0.0")).unwrap();
        // What is there and is of no app.
        write(&apps.join("fine"), "index.ts", "");
        write(&apps.join(".edger"), "leader.lock", "");
        write(&apps.join("notes"), "readme.md", "");
        write(&apps.join(".edger-install-1"), "manifest.yaml", "name: [");
        fs::write(apps.join("file"), "").unwrap();
        let closed = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        fs::create_dir(apps.join("lost+found")).unwrap();
        closed(&apps.join("lost+found"), 0o000);

        let overlay = root.path().join("overlay");
        let roots = [apps.clone(), solo.clone()];
        let index =
            load_manifests_at_boot(&[], Some(&overlay), &roots, ReservedHosts::default()).unwrap();
        let loaded: Vec<_> = index
            .admin_workers()
            .into_iter()
            .map(|app| app.name)
            .collect();
        assert_eq!(loaded, ["fine"]);
        for name in [
            "odd",
            "@team/odd",
            "three",
            "alone",
            "sleeps",
            "empty",
            "fine",
        ] {
            assert_eq!(index.installation(name), Installation::Installed, "{name}");
        }
        // Its directory may be named after another app: that one waits too.
        assert_eq!(index.installation("two"), Installation::Installed);
        for name in ["team/odd", "@other/odd", "nobody"] {
            assert_eq!(index.installation(name), Installation::No, "{name}");
        }

        // The index still has another name for it.
        write(&apps.join("fine"), "manifest.yaml", "name: next\n");
        assert_eq!(index.installation("next"), Installation::Installed);
        fs::write(apps.join("fine/manifest.yaml"), "name: [").unwrap();
        assert_eq!(index.installation("nobody"), Installation::No);

        // Any of these may be the app, and the answer names it.
        let unknown = |path: &Path| match index.installation("nobody") {
            Installation::Unknown(found, reason) => {
                assert_eq!(found, path, "{reason}");
                assert_eq!(index.installation("odd"), Installation::Installed);
            }
            other => panic!("{}: {other:?}", path.display()),
        };
        let place = apps.join("closed");
        write(&place, "manifest.yaml", "name: other\n");
        assert_eq!(index.installation("nobody"), Installation::No);
        // Neither listed nor looked into; then only listed; then not even that.
        for mode in [0o000, 0o400, 0o100] {
            closed(&place, mode);
            unknown(&place);
        }
        closed(&place, 0o700);
        closed(&place.join("manifest.yaml"), 0o000);
        unknown(&place);
        closed(&place.join("manifest.yaml"), 0o600);
        for text in ["name: [", "name: [a]\n", "name:\n  a: b\n"] {
            fs::write(place.join("manifest.yaml"), text).unwrap();
            unknown(&place);
        }
        fs::write(place.join("manifest.yaml"), "version: 1.0.0\n").unwrap();
        fs::write(place.join("package.json"), "{").unwrap();
        unknown(&place);
        fs::remove_dir_all(&place).unwrap();
        symlink("nowhere", &place).unwrap();
        unknown(&place);
        fs::remove_file(&place).unwrap();
        assert_eq!(index.installation("nobody"), Installation::No);
        // By a link, as the load follows it.
        write(
            &root.path().join("far"),
            "manifest.yaml",
            "name: far\nkind: [1]\n",
        );
        symlink("../far", &place).unwrap();
        assert_eq!(index.installation("far"), Installation::Installed);
        // The whole root.
        closed(&apps, 0o000);
        let found = index.installation("nobody");
        closed(&apps, 0o700);
        closed(&apps.join("lost+found"), 0o700);
        assert!(matches!(found, Installation::Unknown(path, _) if path == apps));
        fs::rename(&solo, root.path().join("gone")).unwrap();
        assert!(matches!(
            index.installation("nobody"),
            Installation::Unknown(path, _) if path == solo
        ));
    }
}

#[cfg(test)]
thread_local! {
    static POLICY_PUT_DURING_RESCAN: std::cell::RefCell<Option<RoutingPolicy>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn put_policy_during_rescan(index: &ManifestIndex) {
    let policy = POLICY_PUT_DURING_RESCAN.with(|slot| slot.borrow_mut().take().unwrap());
    persist_routing_policy(index, &policy).unwrap();
}

#[cfg(test)]
fn plant_unexpected_policy_file(index: &ManifestIndex) {
    let (root, _) = index.all_roots().into_iter().next().unwrap();
    let directory = root.join(ROUTING_POLICIES_DIR);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("notes.json"), b"not a policy").unwrap();
}

#[cfg(test)]
fn swap_later_routing_root_to_symlink(index: &ManifestIndex) {
    let mut roots: Vec<PathBuf> = index
        .all_roots()
        .into_iter()
        .map(|(root, _)| root)
        .collect();
    roots.sort();
    let Some(later) = roots.last().cloned() else {
        return;
    };
    let routing = later.join(ROUTING_POLICIES_DIR);
    let backup = later.join(".edger-routing-real");
    if backup.exists() {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(&routing) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    fs::rename(&routing, &backup).unwrap();
    std::os::unix::fs::symlink(roots[0].join(ROUTING_POLICIES_DIR), &routing).unwrap();
}
