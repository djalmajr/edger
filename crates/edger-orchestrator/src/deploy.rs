//! Worker deploy: zip install + disk/index rescan (Epic 14, stories 14.01/14.02).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use edger_core::env_vars::EnvSettings;
use edger_core::{
    create_worker_ref, ignored_manifest_values, principal_can_access_optional_namespace,
    ApiKeyPrincipal, AppAddress, CoreError, ExecutionKind, WorkerConfig, WorkerManifest,
    WorkerOrigin, WorkerRef, WorkerVisibility,
};
pub(crate) use edger_isolation::shortened;
use edger_worker::{WorkerError, WorkerPool};
use serde::Serialize;
use tokio::sync::watch;

use crate::app_env::ImportedEnv;
use crate::interrupted_swaps::{confirm_swaps, rename_as, SwapIntent};
use crate::js_engine::JsEngine;
use crate::manifest_index_stub::{
    is_core_app, is_routable_version, require_core_root, KeepRule, ManifestEntry, ManifestIndex,
    ManifestOwner,
};
use crate::manifest_loader::{
    clear_persisted_default_version, infer_entrypoint, load_after_removal,
    load_worker_manifest_with_name_fallback, read_persisted_routing_policies, refuse_outside_links,
    refuse_package_claims, refuse_unsupported, release_on_disk,
    reload_persisted_default_versions_except, reload_routing_policies_for_rescan,
    scan_worker_manifests, settle_claims,
};
use crate::observability::{
    OperationalEventInput, OperationalEventLevel, OperationalEventSource, OperationalStore,
};
use crate::version_dir::{self, DirError};

/// Compressed package cap for admin deploy and project upload/download.
/// Framework artifacts such as Next.js standalone routinely exceed the
/// request-path default while still remaining bounded operational payloads.
pub const MAX_DEPLOY_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DEPLOY_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DEPLOY_ENTRIES: usize = 50_000;
/// Revision state persisted INSIDE the worker version directory, so it travels
/// with the atomic swap and survives restart/rescan on the PVC. The first line
/// remains the draft CAS revision; an optional second line marks a public
/// version as staged until promote.
pub(crate) const REVISION_FILE: &str = ".edger-revision";
const STAGED_REVISION_LINE: &str = "staged=true";

#[derive(Debug)]
struct RevisionMarker {
    revision: String,
    staged: bool,
}

/// The text of a marker of the version in `dir`, or `None` when there is none.
/// A link is not followed: it is a marker that cannot be read (EDG-41).
fn read_marker(dir: &Path, name: &str) -> std::io::Result<Option<String>> {
    match version_dir::open_version_dir(dir).and_then(|dir| read_marker_in(&dir, name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        raw => raw.map(Some),
    }
}

fn read_marker_in(dir: &OwnedFd, name: &str) -> std::io::Result<String> {
    let mut raw = String::new();
    version_dir::open_file(dir, name.as_ref())
        .map_err(DirError::into_io)?
        .read_to_string(&mut raw)?;
    Ok(raw)
}

fn marker_unreadable(marker: &str, path: &Path, error: std::io::Error) -> CoreError {
    deploy_io(format!(
        "failed to read {marker} marker {}: {error}",
        path.display()
    ))
}

fn read_revision_marker(dir: &Path) -> Result<Option<RevisionMarker>, CoreError> {
    let path = dir.join(REVISION_FILE);
    let Some(raw) = read_marker(dir, REVISION_FILE)
        .map_err(|error| marker_unreadable("revision", &path, error))?
    else {
        return Ok(None);
    };
    parse_revision_marker(&raw, &path)
}

fn parse_revision_marker(raw: &str, path: &Path) -> Result<Option<RevisionMarker>, CoreError> {
    let mut lines = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(revision) = lines.next() else {
        return Ok(None);
    };
    if revision == STAGED_REVISION_LINE {
        return Err(CoreError::new(
            "DEPLOY_REVISION_INVALID",
            format!("revision marker {} has no revision", path.display()),
        ));
    }
    Ok(Some(RevisionMarker {
        revision: revision.to_string(),
        staged: lines.any(|line| line == STAGED_REVISION_LINE),
    }))
}

fn revision_marker_contents(revision: &str, staged: bool) -> String {
    if staged {
        format!("{revision}\n{STAGED_REVISION_LINE}\n")
    } else {
        format!("{revision}\n")
    }
}

fn publish_revision_marker(dir: &OwnedFd, revision: &str, staged: bool) -> Result<(), CoreError> {
    let contents = revision_marker_contents(revision, staged);
    version_dir::publish_file(dir, REVISION_FILE, &contents)
        .map_err(|err| deploy_io(format!("failed to publish revision marker: {err}")))
}

fn open_marker_dir(dir: &Path) -> Result<OwnedFd, CoreError> {
    version_dir::open_version_dir(dir)
        .map_err(|error| deploy_io(format!("failed to open {}: {error}", dir.display())))
}

/// Current revision of an installed worker version, if it was installed by a
/// revision-aware deploy. Missing/empty means the target predates tracking.
pub(crate) fn worker_revision(dir: &Path) -> Option<String> {
    read_revision_marker(dir)
        .ok()
        .flatten()
        .map(|marker| marker.revision)
}

pub(crate) fn worker_is_staged(dir: &Path) -> Result<bool, CoreError> {
    read_revision_marker(dir).map(|marker| marker.is_some_and(|marker| marker.staged))
}

pub(crate) fn clear_worker_staged(dir: &Path) -> Result<(), CoreError> {
    let Some(marker) = read_revision_marker(dir)? else {
        return Ok(());
    };
    if !marker.staged {
        return Ok(());
    }
    publish_revision_marker(&open_marker_dir(dir)?, &marker.revision, false)
}

/// EDG-21: the persisted enable/disable toggle for a worker version. It lives
/// inside the version dir next to `.edger-revision`, so it travels with the
/// atomic swap, survives restart/rescan on the PVC, goes with the version in
/// the state export and disappears with the version on delete. A separate
/// file (not a line in `.edger-revision`) because versions without a revision
/// marker (dev dirs from `RUNTIME_WORKER_DIRS`, legacy installs) must be able
/// to carry a toggle without inventing a CAS revision.
pub(crate) const ENABLED_FILE: &str = ".edger-enabled";
const ENABLED_TRUE_LINE: &str = "enabled=true";
const ENABLED_FALSE_LINE: &str = "enabled=false";
/// EDG-24: the release marker is EdgeR state inside the version dir (the
/// version's `release` command already ran), never package content or user
/// file content: a name reserved for the marker (the file itself or a temp
/// name from a concurrent write).
pub(crate) const RELEASE_FILE: &str = ".edger-release";

/// The operator's last explicit enable/disable choice for a version, if the
/// version dir carries a marker. `None` = no persisted toggle (the manifest
/// value applies); a malformed marker is ignored with a warning so a bad file
/// cannot take the version down.
pub(crate) fn read_enabled_override(dir: &Path) -> Result<Option<bool>, CoreError> {
    let path = dir.join(ENABLED_FILE);
    let Some(raw) = read_marker(dir, ENABLED_FILE)
        .map_err(|error| marker_unreadable("enabled", &path, error))?
    else {
        return Ok(None);
    };
    Ok(match raw.trim() {
        ENABLED_TRUE_LINE => Some(true),
        ENABLED_FALSE_LINE => Some(false),
        "" => None,
        _ => {
            tracing::warn!(
                path = %path.display(),
                "ignoring malformed enabled marker; the manifest value applies"
            );
            None
        }
    })
}

/// Writes the toggle for one version. The caller holds the version's mutation
/// slot; the write uses the same durable pattern as the default-version
/// pointer: temp file, fsync, atomic rename, directory sync.
pub(crate) fn write_enabled_marker(dir: &Path, enabled: bool) -> Result<(), CoreError> {
    let line = if enabled {
        ENABLED_TRUE_LINE
    } else {
        ENABLED_FALSE_LINE
    };
    version_dir::publish_file(&open_marker_dir(dir)?, ENABLED_FILE, &format!("{line}\n")).map_err(
        |error| {
            deploy_io(format!(
                "failed to publish enabled marker {}: {error}",
                dir.join(ENABLED_FILE).display()
            ))
        },
    )
}

/// Removes a persisted toggle (the rollback of a write the operation had to
/// undo). A missing marker is already the desired state.
pub(crate) fn remove_enabled_marker(dir: &Path) -> Result<(), CoreError> {
    let removed = version_dir::open_version_dir(dir).and_then(|dir| {
        rustix::fs::unlinkat(&dir, ENABLED_FILE, rustix::fs::AtFlags::empty())?;
        version_dir::sync_dir(&dir);
        Ok(())
    });
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(deploy_io(format!(
            "failed to remove enabled marker {}: {error}",
            dir.join(ENABLED_FILE).display()
        ))),
        _ => Ok(()),
    }
}

// EDG-24 (emenda 3): Unicode case folding for the reserved-name
// comparison. APFS (macOS) is case-insensitive AND maps Unicode
// case-equivalent characters onto the same file (long s U+017F
// identifies the same file as ASCII `s`; Kelvin K U+212A, as `k`), and
// `to_ascii_lowercase()` does not catch those. Double case folding (upper
// then lower) normalizes them: `\u{17F}` -> `S` -> `s`. The reserved names
// are ASCII, and on APFS (which normalizes by NFD, not by compatibility)
// a sequence matches them only through case folding, so the fold is the
// exact rule; on Linux it is conservative.
pub(crate) fn fold_reserved_name(name: &str) -> String {
    name.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

/// The enabled toggle is operator state, never package content or user file
/// content: a name reserved for the marker (the file itself or a temp name
/// from a concurrent write). EDG-24 (G2/G3): the comparison uses Unicode
/// case folding (see `fold_reserved_name`).
pub(crate) fn is_enabled_marker_name(file_name: &str) -> bool {
    let folded = fold_reserved_name(file_name);
    folded == ENABLED_FILE || (folded.starts_with(".edger-enabled-") && folded.ends_with(".tmp"))
}

/// A file of EdgeR in the root of a version, which nobody writes or removes as a file
/// of the app.
pub(crate) fn is_marker_name(file_name: &str) -> bool {
    is_enabled_marker_name(file_name)
        || is_release_marker_name(file_name)
        || crate::app_env::is_env_file_name(file_name)
}

/// EDG-24: the release marker is operator state (EdgeR ran the version's
/// `release` command), never package content or user file content: a name
/// reserved for the marker (the file itself or a temp name from a
/// concurrent write). Case folding, same rule as the enabled marker.
pub(crate) fn is_release_marker_name(file_name: &str) -> bool {
    let folded = fold_reserved_name(file_name);
    folded == RELEASE_FILE || (folded.starts_with(".edger-release-") && folded.ends_with(".tmp"))
}

/// EDG-21: drop a shipped toggle from a freshly installed version dir BEFORE
/// the version can route. A package that carries `.edger-enabled` (for
/// example a re-zip of a deployed version) would otherwise activate the
/// version before release and the health check, and survive a restart as
/// enabled on the older-cPanel branch where the activation is not persisted.
/// The marker, any marker temp file and a marker directory are removed; a
/// dir without them is a no-op.
pub(crate) fn purge_enabled_marker(dir: &Path) -> Result<(), CoreError> {
    purge_marker(dir, ENABLED_FILE, is_enabled_marker_name)
}

/// EDG-24 (G2): the name rule is case-insensitive, so the purge sweeps the dir
/// for ANY case variant: on APFS/Windows a shipped `.EDGER-ENABLED` IS the
/// marker, and on a case-sensitive filesystem it is a distinct file that would
/// otherwise survive and act as the marker there. A temp name must be a file: a
/// directory under it is an error and the install rolls back.
pub(crate) fn purge_marker(
    dir: &Path,
    marker: &str,
    is_marker_name: fn(&str) -> bool,
) -> Result<(), CoreError> {
    let version = open_marker_dir(dir)?;
    let shipped = version_dir::open_beneath(&version, Path::new(""), version_dir::READ_DIR)
        .map_err(DirError::into_io)
        .and_then(|dir| version_dir::names(&dir))
        .unwrap_or_default();
    for name in shipped {
        let Some(text) = name.to_str().filter(|text| is_marker_name(text)) else {
            continue;
        };
        let removed = if fold_reserved_name(text) == marker {
            version_dir::remove_entry(&version, &name)
        } else {
            rustix::fs::unlinkat(&version, &name, rustix::fs::AtFlags::empty()).map_err(Into::into)
        };
        removed.map_err(|err| {
            deploy_io(format!(
                "failed to remove shipped marker {}: {err}",
                dir.join(&name).display()
            ))
        })?;
    }
    version_dir::sync_dir(&version);
    Ok(())
}

/// EDG-24: drop a shipped release marker from a freshly installed version
/// dir BEFORE the version can route. A package that carries `.edger-release`
/// (even nested under the single wrapper folder that `package_root`
/// unwraps) would otherwise make the release command look already run for
/// the fresh version: the deploy would report `release: completed` without
/// executing anything, and a later root-declared release would be skipped.
/// The marker, any marker temp file and a marker directory are removed; a
/// dir without them is a no-op.
pub(crate) fn purge_release_marker(dir: &Path) -> Result<(), CoreError> {
    purge_marker(dir, RELEASE_FILE, is_release_marker_name)
}

/// The release command of the version in `dir` already succeeded. A link says
/// nothing (EDG-41), as a marker that cannot be reached.
fn has_release_marker(dir: &Path) -> bool {
    version_dir::open_version_dir(dir).is_ok_and(|dir| {
        matches!(
            version_dir::entry_kind(&dir, RELEASE_FILE.as_ref()),
            Ok(Some(_))
        )
    })
}

/// Marca `name@version` como "mutação em andamento" durante a TRANSAÇÃO
/// inteira da operação que mexe no diretório do worker — install
/// (check→swap→release→health→commit/rollback), delete e upload de files.
/// O arquivo de revisão sozinho não é CAS, e um lock só até o swap também
/// não basta: o req A pode trocar o diretório, liberar, e — enquanto roda
/// release/health — um DELETE responder sucesso ou um upload mutar o
/// candidato; o ROLLBACK de A então ressuscitaria/clobberia o resultado.
/// O slot vive na operação (RAII) e cobre todos os desfechos.
#[derive(Debug)]
pub(crate) struct WorkerMutationSlot {
    key: String,
}

impl WorkerMutationSlot {
    /// `true` when this slot is the one `claim_worker_mutation_slot(root,
    /// name, version)` would return for the same version. Callers that already
    /// hold the slot (the install transaction) hand it to
    /// `persist_worker_enabled`, which must not re-claim a slot it owns.
    pub(crate) fn covers(&self, root: &Path, name: &str, version: &str) -> bool {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.key == format!("{}|{name}@{version}", root.display())
    }
}

/// Plano de mutações (D36): slots por versão + a flag de export de estado.
/// Um Mutex só: o export só pode começar sem mutações em curso, e enquanto a
/// flag está marcada, mutação nova falha com `STATE_EXPORT_IN_PROGRESS`.
#[derive(Debug, Default)]
struct MutationPlane {
    in_flight: HashSet<String>,
    exporting: bool,
}

static MUTATION_PLANE: LazyLock<Mutex<MutationPlane>> =
    LazyLock::new(|| Mutex::new(MutationPlane::default()));

/// Test-binary lock (D36): the plane above is process-global, so every unit
/// test that claims a slot or holds the export flag must serialize with
/// every other such test in the same binary; in parallel they would turn
/// each other's claims into `STATE_EXPORT_IN_PROGRESS` / `STATE_BUSY`.
/// Async tests take `lock().await`; sync tests take `blocking_lock()` as
/// the first statement of the body, outside any runtime (the same pattern
/// as `state_export::tests::TEST_BUILD_LOCK`).
#[cfg(test)]
pub(crate) static TEST_MUTATION_PLANE_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

pub(crate) fn claim_worker_mutation_slot(
    root: &Path,
    name: &str,
    version: &str,
) -> Result<WorkerMutationSlot, CoreError> {
    // O root entra na chave (stores diferentes não competem) e é
    // CANONICALIZADO: quem chama ora traz o caminho cru do install_root, ora
    // o canônico do resolve — em macOS /var e /private/var são o mesmo lugar
    // e chaves distintas quebrariam a exclusão mútua.
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let key = format!("{}|{name}@{version}", root.display());
    let mut plane = MUTATION_PLANE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if plane.exporting {
        return Err(CoreError::new(
            "STATE_EXPORT_IN_PROGRESS",
            format!(
                "a state export is in progress; {name}@{version} can only be mutated after it finishes"
            ),
        ));
    }
    if !plane.in_flight.insert(key.clone()) {
        return Err(CoreError::new(
            "DEPLOY_IN_PROGRESS",
            format!("another mutation of {name}@{version} is in flight; retry after it settles"),
        ));
    }
    Ok(WorkerMutationSlot { key })
}

impl Drop for WorkerMutationSlot {
    fn drop(&mut self) {
        MUTATION_PLANE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
            .remove(&self.key);
    }
}

/// Export de estado em curso (D36): enquanto o guard vive, as mutações novas
/// falham com `STATE_EXPORT_IN_PROGRESS`; o `Drop` devolve o plano ao
/// normal.
#[derive(Debug)]
pub(crate) struct StateExportGuard;

impl Drop for StateExportGuard {
    fn drop(&mut self) {
        MUTATION_PLANE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .exporting = false;
    }
}

/// Inicia um export de estado (D36): espera (poll curto, SEM segurar o
/// mutex) até o plano ficar sem mutações em curso e só então marca
/// `exporting`. No timeout, `STATE_BUSY`. O limite vem do caller (30 s na
/// rota; curto nos testes).
pub(crate) async fn begin_state_export(timeout: Duration) -> Result<StateExportGuard, CoreError> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let mut plane = MUTATION_PLANE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !plane.exporting && plane.in_flight.is_empty() {
                plane.exporting = true;
                return Ok(StateExportGuard);
            }
        }
        if Instant::now() >= deadline {
            return Err(CoreError::new(
                "STATE_BUSY",
                "state mutations are in flight; the export could not start within the wait limit",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Avança a revisão CAS de um diretório de worker já instalado (upload de
/// files): sem o bump, um force com a revisão antiga passaria por cima da
/// edição sem conflito. Escrita temp+rename, como o resto da persistência.
pub(crate) fn bump_worker_revision(dir: &OwnedFd) -> Result<String, CoreError> {
    bump_worker_revision_to(dir, &uuid::Uuid::new_v4().to_string())
}

/// Publishes a revision chosen before the files were written, so an
/// interrupted upload can tell the revision it was going to write (EDG-195).
pub(crate) fn bump_worker_revision_to(dir: &OwnedFd, revision: &str) -> Result<String, CoreError> {
    let path = Path::new(REVISION_FILE);
    let current = match read_marker_in(dir, REVISION_FILE) {
        Ok(raw) => parse_revision_marker(&raw, path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(marker_unreadable("revision", path, error)),
    };
    publish_revision_marker(dir, revision, current.is_some_and(|marker| marker.staged))?;
    Ok(revision.to_owned())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledWorker {
    pub name: String,
    pub version: String,
    pub visibility: WorkerVisibility,
    /// The app, as `/<name>`, or as `//<host>/` when it answers only at its own
    /// host. `address` is where this version answers.
    pub url: String,
    /// (EDG-204) As in the list of workers.
    pub address: Option<AppAddress>,
    pub kind: String,
    pub source: String,
    pub origin: WorkerOrigin,
    pub release: String,
    pub health: String,
    pub activation: String,
    /// (EDG-12) `"scheduled"` when the install left the version active and
    /// its `minProcesses` floor prewarm was queued in the background;
    /// `"not_configured"` when the version is inactive, has
    /// `minProcesses == 0`, or uses a backend without a process.
    pub prewarm: String,
    pub default_version: String,
    pub revision: String,
    pub staged: bool,
    /// (EDG-98) The versions this install turned off because the default
    /// changed, sorted by semver.
    pub retired: Vec<String>,
    /// (EDG-98) Error code when that retention failed (the install stands).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retire_error: Option<String>,
    /// (EDG-222) Old versions that leave the disk in the background.
    pub removing: Vec<String>,
    /// (EDG-60) What happened to the `.env` of the package, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<ImportedEnv>,
}

#[derive(Debug)]
pub struct InstallTransaction {
    pub installed: InstalledWorker,
    replacement: Option<ReplacementBackup>,
    /// Mantém o name@version reservado até commit/rollback (RAII).
    _slot: WorkerMutationSlot,
}

#[derive(Debug)]
struct ReplacementBackup {
    path: PathBuf,
    manifest: WorkerManifest,
    entry: Box<ManifestEntry>,
}

impl InstallTransaction {
    /// The mutation slot the transaction holds for its version (RAII until
    /// commit/rollback); `persist_worker_enabled` uses it to skip re-claiming
    /// the slot of the version just installed.
    pub(crate) fn mutation_slot(&self) -> &WorkerMutationSlot {
        &self._slot
    }

    pub fn replaced_existing(&self) -> bool {
        self.replacement.is_some()
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedWorker {
    pub name: String,
    pub versions: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RescanReport {
    pub dry_run: bool,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: usize,
}

/// Extract a zip package into the configured worker root, validate it with the
/// same rules as boot loading, then atomically install or replace it. A refusal
/// speaks of the files of the package, never of the directory where they were
/// looked at (EDG-191).
pub fn install_worker_from_zip(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    bytes: &[u8],
    package_name_hint: Option<&str>,
    force: bool,
    staged: bool,
    expected_revision: Option<&str>,
) -> Result<InstallTransaction, CoreError> {
    let mut staging_dirs = Vec::new();
    install_worker_from_zip_inner(
        index,
        principal,
        bytes,
        package_name_hint,
        force,
        staged,
        expected_revision,
        &mut staging_dirs,
    )
    .map_err(|mut error| {
        error.message = without_staging_dirs(error.message, &staging_dirs);
        error
    })
}

/// `manifest.yaml` for `<staging dir>/manifest.yaml`. The whole path of each
/// directory is compared, because it can have a space in it and the package can
/// have a text that looks like one.
fn without_staging_dirs(message: String, staging_dirs: &[PathBuf]) -> String {
    staging_dirs.iter().fold(message, |message, dir| {
        let dir = dir.display().to_string();
        message
            .replace(&format!("{dir}/"), "")
            .replace(&dir, "the package")
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectionWarning {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectedPackage {
    pub name: String,
    pub version: String,
    pub namespace: Option<String>,
    pub kind: String,
    pub adapter: Option<String>,
    pub entrypoint: Option<String>,
    pub base: Option<String>,
    pub hosts: Vec<String>,
    /// (EDG-221) Where a visit would reach the version, by the rule of
    /// `address` in the list; `None` when none does.
    pub address: Option<AppAddress>,
    pub visibility: WorkerVisibility,
    pub files: usize,
    pub expanded_bytes: u64,
    pub current_default: Option<String>,
    pub warnings: Vec<InspectionWarning>,
    /// (EDG-221) The migrations that run when the version gets the data of the
    /// app, by database; nothing off workerd.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub database_changes: Vec<edger_isolation::workerd::DatabaseChange>,
    #[serde(skip)]
    pub declared_secrets: Vec<String>,
    /// (EDG-66) `secretVersions` of the manifest.
    #[serde(skip)]
    pub secret_versions: BTreeMap<String, u32>,
}

struct StagedInspection {
    env: Option<ImportedEnv>,
    manifest: WorkerManifest,
    worker: WorkerRef,
    package_dir: PathBuf,
    files: usize,
    expanded_bytes: u64,
    _inspection: tempfile::TempDir,
}

/// The first stage of an install, shared with the inspection route (EDG-71):
/// extract into a system tempdir, load, check the credential and the claims,
/// then look at the files. No write to the install root, no slot, no event.
fn inspect_staged(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    bytes: &[u8],
    package_name_hint: Option<&str>,
    staging_dirs: &mut Vec<PathBuf>,
) -> Result<StagedInspection, CoreError> {
    let inspection = tempfile::Builder::new()
        .prefix(".edger-install-")
        .tempdir()
        .map_err(|err| deploy_io(format!("failed to create staging dir: {err}")))?;
    staging_dirs.push(inspection.path().to_path_buf());
    let (entries, expanded_bytes) =
        extract_zip_entries(bytes, inspection.path(), true, Below::Package)?;
    let package_dir = package_root(inspection.path())?;
    let manifest = load_worker_manifest_with_name_fallback(
        &package_dir,
        package_name_hint,
        index.js_engine(),
    )?;
    let worker = create_worker_ref(package_dir.clone(), manifest.clone())?;
    // EDG-107: before the key scope, so a core app always gets this answer.
    require_core_root(principal, &worker.name)?;
    // Escopo por worker da key, ANTES de qualquer efeito no root de install:
    // o nome definitivo só existe depois de inspecionar o manifest do ZIP.
    if !edger_core::principal_can_access_worker(principal, &worker.name) {
        return Err(CoreError::new(
            "FORBIDDEN",
            format!("api key is not scoped to worker: {}", worker.name),
        ));
    }
    let core = is_core_app(&worker.name);
    let origin = if core {
        WorkerOrigin::CoreOverlay
    } else {
        WorkerOrigin::User
    };
    let owner = ManifestOwner {
        principal,
        origin,
        name: &worker.name,
        version: &worker.version,
        advice: "declare name in manifest.yaml or package.json",
    };
    // EDG-24/EDG-103/EDG-109: root and staged installs included, and before any
    // write to the install root, so a refused package leaves no staging dir,
    // slot, version dir or index entry. Checked again below for the name the
    // target directory gives.
    refuse_package_claims(
        index,
        &owner,
        &package_dir,
        &package_dir,
        Some(&worker.name),
    )?;
    if !principal_can_access_optional_namespace(principal, worker.namespace.as_deref()) {
        return Err(CoreError::new(
            "FORBIDDEN",
            format!(
                "principal cannot install into namespace {}",
                worker.namespace.as_deref().unwrap_or("(root)")
            ),
        ));
    }
    // EDG-129: the files are looked at only after every refusal of the
    // credential, so a caller that may not install learns only that.
    validate_package_manifest(
        &manifest,
        &worker,
        package_dir != inspection.path()
            || package_name_hint.is_some()
            || package_declares_name(&package_dir)?,
        index.js_engine(),
    )?;
    // EDG-60: a `.env` that cannot be read is refused before any write.
    let env = crate::app_env::import(&package_dir, &worker.config, &mut EnvSettings::default())?;
    Ok(StagedInspection {
        env,
        files: entries.iter().filter(|entry| !entry.is_dir).count(),
        expanded_bytes,
        manifest,
        worker,
        package_dir,
        _inspection: inspection,
    })
}

fn refuse_disabled_or_staged(
    manifest: &WorkerManifest,
    worker: &WorkerRef,
    staged: bool,
) -> Result<(), CoreError> {
    if manifest.enabled == Some(false) {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            "package manifest is disabled (enabled: false)",
        ));
    }
    if staged && worker.config.visibility != WorkerVisibility::Public {
        return Err(CoreError::new(
            "DEPLOY_STAGED_REQUIRES_PUBLIC",
            format!(
                "worker {}@{} must be public when installed with staged=true",
                worker.name, worker.version
            ),
        ));
    }
    Ok(())
}

fn refuse_existing_version(index: &ManifestIndex, worker: &WorkerRef) -> Result<(), CoreError> {
    if index
        .worker_refs()
        .iter()
        .any(|candidate| candidate.name == worker.name && candidate.version == worker.version)
    {
        return Err(CoreError::new(
            "COLLISION",
            format!(
                "{}@{} is already installed. Deploy another version, or delete this one first.",
                worker.name, worker.version
            ),
        ));
    }
    Ok(())
}

fn refuse_target_claims(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    staged: &StagedInspection,
) -> Result<(), CoreError> {
    let core = is_core_app(&staged.worker.name);
    let root = index
        .install_root(core)
        .ok_or_else(|| CoreError::new("DEPLOY_NO_ROOT", "no worker roots configured"))?;
    let root = fs::canonicalize(&root).unwrap_or(root);
    let target = target_dir(&root, &staged.worker.name, &staged.worker.version)?;
    let origin = if core {
        WorkerOrigin::CoreOverlay
    } else {
        WorkerOrigin::User
    };
    let owner = ManifestOwner {
        principal,
        origin,
        name: &staged.worker.name,
        version: &staged.worker.version,
        advice: "declare name in manifest.yaml or package.json",
    };
    refuse_package_claims(index, &owner, &staged.package_dir, &target, None)
}

pub fn inspect_package(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    bytes: &[u8],
    package_name_hint: Option<&str>,
    staged_flag: bool,
    data_root: Option<&Path>,
) -> Result<InspectedPackage, CoreError> {
    let mut staging_dirs = Vec::new();
    inspect_package_inner(
        index,
        principal,
        bytes,
        package_name_hint,
        staged_flag,
        data_root,
        &mut staging_dirs,
    )
    .map_err(|mut error| {
        error.message = without_staging_dirs(error.message, &staging_dirs);
        error
    })
}

fn inspect_package_inner(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    bytes: &[u8],
    package_name_hint: Option<&str>,
    staged_flag: bool,
    data_root: Option<&Path>,
    staging_dirs: &mut Vec<PathBuf>,
) -> Result<InspectedPackage, CoreError> {
    let package_name_hint = package_name_hint.and_then(package_name_from_hint);
    let staged = inspect_staged(
        index,
        principal,
        bytes,
        package_name_hint.as_deref(),
        staging_dirs,
    )?;
    refuse_disabled_or_staged(&staged.manifest, &staged.worker, staged_flag)?;
    refuse_existing_version(index, &staged.worker)?;
    refuse_target_claims(index, principal, &staged)?;
    let current_default = index
        .resolve_public_worker(&staged.worker.name, None)
        .ok()
        .map(|resolved| resolved.version);
    let mut warnings = Vec::new();
    if package_name_hint.is_some() && !package_declares_name(&staged.package_dir).unwrap_or(false) {
        warnings.push(InspectionWarning {
            code: "NAME_FROM_FILE".into(),
            message: "the package name came from the zip file name".into(),
            names: None,
        });
    }
    if staged.manifest.version.is_none() {
        warnings.push(InspectionWarning {
            code: "VERSION_LATEST".into(),
            message: "no version was declared; the version is latest".into(),
            names: None,
        });
    }
    if staged
        .worker
        .config
        .release_command
        .as_deref()
        .is_some_and(|command| !command.trim().is_empty())
    {
        warnings.push(InspectionWarning {
            code: "RUNS_RELEASE".into(),
            message: "the package declares a release command".into(),
            names: None,
        });
    }
    if let Some(env) = &staged.env {
        warnings.push(InspectionWarning {
            code: "ENV_FILE".into(),
            message: "the package has a .env: the names that have no value yet become variables of this version, and the file is not kept".into(),
            names: Some(env.imported.clone()),
        });
    }
    let served = !staged_flag && index.would_be_public_default(&staged.worker);
    if served {
        warnings.push(InspectionWarning {
            code: "REPLACES_DEFAULT".into(),
            message: "this version becomes the one served at the unversioned address".into(),
            names: None,
        });
    }
    Ok(InspectedPackage {
        name: staged.worker.name.clone(),
        version: staged.worker.version.clone(),
        namespace: staged.worker.namespace.clone(),
        kind: kind_label(&staged.worker.kind),
        adapter: staged
            .worker
            .config
            .fullstack
            .as_ref()
            .map(|fullstack| fullstack.adapter.clone()),
        entrypoint: staged.worker.config.entrypoint.clone(),
        base: staged.manifest.base.clone(),
        hosts: staged.worker.config.hosts.clone(),
        address: index.address_after_install(&staged.worker, &staged.manifest, served),
        visibility: staged.worker.config.visibility,
        files: staged.files,
        expanded_bytes: staged.expanded_bytes,
        current_default,
        warnings,
        database_changes: data_root
            .map(|root| index.js_engine().database_changes(&staged.worker, root))
            .unwrap_or_default(),
        declared_secrets: staged.worker.config.secrets.clone(),
        secret_versions: staged.worker.config.secret_versions.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
fn install_worker_from_zip_inner(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    bytes: &[u8],
    package_name_hint: Option<&str>,
    force: bool,
    staged: bool,
    expected_revision: Option<&str>,
    staging_dirs: &mut Vec<PathBuf>,
) -> Result<InstallTransaction, CoreError> {
    let package_name_hint = package_name_hint.and_then(package_name_from_hint);
    let staged_inspection = inspect_staged(
        index,
        principal,
        bytes,
        package_name_hint.as_deref(),
        staging_dirs,
    )?;
    let core = is_core_app(&staged_inspection.worker.name);
    let root = install_root(index, core)?;
    let staging = tempfile::Builder::new()
        .prefix(".edger-install-")
        .tempdir_in(&root)
        .map_err(|err| deploy_io(format!("failed to create staging dir: {err}")))?;
    staging_dirs.push(staging.path().to_path_buf());
    extract_zip(bytes, staging.path(), true)?;
    let package_dir = package_root(staging.path())?;

    let mut manifest = load_worker_manifest_with_name_fallback(
        &package_dir,
        package_name_hint.as_deref(),
        index.js_engine(),
    )?;
    let worker = create_worker_ref(package_dir.clone(), manifest.clone())?;
    refuse_disabled_or_staged(&manifest, &worker, staged)?;
    let origin = if core {
        WorkerOrigin::CoreOverlay
    } else {
        WorkerOrigin::User
    };
    let owner = ManifestOwner {
        principal,
        origin,
        name: &worker.name,
        version: &worker.version,
        advice: "declare name in manifest.yaml or package.json",
    };

    // EDG-60: before the assets are looked at, so that nothing is made of the
    // `.env`. An app keeps the choices of its operator in the next version: the
    // replaced one, or the one that answers its address.
    crate::app_env::purge(&package_dir)?;
    let previous = index.worker_refs().into_iter();
    let previous = previous
        .filter(|other| force && other.name == worker.name)
        .find(|other| other.version == worker.version)
        .or_else(|| index.resolve_public_worker(&worker.name, None).ok());
    let settings = match previous {
        Some(previous) => crate::app_env::inherited(&previous.dir, &worker.config)?,
        None => EnvSettings::default(),
    };
    let env = crate::app_env::import_into(&package_dir, &worker.config, settings)?;

    // EDG-4: fingerprinted assets are immutable per version — generate their
    // .br/.gz variants here, inside staging, so they travel with the atomic
    // swap and a rollback removes them together with the target. The
    // function never fails the deploy: files that cannot be compressed are
    // skipped and keep the real-time compression layer.
    let precompress = edger_isolation::precompress::precompress_worker_assets(
        &package_dir,
        &worker.kind,
        &worker.config,
        MAX_DEPLOY_EXPANDED_BYTES,
    );
    if precompress.variants_generated > 0 {
        tracing::info!(
            worker = %worker.name,
            version = %worker.version,
            eligible_files = precompress.eligible_files,
            variants = precompress.variants_generated,
            existing = precompress.variants_existing,
            bytes = precompress.generated_bytes,
            "deploy: pre-compressed immutable assets at deploy time"
        );
    }
    if precompress.budget_exhausted {
        tracing::warn!(
            worker = %worker.name,
            version = %worker.version,
            budget_bytes = MAX_DEPLOY_EXPANDED_BYTES,
            generated_bytes = precompress.generated_bytes,
            "deploy: pre-compression budget exhausted; remaining assets use real-time compression"
        );
    }

    // Grava a revisão nova DENTRO do pacote antes do swap: ela viaja junto na
    // troca atômica e passa a ser a verdade da versão instalada.
    let revision = uuid::Uuid::new_v4().to_string();
    publish_revision_marker(&open_marker_dir(&package_dir)?, &revision, staged)?;

    // Daqui até o swap/index é seção crítica por name@version: a comparação de
    // revisão só vale se nenhum outro install do mesmo alvo entrelaçar — e a
    // reserva precisa durar até o commit/rollback lá no handler (via RAII).
    let slot = claim_worker_mutation_slot(&root, &worker.name, &worker.version)?;

    let existing = index
        .worker_refs()
        .into_iter()
        .find(|candidate| candidate.name == worker.name && candidate.version == worker.version);
    if !force {
        refuse_existing_version(index, &worker)?;
    }
    if force && existing.is_none() {
        return Err(CoreError::new(
            "DEPLOY_FORCE_TARGET_REQUIRED",
            format!(
                "force install requires an existing internal worker {}@{}",
                worker.name, worker.version
            ),
        ));
    }

    let mut replacement = None;
    let target = if let Some(existing) = existing {
        let info = index
            .admin_workers()
            .into_iter()
            .find(|candidate| {
                candidate.name == existing.name
                    && candidate.version == existing.version
                    && Path::new(&candidate.source) == existing.dir
            })
            .ok_or_else(|| {
                CoreError::new("DEPLOY_INTERNAL", "replacement worker metadata is missing")
            })?;
        if info.origin == WorkerOrigin::CoreBundled {
            return Err(CoreError::new(
                "CORE_BUNDLED_IMMUTABLE",
                format!(
                    "bundled core worker {}@{} cannot be replaced",
                    worker.name, worker.version
                ),
            ));
        }
        if existing.config.visibility != WorkerVisibility::Internal {
            return Err(CoreError::new(
                "DEPLOY_PUBLIC_VERSION_IMMUTABLE",
                format!(
                    "public worker {}@{} is immutable; install a new public version and promote it",
                    worker.name, worker.version
                ),
            ));
        }
        if existing.config.visibility != worker.config.visibility {
            return Err(CoreError::new(
                "DEPLOY_VISIBILITY_IMMUTABLE",
                format!(
                    "worker {}@{} visibility cannot change during force install",
                    worker.name, worker.version
                ),
            ));
        }
        // CAS do canal draft, DEPOIS das imutabilidades: só chega aqui alvo
        // internal legítimo. Sem revisão esperada não é compare-and-swap, e
        // dois autosaves concorrentes publicariam o mais velho por último.
        let Some(expected) = expected_revision else {
            return Err(CoreError::new(
                "DEPLOY_REVISION_REQUIRED",
                format!(
                    "force install is a compare-and-swap: send x-edger-expected-revision; the current revision of {}@{} is {}",
                    worker.name,
                    worker.version,
                    worker_revision(&existing.dir).unwrap_or_else(|| "unknown".into()),
                ),
            ));
        };
        let Some(current_revision) = worker_revision(&existing.dir) else {
            return Err(CoreError::new(
                "DEPLOY_REVISION_UNKNOWN",
                format!(
                    "worker {}@{} predates revision tracking; delete it and install the draft again",
                    worker.name, worker.version
                ),
            ));
        };
        if expected != current_revision {
            return Err(CoreError::new(
                "DEPLOY_REVISION_STALE",
                format!(
                    "stale draft write for {}@{}: expected revision {expected}, current is {current_revision}",
                    worker.name, worker.version
                ),
            ));
        }
        let target = existing.dir.clone();
        // O índice guarda o dir como o scan o viu (RUNTIME_WORKER_DIRS aceita
        // path relativo ou com symlink), mas `root` chega canonicalizado —
        // comparar cru contra canônico recusava TODO replacement legítimo.
        let canonical_target = fs::canonicalize(&target)
            .map_err(|err| deploy_io(format!("replacement target unavailable: {err}")))?;
        if !canonical_target.starts_with(&root) {
            return Err(CoreError::new(
                "DEPLOY_TARGET_MISMATCH",
                "replacement target is outside the configured worker root",
            ));
        }
        refuse_package_claims(index, &owner, &package_dir, &target, None)?;
        let previous_manifest = load_worker_manifest_with_name_fallback(
            &target,
            Some(&worker.name),
            index.js_engine(),
        )?;
        let backup = swap_path_for(&target, SwapIntent::Previous)?;
        fs::rename(&target, &backup)
            .map_err(|err| deploy_io(format!("failed to stage current deployment: {err}")))?;
        if let Err(error) = fs::rename(&package_dir, &target) {
            let _ = fs::rename(&backup, &target);
            return Err(deploy_io(format!(
                "failed to swap replacement package into place: {error}"
            )));
        }
        // EDG-21: um toggle de operador que viaja no pacote não é conteúdo
        // do worker — cai antes da versão poder rotar (o insert força
        // `enabled: false` e um marcador `enabled=true` sobrevivente
        // reativaria a versão no boot).
        if let Err(error) = purge_enabled_marker(&target) {
            undo_replacement(&backup, &target);
            return Err(error);
        }
        // EDG-24 (F3): o marcador de release é estado do EdgeR — um
        // `.edger-release` que viaja no pacote (mesmo desembrulhado na raiz
        // efetiva) não pode suprimir a execução do release da versão nova.
        if let Err(error) = purge_release_marker(&target) {
            undo_replacement(&backup, &target);
            return Err(error);
        }
        manifest.enabled = Some(false);
        let previous_entry =
            match index.replace_installed(target.clone(), manifest.clone(), info.origin) {
                Ok(entry) => entry,
                Err(error) => {
                    undo_replacement(&backup, &target);
                    return Err(error);
                }
            };
        replacement = Some(ReplacementBackup {
            path: backup,
            manifest: previous_manifest,
            entry: Box::new(previous_entry),
        });
        target
    } else {
        let target = target_dir(&root, &worker.name, &worker.version)?;
        refuse_package_claims(index, &owner, &package_dir, &target, None)?;
        fs::rename(&package_dir, &target)
            .map_err(|err| deploy_io(format!("failed to move package into place: {err}")))?;
        // EDG-21: mesmo motivo do ramo de replace acima — o marcador do
        // pacote não pode ativar a versão antes do release e do health
        // check (nem sobreviver ao boot no ramo cPanel mais antigo).
        if let Err(error) = purge_enabled_marker(&target) {
            let _ = version_dir::remove_tree(&target);
            return Err(error);
        }
        // EDG-24 (F3): mesmo motivo para o marcador de release — a resposta
        // `release: completed` tem que corresponder a uma execução real.
        if let Err(error) = purge_release_marker(&target) {
            let _ = version_dir::remove_tree(&target);
            return Err(error);
        }
        manifest.enabled = Some(false);
        #[cfg(test)]
        if let Some(hook) = index.take_install_before_insert_hook() {
            hook(index);
        }
        let mut mutable_index = index.clone();
        if let Err(error) = mutable_index.insert_installed(target.clone(), manifest.clone(), origin)
        {
            let _ = version_dir::remove_tree(&target);
            return Err(error);
        }
        target
    };

    Ok(InstallTransaction {
        installed: InstalledWorker {
            url: format!("/{}", worker.name),
            address: None,
            kind: kind_label(&worker.kind),
            visibility: worker.config.visibility,
            name: worker.name,
            version: worker.version,
            source: target.display().to_string(),
            origin,
            release: "pending".into(),
            health: "pending".into(),
            activation: "indexed".into(),
            prewarm: "not_configured".into(),
            default_version: String::new(),
            revision,
            staged,
            retired: Vec::new(),
            retire_error: None,
            removing: Vec::new(),
            env,
        },
        replacement,
        _slot: slot,
    })
}

/// The install is approved: from here on the next start keeps the new version. An
/// error leaves the previous one as the version to put back, for the rollback.
pub fn confirm_install(transaction: &mut InstallTransaction) -> Result<(), CoreError> {
    let swap = transaction.replacement.as_mut().map(|swap| &mut swap.path);
    confirm_swaps(Path::new(&transaction.installed.source), swap).map_err(|error| {
        deploy_io(format!(
            "failed to confirm {}@{}: {error}",
            transaction.installed.name, transaction.installed.version
        ))
    })
}

/// After [`confirm_install`].
pub fn commit_install(index: &ManifestIndex, transaction: InstallTransaction) -> InstalledWorker {
    if let Some(replacement) = &transaction.replacement {
        // From here on the replaced version does not come back: what only it
        // declared is free, even if its files cannot be removed.
        let installed = &transaction.installed;
        settle_claims(
            index,
            &installed.name,
            &installed.version,
            Path::new(&installed.source),
        );
        discard(&replacement.path);
    }
    transaction.installed
}

/// Removes files that an operation already moved out of their place. The
/// operation is done either way, so what cannot be removed is for the operator
/// to look at, not an error of the operation (EDG-182).
fn discard(path: &Path) {
    if let Err(error) = version_dir::remove_tree(path) {
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "files of a version that is not in use could not be removed; nothing reads them, remove them by hand"
        );
    }
}

/// [`put_back`] for an install that is already failing with another error.
fn undo_replacement(backup: &Path, target: &Path) {
    match put_back(backup, target) {
        Ok(rejected) => discard(&rejected),
        Err(error) => tracing::error!(
            path = %target.display(),
            backup = %backup.display(),
            error = %error,
            "the previous version could not be put back after a refused replacement"
        ),
    }
}

/// Puts the previous version, kept at `backup`, back at `target`, where the
/// refused one is. The refused files leave by a rename, so that their place is
/// free even when they cannot be removed.
fn put_back(backup: &Path, target: &Path) -> Result<PathBuf, CoreError> {
    let rejected = swap_path_for(target, SwapIntent::Removed)?;
    fs::rename(target, &rejected).map_err(|error| {
        deploy_io(format!(
            "failed to stage rejected replacement {}: {error}",
            target.display()
        ))
    })?;
    if let Err(error) = fs::rename(backup, target) {
        let _ = fs::rename(&rejected, target);
        return Err(deploy_io(format!(
            "failed to restore previous deployment {}: {error}",
            target.display()
        )));
    }
    Ok(rejected)
}

pub fn rollback_install(
    index: &ManifestIndex,
    transaction: &InstallTransaction,
) -> Result<(), CoreError> {
    let target = PathBuf::from(&transaction.installed.source);
    let Some(replacement) = &transaction.replacement else {
        index.remove_worker(&transaction.installed.name, &transaction.installed.version)?;
        // Out of its place first: a refused version that stayed there would be
        // served after the next start.
        let rejected = swap_path_for(&target, SwapIntent::Removed)?;
        fs::rename(&target, &rejected).map_err(|error| {
            CoreError::new(
                "DEPLOY_ROLLBACK_FAILED",
                format!(
                    "failed to remove rejected candidate {}@{} from {}: {error}",
                    transaction.installed.name,
                    transaction.installed.version,
                    target.display()
                ),
            )
        })?;
        discard(&rejected);
        return Ok(());
    };

    // Also after a confirmation: a crash between the two renames below must find it as
    // the version to put back.
    let backup = rename_as(&replacement.path, SwapIntent::Previous).map_err(|error| {
        deploy_io(format!(
            "failed to restore previous deployment {}: {error}",
            target.display()
        ))
    })?;
    let rejected = put_back(&backup, &target)?;
    if let Err(error) = index.restore_replaced(&replacement.entry, &replacement.manifest) {
        let _ = fs::rename(&target, &backup);
        let _ = fs::rename(&rejected, &target);
        return Err(error);
    }
    discard(&rejected);
    Ok(())
}

/// `removed` is called once the versions left the index and before their
/// mutation slots are given back: nobody installed them again yet.
pub(crate) fn delete_worker_and(
    index: &ManifestIndex,
    name: &str,
    version: Option<&str>,
    old: Option<&KeepRule>,
    removed: impl FnOnce(),
) -> Result<DeletedWorker, CoreError> {
    let mut candidates = index
        .admin_workers()
        .into_iter()
        .filter(|worker| {
            worker.name == name && version.is_none_or(|version| worker.version == version)
        })
        .collect::<Vec<_>>();
    let promoted_version = index.default_version(name);
    if candidates.is_empty() {
        let target = version
            .map(|version| format!("{name}@{version}"))
            .unwrap_or_else(|| name.to_string());
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {target}"),
        ));
    }
    if candidates
        .iter()
        .any(|worker| worker.origin != WorkerOrigin::User)
    {
        return Err(CoreError::new(
            "CORE_WORKER_IMMUTABLE",
            format!("core worker {name} cannot be deleted through the admin API"),
        ));
    }
    candidates.sort_by(|left, right| left.version.cmp(&right.version));

    struct Candidate {
        info: edger_core::AdminWorkerInfo,
        manifest: WorkerManifest,
        source: PathBuf,
        tombstone: PathBuf,
    }

    let mut prepared = Vec::with_capacity(candidates.len());
    for info in candidates {
        let source = PathBuf::from(&info.source);
        let mut manifest =
            load_worker_manifest_with_name_fallback(&source, Some(&info.name), index.js_engine())?;
        manifest.enabled = Some(info.status != "disabled");
        prepared.push(Candidate {
            // Until the deletion is done it is a version to put back.
            tombstone: swap_path_for(&source, SwapIntent::Previous)?,
            info,
            manifest,
            source,
        });
    }

    // Delete disputa o MESMO slot do install/files, por candidato e em ordem
    // estável (já ordenado por versão acima): deletar no meio da transação de
    // um force responderia sucesso e o rollback do force ressuscitaria o
    // worker. Os slots vivem até o fim da função (RAII); falha em qualquer
    // claim solta os anteriores.
    let mut _slots = Vec::with_capacity(prepared.len());
    for candidate in &prepared {
        let root = candidate
            .source
            .parent()
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
        _slots.push(claim_worker_mutation_slot(
            root,
            &candidate.info.name,
            &candidate.info.version,
        )?);
    }

    fn put_files_back(prepared: &[Candidate]) {
        for candidate in prepared.iter().rev() {
            if let Err(error) = fs::rename(&candidate.tombstone, &candidate.source) {
                tracing::error!(
                    path = %candidate.source.display(),
                    backup = %candidate.tombstone.display(),
                    error = %error,
                    "a version could not be put back after a deletion that failed; the next start tries again"
                );
            }
        }
    }
    let index_again = |prepared: &[Candidate]| {
        let mut mutable_index = index.clone();
        for removed in prepared {
            let _ = mutable_index.insert_with_origin(
                removed.source.clone(),
                removed.manifest.clone(),
                removed.info.origin,
            );
        }
    };

    for index in 0..prepared.len() {
        if let Err(error) = fs::rename(&prepared[index].source, &prepared[index].tombstone) {
            put_files_back(&prepared[..index]);
            return Err(deploy_io(format!(
                "failed to stage worker deletion {}: {error}",
                prepared[index].source.display()
            )));
        }
    }

    for (removed_count, candidate) in prepared.iter().enumerate() {
        let (name, version) = (&candidate.info.name, &candidate.info.version);
        let left = match old {
            Some(rule) => index.remove_old_version(name, version, rule),
            None => index.remove_worker(name, version),
        };
        if let Err(error) = left {
            put_files_back(&prepared);
            index_again(&prepared[..removed_count]);
            return Err(error);
        }
    }
    for position in 0..prepared.len() {
        let candidate = &mut prepared[position];
        if let Err(error) = confirm_swaps(&candidate.source, Some(&mut candidate.tombstone)) {
            let message = format!(
                "failed to confirm worker deletion {}: {error}",
                candidate.source.display()
            );
            put_files_back(&prepared);
            index_again(&prepared);
            return Err(deploy_io(message));
        }
    }
    removed();

    for candidate in &prepared {
        discard(&candidate.tombstone);
    }
    if let Some(promoted_version) = promoted_version {
        if let Some(candidate) = prepared
            .iter()
            .find(|candidate| candidate.info.version == promoted_version)
        {
            clear_persisted_default_version(index, name, &candidate.source)?;
        }
    }
    Ok(DeletedWorker {
        name: name.to_string(),
        versions: prepared
            .iter()
            .map(|candidate| candidate.info.version.clone())
            .collect(),
    })
}

/// A new path in `.edger-swaps` for `target`, whose name says why it is there.
fn swap_path_for(target: &Path, intent: SwapIntent) -> Result<PathBuf, CoreError> {
    let parent = target
        .parent()
        .ok_or_else(|| deploy_io("worker target has no parent directory".into()))?;
    let folder = target
        .file_name()
        .ok_or_else(|| deploy_io("worker target has no file name".into()))?;
    let swap_root = parent.join(".edger-swaps");
    fs::create_dir_all(&swap_root)
        .map_err(|error| deploy_io(format!("failed to create swap directory: {error}")))?;
    Ok(swap_root.join(intent.name_for(folder)))
}

/// Diff workers on disk against the index; optionally apply the difference.
/// The disk is the source of truth; untouched entries keep their runtime
/// enable/disable overlay.
pub fn rescan_workers(index: &ManifestIndex, dry_run: bool) -> Result<RescanReport, CoreError> {
    let roots = index.all_roots();
    if roots.is_empty() {
        return Err(CoreError::new(
            "DEPLOY_NO_ROOT",
            "no worker roots configured for rescan",
        ));
    }

    let mut disk = Vec::new();
    let mut disk_keys = BTreeSet::new();
    for (root, origin) in roots {
        for (dir, manifest) in
            scan_worker_manifests(std::slice::from_ref(&root), index.js_engine())?
        {
            refuse_outside_links(&dir, &manifest, origin)?;
            refuse_unsupported(index.js_engine(), &dir, &manifest)?;
            let worker = create_worker_ref(dir.clone(), manifest.clone())?;
            let key = format!("{}@{}", worker.name, worker.version);
            disk_keys.insert(key.clone());
            disk.push((key, dir, manifest, origin));
        }
    }

    let indexed = index
        .admin_workers()
        .into_iter()
        .map(|worker| format!("{}@{}", worker.name, worker.version))
        .collect::<BTreeSet<_>>();

    let added = disk_keys.difference(&indexed).cloned().collect::<Vec<_>>();
    let removed = indexed.difference(&disk_keys).cloned().collect::<Vec<_>>();
    let unchanged = indexed.intersection(&disk_keys).count();

    // Leitura antes de qualquer mutação: arquivo inválido falha o rescan
    // com a allowlist que já está na memória ainda no lugar. O snapshot
    // desta leitura não é o que o rescan aplica.
    read_persisted_routing_policies(index)?;
    if !dry_run {
        let mut index = index.clone();
        // (EDG-105) Turned off in memory by a failed boot release: the
        // persisted default pointer must not put it back in service here.
        let held = index
            .worker_refs()
            .into_iter()
            .filter(|worker| !worker.config.enabled && has_pending_release(worker))
            .map(|worker| (worker.name, worker.version))
            .collect::<HashSet<_>>();
        for (key, dir, manifest, origin) in disk {
            if added.contains(&key) {
                index.insert_with_origin(dir, manifest, origin)?;
            }
        }
        for key in &removed {
            let (name, version) = key
                .rsplit_once('@')
                .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "malformed worker key"))?;
            index.remove_worker(name, version)?;
        }
        #[cfg(test)]
        crate::manifest_loader::run_rescan_before_policy_restore_for_test(&index);
        // Releitura sob o mesmo guard de PUT/DELETE. Um PUT entre a leitura
        // inicial e este ponto fica no disco e entra na tabela.
        reload_routing_policies_for_rescan(&index)?;
        reload_persisted_default_versions_except(&index, &held);
    }

    Ok(RescanReport {
        dry_run,
        added,
        removed,
        unchanged,
    })
}

/// Apply the disk diff, run the pending releases and prewarm the
/// `minProcesses` floors. Every app is attempted (EDG-105); the answer is
/// still an error when any of them failed, see [`first_failure`].
pub async fn rescan_workers_and_prewarm(
    index: &ManifestIndex,
    pool: &WorkerPool,
    dry_run: bool,
) -> Result<RescanReport, CoreError> {
    rescan_and_prewarm(index, pool, None, dry_run).await
}

pub async fn rescan_workers_and_prewarm_with_events(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: &OperationalStore,
    dry_run: bool,
) -> Result<RescanReport, CoreError> {
    rescan_and_prewarm(index, pool, Some(events), dry_run).await
}

async fn rescan_and_prewarm(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: Option<&OperationalStore>,
    dry_run: bool,
) -> Result<RescanReport, CoreError> {
    // It reads every version directory: off the runtime threads.
    let scanned = index.clone();
    let change = crate::leadership::current_change();
    let report = tokio::task::spawn_blocking(move || {
        let _change = change;
        rescan_workers(&scanned, dry_run)
    })
    .await
    .map_err(|err| {
        CoreError::new(
            "DEPLOY_INTERNAL",
            format!("the rescan did not complete: {err}"),
        )
    })??;
    if !dry_run {
        let (_, mut failures) = run_releases(index, events, None).await;
        let (_, prewarm_failures) = prewarm_workers(index, pool, events, &failures).await;
        failures.extend(prewarm_failures);
        first_failure(failures)?;
    }
    Ok(report)
}

/// (EDG-105) Boot counterpart of the rescan: pending releases, then the
/// `minProcesses` prewarm. The failure of one app never fails the boot. It
/// lands in a `warn` line and in an operational event, and:
///
/// - a version whose release failed is turned off in memory only, before any
///   prewarm (`hold_unreleased_version`), so the next boot tries it again;
/// - a version whose prewarm failed stays enabled, and the next request
///   spawns it through the ordinary path.
///
/// The apps share [`BOOT_APPS_BUDGET`], less what the start already `waited` for
/// its databases (EDG-160). A release that finds no time left does
/// not start, and counts as failed. The prewarms that find no time left go on
/// in the background, still one at a time, and the boot does not wait.
pub async fn release_and_prewarm_at_boot(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: &OperationalStore,
    waited: Duration,
) {
    let deadline = apps_deadline(waited);
    let unreleased = run_releases_or_hold(index, events, deadline).await;
    prewarm_at_boot(index, pool, events, &unreleased, deadline).await;
}

/// (EDG-115) The same for an instance that starts on standby. The releases are
/// for the leader to run: a version that still waits for one is not served
/// here.
pub async fn prewarm_at_standby_boot(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: &OperationalStore,
    waited: Duration,
) {
    let deadline = apps_deadline(waited);
    let unreleased = hold_pending_releases(index);
    prewarm_at_boot(index, pool, events, &unreleased, deadline).await;
}

/// (EDG-115) The pending releases of an instance that is about to lead, on an
/// index it does not serve from yet, with the rules and the limits of the boot.
pub(crate) async fn run_releases_at_takeover(index: &ManifestIndex, events: &OperationalStore) {
    run_releases_or_hold(
        index,
        events,
        tokio::time::Instant::now() + BOOT_APPS_BUDGET,
    )
    .await;
}

async fn run_releases_or_hold(
    index: &ManifestIndex,
    events: &OperationalStore,
    deadline: tokio::time::Instant,
) -> Vec<AppFailure> {
    let (_, unreleased) = run_releases(index, Some(events), Some(deadline)).await;
    for failure in &unreleased {
        hold_unreleased_version(index, &failure.worker, &unreleased);
    }
    unreleased
}

/// Both the wait for the databases and the apps are within the time that the
/// probe of the chart gives the start.
fn apps_deadline(waited: Duration) -> tokio::time::Instant {
    tokio::time::Instant::now() + BOOT_APPS_BUDGET.saturating_sub(waited)
}

const RELEASE_PENDING: &str = "RELEASE_PENDING";

/// Take every enabled version with a pending release out of service, in memory
/// only.
fn hold_pending_releases(index: &ManifestIndex) -> Vec<AppFailure> {
    let pending = index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.config.enabled && has_pending_release(worker))
        .map(|worker| AppFailure {
            worker,
            error: CoreError::new(RELEASE_PENDING, "the release did not run yet"),
        })
        .collect::<Vec<_>>();
    for app in &pending {
        hold_unreleased_version(index, &app.worker, &pending);
    }
    pending
}

/// (EDG-115) [`hold_pending_releases`], for an index about to be served while
/// the releases run; whether there was any.
pub(crate) fn hold_versions_to_release(index: &ManifestIndex) -> bool {
    !hold_pending_releases(index).is_empty()
}

/// (EDG-115) Prewarm every `minProcesses` floor in the background.
pub(crate) fn prewarm_in_background(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: &OperationalStore,
) {
    tokio::spawn(prewarm_in_turn(
        index.clone(),
        pool.clone(),
        events.clone(),
        floored_versions(index, &[]),
    ));
}

fn floored_versions(index: &ManifestIndex, unreleased: &[AppFailure]) -> Vec<(String, String)> {
    floored_workers(index, unreleased)
        .into_iter()
        .map(|worker| (worker.name, worker.version))
        .collect()
}

async fn prewarm_at_boot(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: &OperationalStore,
    unreleased: &[AppFailure],
    deadline: tokio::time::Instant,
) {
    hold_if_stopping().await;
    let versions = floored_versions(index, unreleased);
    if versions.is_empty() {
        return;
    }
    // A task, so that giving up the wait does not cancel the prewarms.
    let prewarms = tokio::spawn(prewarm_in_turn(
        index.clone(),
        pool.clone(),
        events.clone(),
        versions,
    ));
    if tokio::time::timeout_at(deadline, prewarms).await.is_err() {
        tracing::warn!(
            budget_ms = BOOT_APPS_BUDGET.as_millis() as u64,
            "the boot time for apps is over; the remaining min-processes prewarms go on in the background"
        );
    }
}

/// Prewarm the versions one at a time, waiting for each one no longer than
/// [`prewarm_wait_limit`]. A spawn that outlives its wait goes on, and reports
/// its own failure.
async fn prewarm_in_turn(
    index: ManifestIndex,
    pool: WorkerPool,
    events: OperationalStore,
    versions: Vec<(String, String)>,
) {
    for (name, version) in versions {
        hold_if_stopping().await;
        // Read again: the boot may be over, and the version turned off,
        // removed or reinstalled since.
        let Some(worker) = floored_workers(&index, &[])
            .into_iter()
            .find(|worker| worker.name == name && worker.version == version)
        else {
            continue;
        };
        let limit = prewarm_wait_limit(&worker.config);
        let (pool, events) = (pool.clone(), events.clone());
        let prewarm =
            tokio::spawn(async move { prewarm_or_report(worker, &pool, Some(&events)).await });
        if tokio::time::timeout(limit, prewarm).await.is_err() {
            tracing::warn!(
                worker = ?name,
                version = ?version,
                waited_ms = limit.as_millis() as u64,
                "min-processes prewarm is still running; the next one starts without it"
            );
        }
    }
}

/// How long the prewarm of one version holds the next one: the worker
/// `timeout`, plus the warmup budget when there is one, per floor process.
/// The spawn alone is not bounded by it: the first bundle of a version may
/// take longer, up to its own limit (`EDGER_BUNDLE_TIMEOUT_MS`, EDG-108).
fn prewarm_wait_limit(config: &WorkerConfig) -> Duration {
    let warmup_ms = config
        .warmup
        .as_ref()
        .map_or(0, |warmup| warmup.timeout_ms.min(config.timeout_ms));
    let processes = config.min_processes.min(config.max_processes.max(1)) as u64;
    Duration::from_millis(
        config
            .timeout_ms
            .saturating_add(warmup_ms)
            .saturating_mul(processes),
    )
}

/// Take a version whose release failed out of service, in memory only: no
/// `.edger-enabled` marker and no change to the persisted default pointer.
///
/// The unversioned route then follows the rule of any unavailable default:
/// the highest enabled semver, or not found when there is none. The `warn`
/// names what it serves now.
fn hold_unreleased_version(index: &ManifestIndex, worker: &WorkerRef, unreleased: &[AppFailure]) {
    let (name, version) = (worker.name.as_str(), worker.version.as_str());
    let mut held = index.set_worker_enabled(name, Some(version), false);
    if held
        .as_ref()
        .is_err_and(|error| error.code == "CORE_DEFAULT_REQUIRED")
    {
        // A core app keeps one enabled version. The others may be off only
        // because this one was the active cPanel: bring back another.
        if let Some(other) = core_fallback_version(index, worker, unreleased) {
            held = index
                .set_worker_enabled(name, Some(&other), true)
                .and_then(|info| {
                    if index.is_worker_enabled(name, version) {
                        index.set_worker_enabled(name, Some(version), false)
                    } else {
                        Ok(info)
                    }
                });
        }
    }
    match held {
        Ok(_) => tracing::warn!(
            worker = ?name,
            version = ?version,
            serving = ?index.resolve_default_version(name),
            "{}",
            if unreleased.iter().any(|app| {
                app.error.code == RELEASE_PENDING
                    && app.worker.name == name
                    && app.worker.version == version
            }) {
                "the release did not run yet: the version stays out of service until this instance leads"
            } else {
                "release failed: the version stays out of service until the next boot tries again"
            }
        ),
        Err(error) => tracing::error!(
            worker = ?name,
            version = ?version,
            code = %error.code,
            error = ?error.message,
            "release failed and the version could not be taken out of service"
        ),
    }
}

/// The version a core app goes back to: the highest one without a pending
/// release or, when all have one, the highest whose release did not just fail.
fn core_fallback_version(
    index: &ManifestIndex,
    worker: &WorkerRef,
    unreleased: &[AppFailure],
) -> Option<String> {
    index
        .worker_refs()
        .into_iter()
        .filter(|other| {
            other.name == worker.name
                && !unreleased.iter().any(|failure| {
                    failure.worker.name == other.name && failure.worker.version == other.version
                })
                && worker_is_staged(&other.dir).is_ok_and(|staged| !staged)
        })
        .filter_map(|other| {
            let semver = semver::Version::parse(&other.version).ok()?;
            Some((!has_pending_release(&other), semver, other.version))
        })
        .max()
        .map(|(_, _, version)| version)
}

/// One app that failed its release or its prewarm.
struct AppFailure {
    worker: WorkerRef,
    error: CoreError,
}

/// The first failure as the error of the whole operation, with the other
/// failed versions named at the end of its message.
fn first_failure(failures: Vec<AppFailure>) -> Result<(), CoreError> {
    let mut failures = failures.into_iter();
    let Some(AppFailure { mut error, .. }) = failures.next() else {
        return Ok(());
    };
    let others = failures
        .map(|other| {
            format!(
                "{}@{} [{}]",
                other.worker.name, other.worker.version, other.error.code
            )
        })
        .collect::<Vec<_>>();
    if !others.is_empty() {
        error.message = format!("{}; also failed: {}", error.message, others.join(", "));
    }
    Err(error)
}

/// Prewarm the `minProcesses` floor of every enabled version. Every version
/// is attempted; the first failure is returned at the end.
pub async fn prewarm_min_process_workers(
    index: &ManifestIndex,
    pool: &WorkerPool,
) -> Result<usize, CoreError> {
    let (spawned, failures) = prewarm_workers(index, pool, None, &[]).await;
    first_failure(failures)?;
    Ok(spawned)
}

/// Prewarm every floored version, one at a time, collecting the failures.
async fn prewarm_workers(
    index: &ManifestIndex,
    pool: &WorkerPool,
    events: Option<&OperationalStore>,
    unreleased: &[AppFailure],
) -> (usize, Vec<AppFailure>) {
    let mut spawned = 0;
    let mut failures = Vec::new();
    for worker in floored_workers(index, unreleased) {
        match prewarm_or_report(worker, pool, events).await {
            Ok(created) => spawned += created,
            Err(failure) => failures.push(*failure),
        }
    }
    (spawned, failures)
}

/// The enabled versions with a `minProcesses` floor, except the ones whose
/// release just failed.
fn floored_workers(index: &ManifestIndex, unreleased: &[AppFailure]) -> Vec<WorkerRef> {
    let mut workers = index.worker_refs();
    workers.retain(|worker| {
        worker.config.enabled
            && worker.config.min_processes > 0
            && worker.kind.uses_process_backend()
            && !unreleased.iter().any(|failure| {
                failure.worker.name == worker.name && failure.worker.version == worker.version
            })
    });
    workers
}

/// Prewarm one version; a failure is logged and recorded here. App-controlled
/// text is Debug-escaped in the log, so it cannot forge a line.
async fn prewarm_or_report(
    worker: WorkerRef,
    pool: &WorkerPool,
    events: Option<&OperationalStore>,
) -> Result<usize, Box<AppFailure>> {
    let started = Instant::now();
    match pool.prewarm_worker(&worker).await {
        Ok(created) => Ok(created),
        Err(error) => {
            let error = prewarm_error(&worker.name, &worker.version, error);
            tracing::warn!(
                worker = ?worker.name,
                version = ?worker.version,
                code = %error.code,
                error = ?error.message,
                "min-processes prewarm failed; the version stays enabled"
            );
            if let Some(events) = events {
                record_prewarm_failure(events, &worker, &error, started.elapsed());
            }
            Err(Box::new(AppFailure { worker, error }))
        }
    }
}

/// Same envelope as the prewarm that follows an install, promote or enable.
fn record_prewarm_failure(
    events: &OperationalStore,
    worker: &WorkerRef,
    error: &CoreError,
    elapsed: Duration,
) {
    events.record(OperationalEventInput {
        source: OperationalEventSource::Orchestrator,
        kind: "worker.prewarm".into(),
        level: OperationalEventLevel::Warn,
        namespace: worker.namespace.clone(),
        worker: Some(worker.name.clone()),
        version: Some(worker.version.clone()),
        process_id: None,
        request_id: None,
        trace_id: None,
        outcome: Some("failed".into()),
        status: None,
        duration_ms: Some(elapsed.as_millis().max(1) as u64),
        timeout_ms: None,
        code: Some(error.code.clone()),
        message: Some(error.message.clone()),
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    });
}

fn prewarm_error(name: &str, version: &str, err: WorkerError) -> CoreError {
    CoreError::new(
        "WORKER_PREWARM_FAILED",
        format!("failed to prewarm {name}@{version}: {err}"),
    )
}

/// Release timeout: migrations may be slow, but a hung command must not wedge the
/// deploy forever.
pub(crate) const RELEASE_TIMEOUT: Duration = Duration::from_secs(300);

/// (EDG-105) All the time the apps can take from the boot, releases and
/// prewarms together. The server answers no probe before that, so the chart
/// `startupProbe` must allow more than this.
pub const BOOT_APPS_BUDGET: Duration = Duration::from_secs(240);

/// Release timeout at boot, within [`BOOT_APPS_BUDGET`].
const BOOT_RELEASE_TIMEOUT: Duration = Duration::from_secs(120);

/// (EDG-108) How long a shutdown signal during the boot waits for the release
/// command in progress. With the 3 s of the bundler stop, it stays below the
/// 45 s of the chart `terminationGracePeriodSeconds`.
const BOOT_STOP_RELEASE_WAIT: Duration = Duration::from_secs(30);

/// (EDG-108) What a shutdown signal finds. The boot ends once, either way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BootPhase {
    Booting,
    Serving,
    Stopping,
}

static BOOT_PHASE: LazyLock<watch::Sender<BootPhase>> =
    LazyLock::new(|| watch::channel(BootPhase::Booting).0);
/// Whether a release command of the boot is running (they run one at a time).
static BOOT_RELEASE_RUNNING: LazyLock<watch::Sender<bool>> =
    LazyLock::new(|| watch::channel(false).0);

fn end_boot(next: BootPhase) -> bool {
    BOOT_PHASE.send_if_modified(|phase| {
        let booting = *phase == BootPhase::Booting;
        if booting {
            *phase = next;
        }
        booting
    })
}

/// The boot is over and the server takes the signals from here. Never returns
/// when a signal came first: the process is about to exit.
pub async fn finish_boot() {
    end_boot(BootPhase::Serving);
    hold_if_stopping().await;
}

/// A shutdown signal arrived. During the boot, nothing new starts from here on
/// and the answer is `true`; `false` when the server is already serving.
pub fn stop_boot() -> bool {
    end_boot(BootPhase::Stopping)
}

/// After [`stop_boot`]: wait for the release command in progress. It has
/// `BOOT_STOP_RELEASE_WAIT` to end and is killed after that.
pub async fn boot_release_ended() {
    let mut running = BOOT_RELEASE_RUNNING.subscribe();
    let _ = running.wait_for(|running| !running).await;
}

/// (EDG-115) A shutdown signal while serving: a takeover starts no release from
/// here on. Then wait with [`boot_release_ended`] for the one in progress.
pub(crate) fn stop_releases() {
    BOOT_PHASE.send_replace(BootPhase::Stopping);
}

pub(crate) fn boot_release_running() -> bool {
    *BOOT_RELEASE_RUNNING.borrow()
}

async fn hold_if_stopping() {
    if *BOOT_PHASE.borrow() == BootPhase::Stopping {
        std::future::pending::<()>().await;
    }
}

struct BootRelease;

impl BootRelease {
    /// Counted BEFORE the check, and `stop_boot` sets the phase before looking
    /// at the count: a command either is waited for or never starts.
    async fn start() -> Self {
        BOOT_RELEASE_RUNNING.send_replace(true);
        let release = Self;
        if *BOOT_PHASE.borrow() == BootPhase::Stopping {
            drop(release);
            std::future::pending::<()>().await;
            unreachable!("pending never ends");
        }
        release
    }

    /// Ends when the command in progress has used up its time after a signal.
    async fn stop_wait_over() {
        let mut phase = BOOT_PHASE.subscribe();
        let _ = phase.wait_for(|phase| *phase == BootPhase::Stopping).await;
        tokio::time::sleep(BOOT_STOP_RELEASE_WAIT).await;
    }
}

impl Drop for BootRelease {
    fn drop(&mut self) {
        BOOT_RELEASE_RUNNING.send_replace(false);
    }
}

/// Runs each worker's `release` command once per deployed version, before it
/// serves — the place for migrations (edger owns the WHEN, the app owns the HOW).
/// The versioned worker dir plus a `.edger-release` marker make it idempotent per
/// node; the command itself must stay safe under concurrency (e.g. a pg advisory
/// lock) for multi-node deploys.
///
/// Every version is attempted; the first failure is returned at the end.
/// `boot_deadline` is set only at boot: the release is then cut at
/// `BOOT_RELEASE_TIMEOUT` or at the deadline, whichever comes first, and
/// killed, because the process goes on serving the other apps and the next
/// boot runs the same command again. Only the shell is signalled, not what it
/// left in the background. Without it (install and rescan) the limit is
/// `RELEASE_TIMEOUT` and the command keeps running.
async fn run_releases(
    index: &ManifestIndex,
    events: Option<&OperationalStore>,
    boot_deadline: Option<tokio::time::Instant>,
) -> (usize, Vec<AppFailure>) {
    let mut ran = 0;
    let mut failures = Vec::new();
    for worker in index.worker_refs() {
        if !worker.config.enabled {
            continue;
        }
        // O rescan roda a command e grava o marcador `.edger-release`: pega o
        // slot da versão (D36) para o export de estado não capturar o
        // diretório no meio da escrita. O slot fica AQUI (e não em
        // `run_release`) porque o caminho de install já o segura e chama
        // `run_release` direto.
        let _slot = match claim_worker_mutation_slot(
            worker.dir.parent().unwrap_or_else(|| Path::new("")),
            &worker.name,
            &worker.version,
        ) {
            Ok(slot) => slot,
            Err(error) => {
                tracing::warn!(
                    worker = %worker.name,
                    version = %worker.version,
                    code = %error.code,
                    "skipping pending release: the version mutation slot is held"
                );
                continue;
            }
        };
        let released = match events {
            Some(events) => run_release_for_worker(&worker, events, boot_deadline).await,
            None => run_release(&worker.dir, &worker.config, boot_deadline).await,
        };
        match released {
            Ok(true) => ran += 1,
            Ok(false) => {}
            Err(error) => {
                // The text of the command goes to the log only at boot: the
                // rescan already answers it to its caller.
                tracing::warn!(
                    worker = ?worker.name,
                    version = ?worker.version,
                    code = %error.code,
                    error = boot_deadline.is_some().then_some(error.message.as_str()),
                    "release command failed"
                );
                failures.push(AppFailure { worker, error });
            }
        }
        // `_slot` cai no fim da iteração.
    }
    (ran, failures)
}

/// The version declares a release command that never succeeded here.
pub(crate) fn has_pending_release(worker: &WorkerRef) -> bool {
    worker
        .config
        .release_command
        .as_deref()
        .is_some_and(|command| !command.trim().is_empty())
        && !has_release_marker(&worker.dir)
}

/// (EDG-109) While the release of a version is pending, its files are what the
/// command will run on, outside the Deno sandbox: only root changes them. Both
/// the indexed manifest (a rescan runs that one) and the one on disk (the next
/// boot runs that one) count. Call it with the mutation slot of the version
/// held, as every release run does.
pub(crate) fn refuse_change_before_release(
    index: &ManifestIndex,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: &str,
) -> Result<(), CoreError> {
    if principal.is_root {
        return Ok(());
    }
    let mut worker = index
        .worker_refs()
        .into_iter()
        .find(|worker| worker.name == name && worker.version == version)
        .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker {name} not found")))?;
    let mut pending = has_pending_release(&worker);
    worker.config.release_command = release_on_disk(&worker.dir)?;
    pending |= has_pending_release(&worker);
    if !pending {
        return Ok(());
    }
    Err(CoreError::new(
        "RELEASE_REQUIRES_ROOT",
        "the release command of this version has not finished yet; until it does, only root may change its files",
    ))
}

/// Runs the release lifecycle for one exact deployment candidate.
///
/// Unlike the boot path, this intentionally accepts a disabled candidate:
/// on-deploy health gating keeps a new version
/// unroutable until release/migrations and the health check have succeeded.
pub async fn run_worker_release_with_events(
    worker: &WorkerRef,
    events: &OperationalStore,
) -> Result<bool, CoreError> {
    run_release_for_worker(worker, events, None).await
}

async fn run_release_for_worker(
    worker: &WorkerRef,
    events: &OperationalStore,
    boot_deadline: Option<tokio::time::Instant>,
) -> Result<bool, CoreError> {
    let Some(command) = worker.config.release_command.as_deref() else {
        return Ok(false);
    };
    if command.trim().is_empty() {
        return Ok(false);
    }

    let no_time_left =
        boot_deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now());
    if !(no_time_left && has_pending_release(worker)) {
        record_release_event(
            events,
            worker,
            "release.started",
            OperationalEventLevel::Info,
            Some("started"),
            None,
            None,
        );
    }
    let started = Instant::now();
    match run_release(&worker.dir, &worker.config, boot_deadline).await {
        Ok(true) => {
            record_release_event(
                events,
                worker,
                "release.succeeded",
                OperationalEventLevel::Info,
                Some("succeeded"),
                Some(started.elapsed().as_millis() as u64),
                None,
            );
            Ok(true)
        }
        Ok(false) => {
            record_release_event(
                events,
                worker,
                "release.skipped",
                OperationalEventLevel::Info,
                Some("already_released"),
                Some(started.elapsed().as_millis() as u64),
                None,
            );
            Ok(false)
        }
        Err(error) => {
            record_release_event(
                events,
                worker,
                "release.failed",
                OperationalEventLevel::Error,
                Some("failed"),
                Some(started.elapsed().as_millis() as u64),
                Some(error.code.clone()),
            );
            Err(error)
        }
    }
}

fn record_release_event(
    events: &OperationalStore,
    worker: &WorkerRef,
    kind: &str,
    level: OperationalEventLevel,
    outcome: Option<&str>,
    duration_ms: Option<u64>,
    code: Option<String>,
) {
    events.record(OperationalEventInput {
        source: OperationalEventSource::Release,
        kind: kind.into(),
        level,
        namespace: worker.namespace.clone(),
        worker: Some(worker.name.clone()),
        version: Some(worker.version.clone()),
        process_id: None,
        request_id: None,
        trace_id: None,
        outcome: outcome.map(str::to_string),
        status: None,
        duration_ms,
        timeout_ms: None,
        code,
        message: None,
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    });
}

/// Runs `config.release_command` once (guarded by a `.edger-release` marker in
/// `dir`). The command is operator-declared (root-only to declare, EDG-24)
/// and runs as a trusted subprocess of the EdgeR process in `dir`, OUTSIDE
/// the Deno sandbox: it starts from an empty environment (EDG-24) with only
/// `PATH`, `HOME`, `TMPDIR`, `LANG` and `LC_ALL` passed through from the
/// orchestrator process, and the env of the package (manifest and `.env`) on top
/// (DATABASE_URL etc. — delivered since server workers receive all declared
/// env). It never sees `ROOT_API_KEY`, `EDGER_ROOT_KEY_FILE` or any other
/// inherited credential. Returns whether it actually ran. A non-zero exit
/// fails the deploy so a broken migration never reaches serving.
async fn run_release(
    dir: &Path,
    config: &WorkerConfig,
    boot_deadline: Option<tokio::time::Instant>,
) -> Result<bool, CoreError> {
    let Some(command) = config.release_command.as_deref() else {
        return Ok(false);
    };
    if command.trim().is_empty() {
        return Ok(false);
    }
    if has_release_marker(dir) {
        return Ok(false); // already released for this version
    }
    // Kept until the marker is written.
    let _boot_release = match boot_deadline {
        Some(_) => Some(BootRelease::start().await),
        None => None,
    };
    let limit = match boot_deadline {
        None => RELEASE_TIMEOUT,
        Some(deadline) => {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(CoreError::new(
                    "RELEASE_TIMEOUT",
                    "release command not started: the boot has no time left for it",
                ));
            }
            left.min(BOOT_RELEASE_TIMEOUT)
        }
    };

    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command).current_dir(dir).env_clear();
    // EDG-24: pass through only the toolchain essentials from the
    // orchestrator process — the release command must not inherit
    // credentials or other workers' secrets.
    for var in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
        if let Ok(value) = std::env::var(var) {
            cmd.env(var, value);
        }
    }
    cmd.kill_on_drop(boot_deadline.is_some());
    // The env of the package on top of the clean inherited one. Not what an
    // operator set (EDG-60): who may do that may not run a command out here.
    cmd.envs(config.env_sources.of_the_package())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Outside the boot the command goes on when nobody waits for it any more
    // (`RELEASE_TIMEOUT`), and so does the change it is part of (EDG-115).
    let change = crate::leadership::current_change();
    let output = async move {
        if boot_deadline.is_some() {
            return cmd.output().await;
        }
        tokio::spawn(async move {
            let _change = change;
            cmd.output().await
        })
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error)))
    };
    let output = tokio::time::timeout(limit, output);
    let output = tokio::select! {
        output = output => output,
        () = BootRelease::stop_wait_over(), if boot_deadline.is_some() => {
            return Err(CoreError::new(
                "RELEASE_TIMEOUT",
                format!(
                    "release command cut {}s after the shutdown signal",
                    BOOT_STOP_RELEASE_WAIT.as_secs()
                ),
            ));
        }
    };
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            return Err(CoreError::new(
                "RELEASE_SPAWN_FAILED",
                format!("release command failed to run: {err}"),
            ));
        }
        Err(_) => {
            return Err(CoreError::new(
                "RELEASE_TIMEOUT",
                format!("release command exceeded {}s", limit.as_secs()),
            ));
        }
    };
    if !output.status.success() {
        return Err(CoreError::new(
            "RELEASE_FAILED",
            format!(
                "release command exited with {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    version_dir::publish_file(&open_marker_dir(dir)?, RELEASE_FILE, "released\n")
        .map_err(|err| deploy_io(format!("failed to write release marker: {err}")))?;
    Ok(true)
}

fn install_root(index: &ManifestIndex, core: bool) -> Result<PathBuf, CoreError> {
    let root = index
        .install_root(core)
        .ok_or_else(|| CoreError::new("DEPLOY_NO_ROOT", "no worker roots configured"))?;
    fs::create_dir_all(&root)
        .map_err(|err| deploy_io(format!("worker root unavailable: {err}")))?;
    root.canonicalize()
        .map_err(|err| deploy_io(format!("worker root unavailable: {err}")))
}

pub(crate) fn extract_zip(
    bytes: &[u8],
    destination: &Path,
    ignore_root_markers: bool,
) -> Result<(), CoreError> {
    extract_zip_entries(bytes, destination, ignore_root_markers, Below::Package).map(|_| ())
}

/// Where the entries of a zip go, for the limit of [`version_dir::MAX_LEVELS`].
#[derive(Debug, Clone, Copy)]
pub(crate) enum Below {
    /// The root of a version, after `package_root` takes the wrapper folder off.
    Package,
    /// A directory this many levels below the root of a version.
    Levels(usize),
}

/// Refuses a zip that would leave a version with more than
/// [`version_dir::MAX_LEVELS`] directories one inside the other. An entry that
/// the extraction refuses for another reason is left for it.
fn refuse_deep_entries(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    ignore_root_markers: bool,
    below: Below,
) -> Result<(), CoreError> {
    let mut deepest = 0;
    let mut tops = HashSet::new();
    let mut root_files = false;
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index(index) else {
            continue;
        };
        let Some(relative) = entry
            .enclosed_name()
            .filter(|relative| is_contained_relative(relative))
        else {
            continue;
        };
        if ignore_root_markers && is_root_marker(&relative) {
            continue;
        }
        let names = relative.components().count();
        let levels = if entry.is_dir() { names } else { names - 1 };
        deepest = deepest.max(levels);
        root_files |= levels == 0;
        if tops.len() < 2 {
            tops.extend(
                relative
                    .components()
                    .next()
                    .map(|top| top.as_os_str().to_owned()),
            );
        }
    }
    let levels = match below {
        // The same choice as `package_root`.
        Below::Package if tops.len() == 1 && !root_files => deepest - 1,
        Below::Package => deepest,
        Below::Levels(above) => above + deepest,
    };
    if levels > version_dir::MAX_LEVELS {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            format!(
                "the package has more than {} folders one inside the other",
                version_dir::MAX_LEVELS
            ),
        ));
    }
    Ok(())
}

/// EDG-21: the enabled toggle is operator state. A zip-root entry named like
/// the marker (or its temp files) is dropped, never written, so a package or a
/// files upload cannot ship or replace it. EDG-24: the release marker is EdgeR
/// state, dropped the same way (a shipped marker would make the release command
/// look already run for the fresh version).
fn is_root_marker(relative: &Path) -> bool {
    relative
        .parent()
        .is_none_or(|parent| parent.as_os_str().is_empty())
        && relative
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_marker_name)
}

/// One entry `extract_zip_entries` wrote, relative to the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedEntry {
    pub(crate) relative: PathBuf,
    pub(crate) is_dir: bool,
}

/// Opens an uploaded zip. What the library says of a file that is not one speaks of its
/// internal records, which nobody who chose the file knows.
pub(crate) fn open_zip(bytes: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>, CoreError> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|err| {
        let message = match err {
            zip::result::ZipError::InvalidArchive(_) => {
                "the file is not a zip, or part of it is missing".to_string()
            }
            err => format!("invalid zip: {err}"),
        };
        CoreError::new("DEPLOY_INVALID_PACKAGE", message)
    })
}

/// Same checks and effects as `extract_zip`, plus the list of entries it
/// wrote in archive order (a repeated name appears once per entry; the file
/// on disk holds the last one). EDG-39: the files upload extracts into a
/// staging dir and replays this list onto the version dir in the same order.
pub(crate) fn extract_zip_entries(
    bytes: &[u8],
    destination: &Path,
    ignore_root_markers: bool,
    below: Below,
) -> Result<(Vec<ExtractedEntry>, u64), CoreError> {
    let mut extracted = Vec::new();
    if bytes.len() > MAX_DEPLOY_PACKAGE_BYTES {
        return Err(CoreError::new(
            "PAYLOAD_TOO_LARGE",
            format!("deploy package exceeds the {MAX_DEPLOY_PACKAGE_BYTES} byte limit"),
        ));
    }
    let mut archive = open_zip(bytes)?;
    if archive.is_empty() {
        return Err(CoreError::new("DEPLOY_INVALID_PACKAGE", "zip is empty"));
    }
    if archive.len() > MAX_DEPLOY_ENTRIES {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            "zip contains too many entries",
        ));
    }
    refuse_deep_entries(&mut archive, ignore_root_markers, below)?;
    let mut expanded_bytes = 0_u64;
    for entry_index in 0..archive.len() {
        let mut entry = archive.by_index(entry_index).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("invalid zip entry: {err}"),
            )
        })?;
        // `enclosed_name` rejects absolute paths and `..` traversal (zip-slip),
        // but EdgeR does not rest on it alone: in 0.3.2-rc.22 `zip` 8.6.0
        // returned a relative path with `..` for a Windows verbatim prefix and
        // the entry was written outside the destination. The own check below
        // (`is_contained_relative`) and the `starts_with` on the joined target
        // hold even if the library regresses.
        let enclosed = entry.enclosed_name();
        let relative = enclosed
            .clone()
            .filter(|relative| is_contained_relative(relative));
        let Some(relative) = relative else {
            // A directory entry that points at the package root (`./`, `/`,
            // as `zip -r pkg.zip .` writes it) is a no-op: skipped, as before.
            if entry.is_dir() && enclosed.is_some_and(|path| path.as_os_str().is_empty()) {
                continue;
            }
            return Err(path_denied(entry.name_raw()));
        };
        if ignore_root_markers && is_root_marker(&relative) {
            continue;
        }
        let target = destination.join(&relative);
        if !target.starts_with(destination) {
            return Err(path_denied(entry.name_raw()));
        }
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|err| deploy_io(format!("failed to create dir: {err}")))?;
            extracted.push(ExtractedEntry {
                relative,
                is_dir: true,
            });
            continue;
        }
        expanded_bytes = expanded_bytes
            .checked_add(entry.size())
            .ok_or_else(|| CoreError::new("DEPLOY_INVALID_PACKAGE", "zip is too large"))?;
        if expanded_bytes > MAX_DEPLOY_EXPANDED_BYTES {
            return Err(CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                "expanded zip exceeds the safety limit",
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| deploy_io(format!("failed to create dir: {err}")))?;
        }
        let mut contents = Vec::new();
        // The archive is read from memory, so a read error is never the
        // disk: it is a malformed package (declared size, CRC, deflate).
        entry.read_to_end(&mut contents).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("failed to read zip entry: {err}"),
            )
        })?;
        fs::write(&target, contents)
            .map_err(|err| deploy_io(format!("failed to write file: {err}")))?;
        extracted.push(ExtractedEntry {
            relative,
            is_dir: false,
        });
    }
    Ok((extracted, expanded_bytes))
}

fn path_denied(raw_name: &[u8]) -> CoreError {
    CoreError::new(
        "DEPLOY_PATH_DENIED",
        format!(
            "zip entry escapes package root: {}",
            String::from_utf8_lossy(raw_name)
        ),
    )
}

/// A zip entry path is contained only when it is non-empty and every
/// component is a plain name: `..`, a root, a drive/verbatim prefix and `.`
/// are refused, and so is a name holding `\` (a Windows separator hidden in
/// a Unix name) or NUL.
fn is_contained_relative(relative: &Path) -> bool {
    let mut components = 0_usize;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        let name = name.to_string_lossy();
        if name.contains('\\') || name.contains('\0') {
            return false;
        }
        components += 1;
    }
    components > 0
}

/// Zipping a folder usually nests everything under one top-level directory;
/// unwrap it so the package root is the worker dir itself.
fn package_root(staging: &Path) -> Result<PathBuf, CoreError> {
    let entries = fs::read_dir(staging)
        .map_err(|err| deploy_io(format!("failed to read staging dir: {err}")))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    match entries.as_slice() {
        [single] if single.is_dir() => Ok(single.clone()),
        [] => Err(CoreError::new("DEPLOY_INVALID_PACKAGE", "zip is empty")),
        _ => Ok(staging.to_path_buf()),
    }
}

/// `worker` is the reference built from `manifest`, with the package as its
/// directory.
fn validate_package_manifest(
    manifest: &WorkerManifest,
    worker: &WorkerRef,
    has_stable_name: bool,
    engine: JsEngine,
) -> Result<(), CoreError> {
    let package_dir = worker.dir.as_path();
    if !has_stable_name || manifest.name.trim().is_empty() {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            "package name could not be inferred; include a name in manifest.yaml or package.json, wrap the files in a named folder, or send x-edger-package-name",
        ));
    }
    // The rule of the routes: a version they cannot compare would leave the
    // whole app without its address.
    if !is_routable_version(&worker.version) {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            format!(
                "version {:?} is not accepted; declare a full semantic version with three numbers without leading zeros, such as 1.0.0 or 1.0.0-rc.1, or latest",
                shortened(&worker.version)
            ),
        ));
    }
    // (EDG-140) The load ignores these values, so the app would run with the
    // default of the field and nobody would know.
    if let Some(ignored) = ignored_manifest_values(manifest).first() {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            format!(
                "{} {:?} is not accepted; declare {}",
                ignored.field,
                shortened(&ignored.value),
                ignored.expected
            ),
        ));
    }
    // (EDG-152) The app is the one of the wrangler configuration, so the main
    // file of the manifest does not count.
    if engine.uses_wrangler_config(worker) {
        return engine
            .refuse_unsupported(worker)
            .map_err(|err| CoreError::new("DEPLOY_INVALID_PACKAGE", err.message));
    }
    // EDG-53: `fullstack` + `adapter: wasm` is judged ONLY by its nested
    // contract (`wasmBackend.entrypoint` + `clientDir/index.html`, both
    // present in the package) — the dispatcher executes the nested backend,
    // so a top-level `entrypoint`/`ssrEntrypoint` or a root `index.*` neither
    // satisfies nor is required by this mode. The contract itself comes from
    // Core (`fullstack_config_from_manifest`, already validated by the
    // manifest loader), not from a second normalization here.
    if let Some(fullstack) = edger_core::config::fullstack_config_from_manifest(manifest)
        .filter(|fullstack| fullstack.adapter == edger_core::execution::WASM_FULLSTACK_ADAPTER)
    {
        let backend_ok = fullstack
            .wasm_backend
            .as_ref()
            .is_some_and(|backend| is_regular_package_file(package_dir, &backend.entrypoint));
        if !backend_ok {
            return Err(CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                "package is missing the wasmBackend.entrypoint file",
            ));
        }
        let index_ok = fullstack.client_dir.as_deref().is_some_and(|client_dir| {
            is_regular_package_file(package_dir, &format!("{client_dir}/index.html"))
        });
        if !index_ok {
            return Err(CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                "package is missing clientDir/index.html",
            ));
        }
        return Ok(());
    }
    if manifest.entrypoint.is_none() && manifest.ssr_entrypoint.is_none() {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            "package has no entrypoint (manifest entrypoint, ssrEntrypoint or index.{html,ts,js,mjs,wasm,wat})",
        ));
    }
    // The command runs after the files are in place and may create them.
    let has_release = worker
        .config
        .release_command
        .as_deref()
        .is_some_and(|command| !command.trim().is_empty());
    if has_release {
        return Ok(());
    }
    refuse_missing_main_file(manifest, worker)?;
    refuse_missing_client_dir(worker)
}

/// (EDG-140) Refuse a JS fullstack package whose `clientDir` is not a folder of
/// it: every asset would answer an error.
fn refuse_missing_client_dir(worker: &WorkerRef) -> Result<(), CoreError> {
    let client_dir = worker
        .config
        .fullstack
        .as_ref()
        .and_then(|fullstack| fullstack.client_dir.as_deref());
    match client_dir {
        Some(dir) if !is_folder_inside(&worker.dir, dir) => Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            format!(
                "the path declared in clientDir is not a folder of the package: {:?}",
                shortened(dir)
            ),
        )),
        _ => Ok(()),
    }
}

/// (EDG-129) Refuse a package without the file the runtime opens to start the
/// app: `config.entrypoint`, which for a JS fullstack is `ssrEntrypoint` when
/// the manifest declares no `entrypoint` (`complete_manifest`). The path is
/// judged as the runtime of each kind resolves it, so `./index.ts`,
/// `src//index.ts` and a link that ends inside the package are fine.
fn refuse_missing_main_file(
    manifest: &WorkerManifest,
    worker: &WorkerRef,
) -> Result<(), CoreError> {
    if host_answers_every_path(worker) {
        return Ok(());
    }
    let Some(entry) = worker.config.entrypoint.as_deref() else {
        // Only `ssrEntrypoint` was declared, and there is no `index.*` either.
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            "package has no entrypoint: ssrEntrypoint is used only by kind fullstack; declare entrypoint or include index.{html,ts,js,mjs,wasm,wat}",
        ));
    };
    let climbs = match worker.kind {
        ExecutionKind::WasmModule { .. } => Path::new(entry)
            .components()
            .any(|component| component == Component::ParentDir),
        _ => entry.contains(".."),
    };
    if !climbs && is_file_inside(&worker.dir, entry) {
        return Ok(());
    }
    let field = if manifest.entrypoint.is_none() {
        "ssrEntrypoint"
    } else if worker.dir.join("package.json").is_file() {
        "entrypoint (or module/main of package.json)"
    } else {
        "entrypoint"
    };
    let quoted = shortened(entry);
    Err(CoreError::new(
        "DEPLOY_INVALID_PACKAGE",
        if climbs {
            format!("the path declared in {field} cannot contain \"..\": {quoted:?}")
        } else {
            format!("package is missing the file declared in {field}: {quoted:?}")
        },
    ))
}

/// (EDG-140) The files of `dir`, the canonical directory of `name@version`, that
/// start the app: the ones of the configuration in use, which answers until the
/// next load, and the ones that this load would find, with and without the
/// `removed` files, because another manifest may take effect. Only the ones that
/// are there, judged as an install does (`validate_package_manifest`).
pub(crate) fn main_files(
    index: &ManifestIndex,
    name: &str,
    version: &str,
    dir: &Path,
    removed: &[PathBuf],
) -> Vec<PathBuf> {
    let engine = index.js_engine();
    let in_use = index
        .worker_refs()
        .into_iter()
        .find(|worker| worker.name == name && worker.version == version);
    let on_disk = [&[], removed].into_iter().filter_map(|removed| {
        let manifest = load_after_removal(dir, removed, engine).ok()?;
        edger_core::create_worker_ref(dir.to_path_buf(), manifest).ok()
    });
    in_use
        .into_iter()
        .chain(on_disk)
        .flat_map(|worker| main_files_of(&worker, engine))
        .map(|path| dir.join(path))
        .filter(|path| path.is_file())
        .collect()
}

fn main_files_of(worker: &WorkerRef, engine: JsEngine) -> Vec<PathBuf> {
    if engine.uses_wrangler_config(worker) {
        return engine.main_file(worker).into_iter().collect();
    }
    let backend = worker.config.fullstack.as_ref().and_then(|fullstack| {
        let backend = fullstack.wasm_backend.as_ref()?;
        Some((backend, fullstack.client_dir.as_deref()?))
    });
    if let Some((backend, client_dir)) = backend {
        let page = Path::new(client_dir).join("index.html");
        return vec![PathBuf::from(&backend.entrypoint), page];
    }
    if host_answers_every_path(worker) {
        // No process opens a file: the site starts with its page.
        let fullstack = worker.config.fullstack.as_ref();
        let client_dir = fullstack.and_then(|fullstack| fullstack.client_dir.as_deref());
        let page = client_dir.map(|dir| Path::new(dir).join("index.html"));
        return page.into_iter().collect();
    }
    if let Some(entry) = &worker.config.entrypoint {
        return vec![PathBuf::from(entry)];
    }
    // With none, the next load infers one, and a JS process already looks for
    // its own each time it starts (`resolve_entrypoint`), never `index.html`.
    let of_process = ["index.ts", "index.js", "index.mjs"]
        .into_iter()
        .find(|name| worker.dir.join(name).is_file());
    let inferred = infer_entrypoint(&worker.dir).map(PathBuf::from);
    inferred
        .into_iter()
        .chain(of_process.map(PathBuf::from))
        .collect()
}

/// A fullstack app whose assets cover every path (Lume by default) is a static
/// site: EdgeR never opens its `ssrEntrypoint`. TanStack keeps its server
/// routes out of the assets.
fn host_answers_every_path(worker: &WorkerRef) -> bool {
    worker.config.fullstack.as_ref().is_some_and(|fullstack| {
        fullstack.adapter != "tanstack"
            && fullstack
                .client_dir
                .as_deref()
                .is_some_and(|dir| is_folder_inside(&worker.dir, dir))
            && fullstack.asset_prefixes.iter().any(|prefix| prefix == "/")
    })
}

/// Longest message, in characters, of a refused install or files upload.
const MAX_MESSAGE_CHARS: usize = 2_000;

/// (EDG-140) `error` with a message of at most `MAX_MESSAGE_CHARS`: the start
/// and the end of a longer one, with an ellipsis between them. Many messages
/// repeat something of the package (a name, a host, a path, the text of a
/// parser), so the two routes apply this to every refusal. The end stays
/// because the output of a failed `release` says there what went wrong.
pub(crate) fn with_bounded_message(mut error: CoreError) -> CoreError {
    let length = error.message.chars().count();
    if length > MAX_MESSAGE_CHARS {
        let half = MAX_MESSAGE_CHARS / 2;
        let start = error.message.chars().take(half);
        let end = error.message.chars().skip(length - (half - 1));
        error.message = start.chain(['\u{2026}']).chain(end).collect();
    }
    error
}

/// `rel` ends, links followed, in a regular file inside `root`.
fn is_file_inside(root: &Path, rel: &str) -> bool {
    resolved_inside(root, rel).is_some_and(|path| path.is_file())
}

/// `rel` is a folder inside `root`, links followed, with the rule that serves
/// `clientDir`: an absolute path or one with a `..` component is not, whether
/// or not it exists.
fn is_folder_inside(root: &Path, rel: &str) -> bool {
    let stays = Path::new(rel)
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    stays && resolved_inside(root, rel).is_some_and(|path| path.is_dir())
}

/// Where `rel` ends, links followed, when that exists and is inside `root`.
fn resolved_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    fs::canonicalize(root.join(rel))
        .ok()
        .filter(|path| path.starts_with(&root))
}

/// `rel` names a regular file inside `root`: relative, no `..`/absolute
/// component, and no component (directory or file) that is a symlink.
fn is_regular_package_file(root: &Path, rel: &str) -> bool {
    let mut current = root.to_path_buf();
    let mut components = 0;
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(['\\', '\0']) {
            return false;
        }
        current.push(part);
        components += 1;
        match fs::symlink_metadata(&current) {
            Ok(meta) if !meta.file_type().is_symlink() => {}
            _ => return false,
        }
    }
    components > 0
        && fs::symlink_metadata(&current)
            .map(|meta| meta.is_file())
            .unwrap_or(false)
}

fn package_declares_name(dir: &Path) -> Result<bool, CoreError> {
    for candidate in ["manifest.yaml", "manifest.yml"] {
        let path = dir.join(candidate);
        if path.is_file() {
            let text = fs::read_to_string(&path)
                .map_err(|err| deploy_io(format!("failed to read {}: {err}", path.display())))?;
            let value: serde_json::Value = serde_saphyr::from_str_with_options(
                &text,
                crate::manifest_loader::manifest_yaml_options(),
            )
            .map_err(|err| {
                CoreError::parse(format!("failed to parse {}: {err}", path.display()))
            })?;
            if value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
            {
                return Ok(true);
            }
        }
    }

    let path = dir.join("package.json");
    if path.is_file() {
        let text = fs::read_to_string(&path)
            .map_err(|err| deploy_io(format!("failed to read {}: {err}", path.display())))?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
            CoreError::parse(format!("failed to parse {}: {err}", path.display()))
        })?;
        return Ok(value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| !name.trim().is_empty()));
    }

    Ok(false)
}

fn package_name_from_hint(hint: &str) -> Option<String> {
    let stem = Path::new(hint).file_stem()?.to_str()?;
    let name = sanitize_dir_name(stem);
    (!name.is_empty()).then_some(name)
}

fn target_dir(root: &Path, name: &str, version: &str) -> Result<PathBuf, CoreError> {
    let base = sanitize_dir_name(name);
    if base.is_empty() {
        return Err(CoreError::new(
            "DEPLOY_INVALID_PACKAGE",
            format!("worker name {name:?} does not map to a valid directory"),
        ));
    }
    let plain = root.join(&base);
    if !plain.exists() {
        return Ok(plain);
    }
    let versioned = root.join(format!("{base}@{version}"));
    if !versioned.exists() {
        return Ok(versioned);
    }
    Err(CoreError::new(
        "DEPLOY_TARGET_EXISTS",
        format!("target directory for {name}@{version} already exists"),
    ))
}

pub(crate) fn sanitize_dir_name(name: &str) -> String {
    name.trim_start_matches('@')
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches(['-', '.'])
        .to_string()
}

fn kind_label(kind: &edger_core::ExecutionKind) -> String {
    match kind {
        edger_core::ExecutionKind::FetchHandler => "FetchHandler",
        edger_core::ExecutionKind::RoutesTable => "RoutesTable",
        edger_core::ExecutionKind::StaticSpa { .. } => "StaticSpa",
        edger_core::ExecutionKind::WasmModule { .. } => "WasmModule",
        edger_core::ExecutionKind::Fullstack { .. } => "Fullstack",
    }
    .to_string()
}

pub(crate) fn deploy_io(message: String) -> CoreError {
    CoreError::new("DEPLOY_IO", message)
}

#[cfg(test)]
mod release_tests {
    use super::*;
    use edger_core::parse_worker_config;

    #[tokio::test]
    async fn failed_release_emits_sanitized_lifecycle_without_marker() {
        let dir = tempfile::tempdir().unwrap();
        let worker = create_worker_ref(
            dir.path().to_path_buf(),
            WorkerManifest {
                name: "bad-observed".into(),
                version: Some("2.0.0".into()),
                release: Some("echo secret-value-and-path-$PWD >&2; exit 3".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let events = crate::observability::OperationalStore::default();

        let error = run_release_for_worker(&worker, &events, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "RELEASE_FAILED");
        assert!(!dir.path().join(RELEASE_FILE).exists());

        let page = events.query(crate::observability::OperationalEventQuery {
            worker: Some("bad-observed".into()),
            version: Some("2.0.0".into()),
            source: Some("release".into()),
            ..Default::default()
        });
        assert_eq!(page.events.len(), 2);
        assert_eq!(page.events[0].kind, "release.failed");
        assert_eq!(page.events[0].code.as_deref(), Some("RELEASE_FAILED"));
        assert_eq!(page.events[1].kind, "release.started");
        let serialized = serde_json::to_string(&page).unwrap();
        assert!(!serialized.contains("secret-value"));
        assert!(!serialized.contains(dir.path().to_string_lossy().as_ref()));
        assert!(!serialized.contains("echo "));
    }

    #[tokio::test]
    async fn successful_release_then_skip_are_observable_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let worker = create_worker_ref(
            dir.path().to_path_buf(),
            WorkerManifest {
                name: "observed".into(),
                version: Some("1.0.0".into()),
                release: Some("true".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let events = crate::observability::OperationalStore::default();

        assert!(run_release_for_worker(&worker, &events, None)
            .await
            .unwrap());
        assert!(!run_release_for_worker(&worker, &events, None)
            .await
            .unwrap());
        assert!(dir.path().join(RELEASE_FILE).exists());

        let page = events.query(crate::observability::OperationalEventQuery {
            worker: Some("observed".into()),
            source: Some("release".into()),
            ..Default::default()
        });
        let kinds = page
            .events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                "release.skipped",
                "release.started",
                "release.succeeded",
                "release.started"
            ]
        );
        assert!(page
            .events
            .iter()
            .filter(|event| event.kind != "release.started")
            .all(|event| event.duration_ms.is_some()));
    }

    #[tokio::test]
    async fn run_release_runs_once_and_marks_done() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = WorkerManifest {
            name: "rel".into(),
            release: Some("echo hi > out.txt".into()),
            ..Default::default()
        };
        let config = parse_worker_config(&manifest);

        // First run executes the command and writes the marker.
        assert!(run_release(dir.path(), &config, None).await.unwrap());
        assert!(dir.path().join("out.txt").exists());
        assert!(dir.path().join(RELEASE_FILE).exists());

        // Second run is a no-op (marker present) — once per version.
        assert!(!run_release(dir.path(), &config, None).await.unwrap());
    }

    #[tokio::test]
    async fn run_release_without_command_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let config = parse_worker_config(&WorkerManifest {
            name: "no-rel".into(),
            ..Default::default()
        });
        assert!(!run_release(dir.path(), &config, None).await.unwrap());
    }

    #[tokio::test]
    async fn run_release_propagates_failure_without_marker() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = WorkerManifest {
            name: "bad".into(),
            release: Some("exit 3".into()),
            ..Default::default()
        };
        let config = parse_worker_config(&manifest);
        assert!(run_release(dir.path(), &config, None).await.is_err());
        // No marker on failure — the deploy must not be considered released.
        assert!(!dir.path().join(RELEASE_FILE).exists());
    }

    /// 300 s for install and rescan; at boot 120 s or what is left of it.
    #[tokio::test(start_paused = true)]
    async fn the_release_limit_is_shorter_at_boot() {
        for (left, expected) in [(None, 300), (Some(240), 120), (Some(50), 50)] {
            let dir = tempfile::tempdir().unwrap();
            let config = parse_worker_config(&WorkerManifest {
                name: "hung".into(),
                release: Some("exec sleep 5".into()),
                ..Default::default()
            });
            let started = tokio::time::Instant::now();
            let deadline = left.map(|left| started + Duration::from_secs(left));
            let error = run_release(dir.path(), &config, deadline)
                .await
                .unwrap_err();
            assert_eq!(error.code, "RELEASE_TIMEOUT");
            assert_eq!(started.elapsed().as_secs(), expected, "{left:?}");
        }
    }

    /// The directory does not exist, so trying to start the command would
    /// answer `RELEASE_SPAWN_FAILED`.
    #[tokio::test(start_paused = true)]
    async fn a_release_without_time_left_is_not_even_spawned() {
        let dir = tempfile::tempdir().unwrap().path().join("missing");
        let config = parse_worker_config(&WorkerManifest {
            name: "late".into(),
            release: Some("true".into()),
            ..Default::default()
        });
        let now = tokio::time::Instant::now();
        for (left, code) in [(0, "RELEASE_TIMEOUT"), (1, "RELEASE_SPAWN_FAILED")] {
            let deadline = now + Duration::from_secs(left);
            let error = run_release(&dir, &config, Some(deadline))
                .await
                .unwrap_err();
            assert_eq!(error.code, code);
        }
    }

    /// (EDG-160) The databases and the apps share the time of the start.
    #[tokio::test(start_paused = true)]
    async fn the_apps_have_less_time_after_a_wait_for_the_databases() {
        let now = tokio::time::Instant::now();
        assert_eq!(apps_deadline(Duration::ZERO), now + BOOT_APPS_BUDGET);
        let waited = Duration::from_secs(60);
        assert_eq!(apps_deadline(waited) + waited, now + BOOT_APPS_BUDGET);
        assert_eq!(apps_deadline(BOOT_APPS_BUDGET * 2), now);
    }

    /// Dropping the future is what the time limit does to the command.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn boot_release_past_the_limit_is_killed_and_the_install_one_is_not() {
        let deadline = tokio::time::Instant::now() + BOOT_APPS_BUDGET;
        for (boot_deadline, survives) in [(Some(deadline), false), (None, true)] {
            let dir = tempfile::tempdir().unwrap();
            let config = parse_worker_config(&WorkerManifest {
                name: "slow".into(),
                release: Some("echo $$ > pid; exec sleep 20".into()),
                ..Default::default()
            });
            let pid_file = dir.path().join("pid");
            tokio::select! {
                result = run_release(dir.path(), &config, boot_deadline) => {
                    panic!("the command ended by itself: {result:?}")
                }
                () = async {
                    while !fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => {}
            }
            let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
            let running = || {
                fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                    !stat
                        .rsplit_once(')')
                        .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z'))
                })
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            while running() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(running(), survives);
        }
    }

    #[tokio::test]
    async fn state_export_gate_serializes_export_with_mutations() {
        let _plane_lock = TEST_MUTATION_PLANE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();

        // 1. Slot preso: o início do export com limite curto dá STATE_BUSY.
        let slot = claim_worker_mutation_slot(dir.path(), "gate-app", "1.0.0").unwrap();
        let error = begin_state_export(Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(error.code, "STATE_BUSY");

        // 2. Export ativo: o claim dá STATE_EXPORT_IN_PROGRESS.
        drop(slot);
        let guard = begin_state_export(Duration::from_secs(5)).await.unwrap();
        let error = claim_worker_mutation_slot(dir.path(), "gate-app", "1.0.0").unwrap_err();
        assert_eq!(error.code, "STATE_EXPORT_IN_PROGRESS");

        // 3. Depois do Drop do guard, o claim volta a funcionar.
        drop(guard);
        let slot = claim_worker_mutation_slot(dir.path(), "gate-app", "1.0.0").unwrap();
        drop(slot);
    }

    // EDG-24 (emenda 3): a dobra de caixa Unicode cobre os alias que o
    // APFS mapeia para o mesmo arquivo (`ſ` U+017F ≡ `s`, Kelvin
    // `K` U+212A ≡ `k`) — e nomes ASCII comuns continuam fora da regra.
    #[test]
    fn unicode_fold_reserved_name_matches_ascii_reserved_names() {
        // long s: `manifeſt.yaml` dobra para o manifesto ASCII
        assert_eq!(fold_reserved_name("manife\u{17F}t.yaml"), "manifest.yaml");
        // Kelvin K: dobra para o `k` ASCII
        assert_eq!(fold_reserved_name("\u{212A}"), "k");
        // marcador de release com long s
        assert!(is_release_marker_name(".edger-relea\u{17F}e"));
        // variantes de caixa ASCII continuam cobertas (G2)
        assert!(is_release_marker_name(".EDGER-RELEASE"));
        // nomes ASCII comuns continuam falsos
        assert!(!is_release_marker_name("release-notes.txt"));
        assert!(!is_enabled_marker_name("manifest.yaml"));
        assert!(!is_release_marker_name(".edger-release-abc")); // sem o sufixo .tmp
    }
}

#[cfg(test)]
mod staging_dirs_tests {
    use super::*;

    #[test]
    fn a_refusal_names_the_files_of_the_package_and_no_staging_dir() {
        let dirs = [
            PathBuf::from("/tmp/my stuff/.edger-install-AbC"),
            PathBuf::from("/srv/ação/.edger-install-9"),
        ];
        for (message, shown) in [
            (
                "failed to parse /tmp/my stuff/.edger-install-AbC/manifest.yaml: bad",
                "failed to parse manifest.yaml: bad",
            ),
            (
                "failed to parse /srv/ação/.edger-install-9/sub/manifest.yaml: bad",
                "failed to parse sub/manifest.yaml: bad",
            ),
            (
                "cannot read '/srv/ação/.edger-install-9': no space on /dev/sda",
                "cannot read 'the package': no space on /dev/sda",
            ),
            // A text of the package.
            (
                "unknown kind: see /docs/.edger-install-notes/a.md",
                "unknown kind: see /docs/.edger-install-notes/a.md",
            ),
        ] {
            assert_eq!(without_staging_dirs(message.into(), &dirs), shown);
        }
    }
}

#[cfg(test)]
mod main_file_tests {
    use super::*;

    // A zip never creates a link, so this rule is only reachable here.
    #[cfg(unix)]
    #[test]
    fn a_link_counts_only_when_it_ends_in_a_file_inside_the_package() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("package");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.ts"), "").unwrap();
        fs::write(tmp.path().join("outside.ts"), "").unwrap();
        symlink("src/app.ts", root.join("inside.ts")).unwrap();
        symlink("../outside.ts", root.join("outside.ts")).unwrap();
        symlink("gone.ts", root.join("broken.ts")).unwrap();
        symlink("src", root.join("folder.ts")).unwrap();

        for fine in ["src/app.ts", "inside.ts", "./inside.ts", "folder.ts/app.ts"] {
            assert!(is_file_inside(&root, fine), "{fine}");
        }
        let absolute = tmp.path().join("outside.ts");
        for refused in [
            "outside.ts",
            "broken.ts",
            "folder.ts",
            "src",
            "",
            absolute.to_str().unwrap(),
        ] {
            assert!(!is_file_inside(&root, refused), "{refused}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_counts_only_inside_the_package_and_by_a_relative_path() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("package");
        fs::create_dir_all(root.join("site/assets")).unwrap();
        fs::write(root.join("file"), "").unwrap();
        fs::create_dir(tmp.path().join("elsewhere")).unwrap();
        symlink("site", root.join("inside")).unwrap();
        symlink("../elsewhere", root.join("outside")).unwrap();

        for fine in ["site", "./site/", "site//assets", "inside", "inside/assets"] {
            assert!(is_folder_inside(&root, fine), "{fine}");
        }
        let absolute = root.join("site");
        for refused in [
            "file",
            "gone",
            "outside",
            "../elsewhere",
            "site/../site",
            absolute.to_str().unwrap(),
        ] {
            assert!(!is_folder_inside(&root, refused), "{refused}");
        }
    }
}

#[cfg(test)]
mod extract_zip_tests {
    use super::*;
    use std::io::Write;

    /// A zip with one entry per `(raw name, contents)`; directories are the
    /// names ending in `/`. `None` when the writer itself refuses the name.
    fn zip_with_names(entries: &[(&str, &str)]) -> Option<Vec<u8>> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, contents) in entries {
                if name.ends_with('/') {
                    writer.add_directory(*name, options).ok()?;
                } else {
                    writer.start_file(*name, options).ok()?;
                    writer.write_all(contents.as_bytes()).unwrap();
                }
            }
            writer.finish().unwrap();
        }
        Some(cursor.into_inner())
    }

    fn patch_u32(bytes: &mut [u8], signature: [u8; 4], offsets: &[usize], value: u32) {
        let start = bytes
            .windows(4)
            .position(|window| window == signature)
            .expect("signature present");
        for offset in offsets {
            bytes[start + offset..start + offset + 4].copy_from_slice(&value.to_le_bytes());
        }
    }

    /// Extracts `bytes` into `<tempdir>/dest`; returns the result, the
    /// destination and the tempdir that holds it (the destination's parent).
    fn extract(bytes: &[u8]) -> (Result<(), CoreError>, PathBuf, tempfile::TempDir) {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("dest");
        fs::create_dir(&destination).unwrap();
        let result = extract_zip(bytes, &destination, true);
        (result, destination, parent)
    }

    fn assert_nothing_escaped(destination: &Path, parent: &Path) {
        let siblings: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            siblings,
            vec![std::ffi::OsString::from("dest")],
            "something was written next to the destination"
        );
        assert!(
            fs::read_dir(destination).unwrap().next().is_none(),
            "a refused entry must not leave a file in the destination"
        );
    }

    // Mutation captured: removing the `is_contained_relative` filter (and the
    // `starts_with` guard) lets the Windows-shaped names through whenever
    // `enclosed_name` accepts them, and the matching cases go red.
    #[test]
    fn extract_zip_denies_paths_that_leave_the_destination() {
        let hostile = [
            "../x",
            "a/../../x",
            "\\\\?\\C:\\..\\x",
            "a\\..\\..\\x",
            "./../x",
            "",
            "a\0b/x",
        ];
        for name in hostile {
            let Some(bytes) = zip_with_names(&[(name, "escaped")]) else {
                // The writer refuses this name; there is no zip to feed.
                continue;
            };
            let (result, destination, parent) = extract(&bytes);
            let error = result.expect_err(&format!("{name:?} must be denied"));
            assert_eq!(error.code, "DEPLOY_PATH_DENIED", "{name:?}: {error:?}");
            assert!(
                error
                    .message
                    .starts_with("zip entry escapes package root: "),
                "{name:?}: {}",
                error.message
            );
            assert_nothing_escaped(&destination, parent.path());
        }
    }

    // zip 9.0.4 `enclosed_name` already turns these into plain relative paths
    // (`abs/x`, `x`): they are not a traversal, so the package is accepted
    // and the files land strictly inside the destination.
    #[test]
    fn extract_zip_keeps_rooted_and_drive_names_inside_the_destination() {
        for (name, landed) in [("/abs/x", "abs/x"), ("C:\\x", "x")] {
            let bytes = zip_with_names(&[(name, "inside")]).unwrap();
            let (result, destination, parent) = extract(&bytes);
            result.unwrap_or_else(|error| panic!("{name:?}: {error:?}"));
            assert_eq!(
                fs::read_to_string(destination.join(landed)).unwrap(),
                "inside"
            );
            let siblings: Vec<_> = fs::read_dir(parent.path()).unwrap().collect();
            assert_eq!(siblings.len(), 1, "{name:?} wrote outside the destination");
        }
    }

    // A directory entry that normalizes to the package root (`./` from
    // `zip -r pkg.zip .`, or `/`) is skipped, never a reason to refuse the
    // package. Mutation captured: removing that `continue` turns both cases
    // into DEPLOY_PATH_DENIED.
    #[test]
    fn extract_zip_skips_a_directory_entry_that_points_at_the_root() {
        for root_entry in ["./", "/"] {
            let bytes = zip_with_names(&[
                (root_entry, ""),
                ("manifest.yaml", "name: a\n"),
                ("index.ts", "export default {};"),
            ])
            .unwrap();
            let (result, destination, _parent) = extract(&bytes);
            result.unwrap_or_else(|error| panic!("{root_entry:?}: {error:?}"));
            let mut names: Vec<_> = fs::read_dir(&destination)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, ["index.ts", "manifest.yaml"], "{root_entry:?}");
        }
    }

    #[test]
    fn extract_zip_accepts_legitimate_names() {
        let bytes = zip_with_names(&[
            ("dir/", ""),
            ("a/b.txt", "b"),
            (".well-known/x", "x"),
            ("caf\u{e9}/\u{65e5}\u{672c}.txt", "u"),
            ("with space/a b.txt", "s"),
        ])
        .unwrap();
        let (result, destination, _parent) = extract(&bytes);
        result.unwrap();
        assert!(destination.join("dir").is_dir());
        assert_eq!(
            fs::read_to_string(destination.join("a/b.txt")).unwrap(),
            "b"
        );
        assert_eq!(
            fs::read_to_string(destination.join(".well-known/x")).unwrap(),
            "x"
        );
        assert_eq!(
            fs::read_to_string(destination.join("caf\u{e9}/\u{65e5}\u{672c}.txt")).unwrap(),
            "u"
        );
        assert_eq!(
            fs::read_to_string(destination.join("with space/a b.txt")).unwrap(),
            "s"
        );
    }

    #[test]
    fn is_contained_relative_applies_the_component_rules() {
        for name in [
            "a",
            "a/b.txt",
            ".well-known/x",
            "a b/c",
            "caf\u{e9}/x",
            "a/./b",
        ] {
            assert!(is_contained_relative(Path::new(name)), "{name:?}");
        }
        for name in [
            "",
            ".",
            "..",
            "../x",
            "a/../x",
            "/abs",
            "./x",
            "a\\b",
            "a\0b",
            "a/\\..\\x",
        ] {
            assert!(!is_contained_relative(Path::new(name)), "{name:?}");
        }
    }

    // Mutation captured: mapping the `read_to_end` error back to `deploy_io`
    // turns both cases into DEPLOY_IO and this test goes red.
    #[test]
    fn extract_zip_reports_a_malformed_entry_as_an_invalid_package() {
        // Declared size smaller than the stored content.
        let mut short = zip_with_names(&[("a.txt", "hello world")]).unwrap();
        patch_u32(&mut short, [0x50, 0x4b, 0x03, 0x04], &[18, 22], 5);
        patch_u32(&mut short, [0x50, 0x4b, 0x01, 0x02], &[20, 24], 5);
        // Wrong CRC with the right sizes.
        let mut crc = zip_with_names(&[("a.txt", "hello world")]).unwrap();
        patch_u32(&mut crc, [0x50, 0x4b, 0x03, 0x04], &[14], 0xdead_beef);
        patch_u32(&mut crc, [0x50, 0x4b, 0x01, 0x02], &[16], 0xdead_beef);

        for (label, bytes) in [("short declared size", short), ("wrong crc", crc)] {
            let (result, _destination, _parent) = extract(&bytes);
            let error = result.expect_err(label);
            assert_eq!(error.code, "DEPLOY_INVALID_PACKAGE", "{label}: {error:?}");
            assert!(
                error.message.starts_with("failed to read zip entry: "),
                "{label}: {}",
                error.message
            );
        }
    }
}

#[cfg(test)]
mod host_race_tests {
    use super::*;
    use edger_core::root_principal;
    use std::io::Write;

    fn package(name: &str, claim: &str) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let manifest = format!(
            "name: {name}\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n{claim}\n"
        );
        for (file, contents) in [("manifest.yaml", manifest.as_str()), ("index.ts", "")] {
            writer.start_file(file, options).unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn install(index: &ManifestIndex, name: &str) -> Result<InstallTransaction, CoreError> {
        let mut key = root_principal();
        key.is_root = false;
        key.workers = vec![name.to_string()];
        key.hosts = Some(vec!["livre.test".to_string()]);
        let package = package(name, "hosts: [\"livre.test\"]");
        install_worker_from_zip(index, &key, &package, None, false, false, None)
    }

    /// Both keys may claim the free host and both installs pass the check;
    /// the second one to reach the index loses and leaves no file.
    #[test]
    fn two_installs_that_pass_the_check_for_one_host_leave_a_single_owner() {
        let _plane = TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        let index =
            crate::manifest_loader::load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        index.set_install_before_insert_for_test(Box::new(|index| {
            install(index, "segundo").unwrap();
        }));

        let error = install(&index, "primeiro").unwrap_err();
        assert_eq!(error.code, "COLLISION");
        assert_eq!(index.host_owner("livre.test").as_deref(), Some("segundo"));
        assert_eq!(index.worker_refs().len(), 1);
        let left = left_in(root.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with("segundo"), "{left:?}");
    }

    fn install_based(index: &ManifestIndex, name: &str) -> Result<InstallTransaction, CoreError> {
        let package = package(name, "base: /shop");
        install_worker_from_zip(index, &root_principal(), &package, None, false, false, None)
    }

    fn left_in(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// (EDG-101) The same for one `base`.
    #[test]
    fn two_installs_that_pass_the_check_for_one_base_leave_a_single_owner() {
        let _plane = TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        let index =
            crate::manifest_loader::load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        index.set_install_before_insert_for_test(Box::new(|index| {
            install_based(index, "segundo").unwrap();
        }));

        let error = install_based(&index, "primeiro").unwrap_err();
        assert_eq!(error.code, "COLLISION");
        assert_eq!(index.worker_refs().len(), 1);
        let left = left_in(root.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with("segundo"), "{left:?}");
    }

    /// (EDG-116) A files upload that registers the host between the check and
    /// the insertion of an install keeps it.
    #[test]
    fn an_upload_during_an_install_keeps_the_host_it_registered() {
        let _plane = TEST_MUTATION_PLANE_LOCK.blocking_lock();
        let root = tempfile::tempdir().unwrap();
        let index =
            crate::manifest_loader::load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        install_based(&index, "segundo").unwrap();
        index.set_install_before_insert_for_test(Box::new(|index| {
            let uploaded = WorkerManifest {
                hosts: vec!["livre.test".into()],
                ..Default::default()
            };
            index
                .reserve_disk_claims("segundo", "1.0.0", &[uploaded])
                .unwrap();
        }));
        assert_eq!(install(&index, "primeiro").unwrap_err().code, "COLLISION");
        assert_eq!(left_in(root.path()).len(), 1);
    }
}
