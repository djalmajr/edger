//! In-memory manifest index for routing tests (story 05.02).
//!
//! Full multi-dir loading lands in story 07.01.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use edger_core::{
    create_worker_ref, ignored_manifest_values, is_dns_name, normalize_host_alias,
    parse_namespaced_name, principal_can_access_optional_namespace, principal_can_access_worker,
    principal_can_claim_host, AdminWorkerHealthCheckInfo, AdminWorkerInfo, AdminWorkerLimits,
    ApiKeyPrincipal, AppAddress, CoreError, ExecutionKind, WorkerHealthCheckMode, WorkerManifest,
    WorkerOrigin, WorkerRef, WorkerVisibility,
};

use crate::apps_origin::{AppsUrl, HostSurface};
use crate::deploy::shortened;
use crate::js_engine::JsEngine;
use crate::router::{PathParser, PluginRef};
use crate::routing_policy::{
    cohort_bucket, version_for_weight_bucket, RoutingPolicy, RoutingPolicyTable,
};

/// (EDG-103) Hosts the operator keeps for the control plane: no app may own
/// one, so a request to them is always answered as an owner-less host.
#[derive(Clone, Debug, Default)]
pub struct ReservedHosts {
    console: BTreeSet<String>,
    /// (EDG-118) The address of the apps, whose host no app may own either.
    apps: Option<AppsUrl>,
}

impl ReservedHosts {
    pub const VAR: &'static str = "EDGER_RESERVED_HOSTS";
    pub const APPS_URL_VAR: &'static str = AppsUrl::VAR;

    /// Parse the comma-separated value of `EDGER_RESERVED_HOSTS`. Empty items
    /// are skipped. An item that could never match a request (a URL, a
    /// wildcard, two hosts joined by `;`, a non-ASCII name) is an error:
    /// skipping it would leave the host open without the operator knowing.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let mut hosts = BTreeSet::new();
        for item in raw.split(',') {
            if item.trim().is_empty() {
                continue;
            }
            let host = plain_host(item).ok_or_else(|| {
                CoreError::new(
                    "VALIDATION_ERROR",
                    format!(
                        "{}: invalid host {item:?}: expected a plain host name (letters, digits, '-', '_' and dots; punycode for an internationalized name)",
                        Self::VAR
                    ),
                )
            })?;
            hosts.insert(host);
        }
        Ok(Self {
            console: hosts,
            apps: None,
        })
    }

    /// (EDG-118) Add the value of `EDGER_APPS_URL`; an empty one changes
    /// nothing. Without a console host there is no address to separate the
    /// apps from, and a console host cannot be the one of the apps.
    pub fn with_apps_url(mut self, raw: &str) -> Result<Self, CoreError> {
        self.apps = AppsUrl::parse(raw)?;
        let Some(apps) = &self.apps else {
            return Ok(self);
        };
        if self.console.is_empty() {
            return Err(AppsUrl::refused(
                raw,
                &format!("{} has to list the console host", Self::VAR),
            ));
        }
        if self.console.contains(&apps.host) {
            return Err(AppsUrl::refused(
                raw,
                &format!("its host is also in {}", Self::VAR),
            ));
        }
        Ok(self)
    }

    /// (EDG-118) What answers a request to `authority`, the one it was routed
    /// by. No header but `Host` counts, and no credential does.
    fn surface(&self, authority: Option<&str>) -> HostSurface {
        let Some(apps) = &self.apps else {
            return HostSurface::Shared;
        };
        match authority.and_then(|host| normalize_host_alias(host).ok().flatten()) {
            Some(host) if host == apps.host => HostSurface::Apps,
            Some(host) if self.console.contains(&host) => HostSurface::Console,
            _ => HostSurface::Shared,
        }
    }

    /// Split normalized aliases into the ones an app may own and the
    /// reserved ones.
    fn split(&self, aliases: Vec<String>) -> (Vec<String>, Vec<String>) {
        aliases.into_iter().partition(|alias| !self.reserves(alias))
    }

    fn reserves(&self, alias: &str) -> bool {
        self.console.contains(alias) || self.apps.as_ref().is_some_and(|apps| apps.host == alias)
    }
}

/// The normalized form of a plain host name, or `None` for anything else.
pub(crate) fn plain_host(raw: &str) -> Option<String> {
    normalize_host_alias(raw)
        .ok()
        .flatten()
        .filter(|host| is_dns_name(host))
}

#[derive(Clone, Debug)]
pub struct ManifestEntry {
    pub worker: WorkerRef,
    pub plugin_base: Option<String>,
    pub origin: WorkerOrigin,
    pub staged: bool,
    /// Hosts normalizados que o manifesto desta versão declara. O host
    /// pertence ao nome do worker; a versão que responde precisa listá-lo.
    /// Nunca contém um host reservado pelo operador (EDG-103).
    pub hosts: Vec<String>,
    /// (EDG-116) What the manifest now on disk declares. It counts for the
    /// ownership only; the version is served as it was loaded.
    pub(crate) on_disk: DiskClaims,
    /// (EDG-141) When this version entered the index. A new load of the index
    /// (`replace_with`) keeps it.
    pub(crate) indexed_at: std::time::Instant,
}

/// (EDG-116) The hosts and the `base` declared by the root manifest of a
/// version on disk, which a files upload or delete can change after the load.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiskClaims {
    hosts: Vec<String>,
    bases: Vec<String>,
}

impl DiskClaims {
    /// An alias that does not normalize is left for the index validation, and
    /// a reserved host or `base` is never owned.
    fn declared(
        state: &ManifestIndexState,
        manifest: &WorkerManifest,
        origin: WorkerOrigin,
    ) -> Self {
        let aliases = manifest
            .hosts
            .iter()
            .filter_map(|host| normalize_host_alias(host).ok().flatten())
            .collect();
        Self {
            hosts: state.reserved_hosts.split(aliases).0,
            bases: claimable_base(manifest, origin).0.into_iter().collect(),
        }
    }

    /// Add everything `entry` declares, as loaded and on disk.
    fn keep_all_of(&mut self, entry: &ManifestEntry) {
        self.hosts
            .extend(entry.hosts.iter().chain(&entry.on_disk.hosts).cloned());
        self.bases.extend(
            entry
                .plugin_base
                .iter()
                .chain(&entry.on_disk.bases)
                .cloned(),
        );
    }
}

impl ManifestEntry {
    fn declares_host(&self, host: &str) -> bool {
        self.hosts
            .iter()
            .chain(&self.on_disk.hosts)
            .any(|declared| declared == host)
    }

    fn declares_base(&self, base: &str) -> bool {
        self.plugin_base
            .iter()
            .chain(&self.on_disk.bases)
            .any(|declared| base_owner_key(declared) == base_owner_key(base))
    }
}

/// (EDG-101) Whether an index insertion may give an app a `base` that another
/// app declares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BaseClaim {
    /// An install: refused with `COLLISION`.
    New,
    /// What is already on disk (boot, rescan, undone delete): kept, with a `warn`,
    /// so that no app goes down because of it.
    Loaded,
}

/// One flag assignment of an enable/disable operation: the version, the
/// directory that carries its persisted toggle and the value the operation
/// assigns. `prior` is the toggle the version carried before the operation
/// (`None` = no persisted toggle), recorded so a failed apply can restore
/// exactly what was on disk.
#[derive(Clone, Debug)]
pub struct WorkerEnabledChange {
    pub version: String,
    pub dir: PathBuf,
    pub enabled: bool,
    pub prior: Option<bool>,
}

/// The full effect of an enable/disable operation, computed without
/// mutating: the target version, the versions whose flag the operation
/// assigns (the cPanel special case lists every version, not only the
/// target) and whether the default-version pointer is dropped.
#[derive(Clone, Debug)]
pub struct WorkerEnabledPlan {
    pub name: String,
    pub target_version: String,
    /// Directory of the target version (its persisted toggle and the
    /// default-version pointer that may be dropped).
    pub target_dir: PathBuf,
    /// The `AdminWorkerInfo` the operation reports (the target, with the
    /// flag the operation assigns).
    pub info: AdminWorkerInfo,
    pub changes: Vec<WorkerEnabledChange>,
    /// The default-version pointer of `name` is dropped by the operation.
    pub removes_default: bool,
    /// (EDG-98) The version the public unversioned route served right before
    /// the operation (`None` when nothing resolved).
    pub default_before: Option<String>,
    /// (EDG-221) The version it serves right after the operation, read under
    /// the same write lock that applied it, so a change that comes next never
    /// shows here. `None` in a plan that was not applied yet.
    pub default_after: Option<String>,
}

/// The versions that an enable or a disable is about.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Toggled<'a> {
    /// The newest one when the version is not given.
    One(Option<&'a str>),
    /// (EDG-221) The whole app, only to turn it off.
    EveryOff,
}

/// (EDG-98) One indexed version as seen by the retention rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionCandidate<'a> {
    pub version: &'a str,
    pub enabled: bool,
    pub staged: bool,
    /// `visibility: internal`: a draft that is never the default.
    pub internal: bool,
    /// Shipped in the image (`CoreBundled`): its directory is read-only there,
    /// so it carries no marker.
    pub bundled: bool,
    /// The version carries weight in the routing policy of the app.
    pub weighted: bool,
}

/// (EDG-98) The versions a default change `previous -> current` turns off:
/// every enabled version except the new default, the previous default, the
/// staged ones, the internal drafts (they are never the default, so no
/// release replaces them), the bundled ones (read-only in the image) and the
/// ones that carry weight in the routing policy. Pure; sorted by semver
/// (versions that do not parse come first, by text).
pub fn versions_to_retire(
    candidates: &[RetentionCandidate<'_>],
    current: &str,
    previous: &str,
) -> Vec<String> {
    let mut retired: Vec<&str> = candidates
        .iter()
        .filter(|candidate| candidate.enabled)
        .filter(|candidate| !candidate.staged && !candidate.internal)
        .filter(|candidate| !candidate.bundled && !candidate.weighted)
        .map(|candidate| candidate.version)
        .filter(|version| *version != current && *version != previous)
        .collect();
    retired.sort_by_cached_key(|version| (semver::Version::parse(version).ok(), *version));
    retired.into_iter().map(str::to_owned).collect()
}

/// (EDG-98) The effect of a retention pass, computed without mutating.
/// `changes` also carries `enabled: true` for a version that stays enabled
/// in memory while its marker says `enabled=false` (a promote turns a
/// disabled version on in memory only, and the pointer that kept it alive
/// across restarts has just moved away).
#[derive(Clone, Debug)]
pub(crate) struct VersionRetirementPlan {
    pub(crate) changes: Vec<WorkerEnabledChange>,
    /// The versions turned off, sorted by semver.
    pub(crate) retired: Vec<WorkerRef>,
}

/// (EDG-222) Which versions stay when another one starts to answer.
#[derive(Clone, Debug)]
pub(crate) struct KeepRule {
    /// How many of the newest, for an app whose manifest does not say; zero keeps
    /// every version.
    pub(crate) keep: u32,
    /// The one that answered before the change.
    pub(crate) previous: Option<String>,
}

/// The version is not old any more: it stays.
pub(crate) const VERSION_KEPT: &str = "VERSION_KEPT";

/// Two enable/disable plans move the same flags the same way (the disk
/// half and the in-memory half must apply the identical change set; `prior`
/// and `dir` may legitimately differ — the disk already carries the values
/// the first plan wrote).
fn plan_effects_match(left: &WorkerEnabledPlan, right: &WorkerEnabledPlan) -> bool {
    left.name == right.name
        && left.target_version == right.target_version
        && left.removes_default == right.removes_default
        && {
            let mut left: Vec<(String, bool)> = left
                .changes
                .iter()
                .map(|change| (change.version.clone(), change.enabled))
                .collect();
            let mut right: Vec<(String, bool)> = right
                .changes
                .iter()
                .map(|change| (change.version.clone(), change.enabled))
                .collect();
            left.sort();
            right.sort();
            left == right
        }
}

/// (EDG-21 test hook) the one-shot apply callback installed on the index
/// by `set_persist_worker_enabled_before_apply_for_test`.
#[cfg(test)]
type PersistApplyHook = Box<dyn Fn(&ManifestIndex) + Send>;

/// Minimal manifest index used by `resolve_route`.
pub struct ManifestIndex {
    inner: Arc<RwLock<ManifestIndexState>>,
    /// (EDG-21 test hook) one-shot callback run by `persist_worker_enabled`
    /// between the disk half and the in-memory apply. It lives on the index
    /// instance (not in a global), so parallel tests that park or poison the
    /// apply never see each other's hook; clones carry an empty hook.
    #[cfg(test)]
    persist_enabled_apply_hook: std::sync::Mutex<Option<PersistApplyHook>>,
    /// (EDG-98 test hook) one-shot callback run by the retention pass right
    /// before it claims the mutation slots; same per-instance rule as above.
    #[cfg(test)]
    retirement_claim_hook: std::sync::Mutex<Option<PersistApplyHook>>,
    /// (EDG-103 test hook) one-shot callback run by an install between the
    /// last check of the claims and the index insertion; same rule as above.
    #[cfg(test)]
    install_insert_hook: std::sync::Mutex<Option<PersistApplyHook>>,
}

impl Clone for ManifestIndex {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            #[cfg(test)]
            persist_enabled_apply_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            retirement_claim_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            install_insert_hook: std::sync::Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for ManifestIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManifestIndex").finish()
    }
}

impl Default for ManifestIndex {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(ManifestIndexState::default())),
            #[cfg(test)]
            persist_enabled_apply_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            retirement_claim_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            install_insert_hook: std::sync::Mutex::new(None),
        }
    }
}

/// (EDG-163) What the index and the disk say about an app.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Installation {
    No,
    Installed,
    /// This directory cannot be read, and why: it may have the app.
    Unknown(PathBuf, String),
}

impl ManifestIndex {
    #[cfg(test)]
    pub(crate) fn set_persist_worker_enabled_before_apply_for_test(
        &self,
        hook: Option<PersistApplyHook>,
    ) {
        *self
            .persist_enabled_apply_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(crate) fn take_persist_worker_enabled_before_apply_hook(&self) -> Option<PersistApplyHook> {
        self.persist_enabled_apply_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    #[cfg(test)]
    pub(crate) fn set_retirement_before_claim_for_test(&self, hook: PersistApplyHook) {
        *self
            .retirement_claim_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_install_before_insert_for_test(&self, hook: PersistApplyHook) {
        *self
            .install_insert_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn take_install_before_insert_hook(&self) -> Option<PersistApplyHook> {
        self.install_insert_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    #[cfg(test)]
    pub(crate) fn take_retirement_before_claim_hook(&self) -> Option<PersistApplyHook> {
        self.retirement_claim_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

#[derive(Clone, Debug, Default)]
struct ManifestIndexState {
    entries: HashMap<String, Vec<ManifestEntry>>,
    default_versions: HashMap<String, String>,
    // host normalizado -> nome do worker dono do domínio; a versão que
    // responde é a que o nome serve no momento e precisa declarar o host.
    host_routes: HashMap<String, String>,
    /// Every declared `base` except `/`, of every version. Which version
    /// answers is decided per request (`served_base`).
    plugins: Vec<PluginRef>,
    core_bundled_roots: Vec<PathBuf>,
    core_overlay_root: Option<PathBuf>,
    user_roots: Vec<PathBuf>,
    /// Política por nome completo. Ausência = comportamento antigo.
    /// Remover ou reinserir uma versão não reescreve este mapa: o snapshot
    /// guarda os nomes originais e não transfere peso para outra versão.
    routing_policies: RoutingPolicyTable,
    /// (EDG-103) Fixed at construction and shared by every clone of the index.
    reserved_hosts: ReservedHosts,
    /// (EDG-152) Fixed at construction, like the reserved hosts.
    js_engine: JsEngine,
}

impl ManifestIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// (EDG-103) An empty index that never gives one of `reserved` to an app.
    pub fn with_reserved_hosts(reserved: ReservedHosts) -> Self {
        let index = Self::default();
        index
            .inner
            .write()
            .expect("manifest index lock")
            .reserved_hosts = reserved;
        index
    }

    /// (EDG-152) The same index for an installation that runs its JS apps on
    /// `engine`. Call it before the first version is added.
    pub fn with_js_engine(self, engine: JsEngine) -> Self {
        self.inner.write().expect("manifest index lock").js_engine = engine;
        self
    }

    pub(crate) fn js_engine(&self) -> JsEngine {
        // Written only at construction, as in `host_surface`.
        let state = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        state.js_engine
    }

    pub(crate) fn reserved_hosts(&self) -> ReservedHosts {
        self.inner
            .read()
            .map(|state| state.reserved_hosts.clone())
            .unwrap_or_default()
    }

    /// (EDG-118) What answers on the host of a request.
    pub(crate) fn host_surface(&self, authority: Option<&str>) -> HostSurface {
        // The hosts are written only at construction, so a poisoned lock still
        // has the right ones, and never opens an address to the other side.
        let state = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        state.reserved_hosts.surface(authority)
    }

    /// (EDG-118) The origin of the apps without a host of their own, when it is
    /// not the one of the console.
    pub fn apps_url(&self) -> Option<String> {
        let state = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let apps = state.reserved_hosts.apps.as_ref();
        apps.map(|apps| apps.origin.clone())
    }

    /// (EDG-115) A copy that shares nothing with this index. A clone is only
    /// another handle to the same one.
    pub(crate) fn detached(&self) -> Result<Self, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?.clone();
        let copy = Self::default();
        *copy.inner.write().map_err(|_| lock_err())? = state;
        Ok(copy)
    }

    /// (EDG-115) Put the content of `fresh` in this index at once, for every
    /// handle to it.
    pub(crate) fn replace_with(&self, fresh: &Self) -> Result<(), CoreError> {
        let mut state = fresh.inner.read().map_err(|_| lock_err())?.clone();
        let mut current = self.inner.write().map_err(|_| lock_err())?;
        for (name, bucket) in &mut state.entries {
            for entry in bucket {
                let version = &entry.worker.version;
                if let Some(served) = indexed_entry(&current, name, version) {
                    entry.indexed_at = served.indexed_at;
                }
            }
        }
        *current = state;
        Ok(())
    }

    /// (EDG-115) Add the version that `serving` has in `dir`, as it is there,
    /// except for an enabled marker that can still be read. `false`, and nothing
    /// changes, when it has none or when another directory of this index took
    /// its `name@version` or one of its hosts.
    pub(crate) fn adopt(&self, serving: &Self, dir: &Path) -> bool {
        let (Ok(from), Ok(mut state)) = (serving.inner.read(), self.inner.write()) else {
            return false;
        };
        let Some(mut entry) = from
            .entries
            .values()
            .flatten()
            .find(|entry| entry.worker.dir == dir)
            .cloned()
        else {
            return false;
        };
        let name = entry.worker.name.clone();
        let taken = state.entries.get(&name).is_some_and(|bucket| {
            bucket
                .iter()
                .any(|other| other.worker.version == entry.worker.version)
        });
        if taken || refuse_taken_hosts(&state, &name, &entry.hosts).is_err() {
            return false;
        }
        if let Ok(Some(enabled)) = crate::deploy::read_enabled_override(dir) {
            entry.worker.config.enabled = enabled;
        }
        let on_disk = std::mem::take(&mut entry.on_disk.hosts);
        entry.on_disk.hosts = on_disk
            .into_iter()
            .filter(|host| !other_app_declares(&state, &name, |entry| entry.declares_host(host)))
            .collect();
        state.plugins.extend(
            from.plugins
                .iter()
                .filter(|plugin| plugin.dir == dir)
                .cloned(),
        );
        sort_plugins(&mut state.plugins);
        state.entries.entry(name.clone()).or_default().push(entry);
        rebuild_host_routes(&mut state, &name);
        true
    }

    /// (EDG-103) Refuse a manifest that claims a console path (`base`) or a
    /// reserved host. For the routes that can still refuse before writing
    /// anything; whatever is already on disk is indexed without the claim
    /// instead (`claimable_base`, `claimable_host_aliases`). An alias that
    /// does not normalize is left for the index validation.
    fn refuse_reserved_claims(
        &self,
        manifest: &WorkerManifest,
        origin: WorkerOrigin,
    ) -> Result<(), CoreError> {
        if let (_, Some(base)) = claimable_base(manifest, origin) {
            return Err(CoreError::new(
                "CORE_NAME_RESERVED",
                format!("base is reserved for a core app: {base}"),
            ));
        }
        let aliases = manifest
            .hosts
            .iter()
            .filter_map(|host| normalize_host_alias(host).ok().flatten())
            .collect();
        let state = self.inner.read().map_err(|_| lock_err())?;
        let (_, reserved) = state.reserved_hosts.split(aliases);
        // The code is repeated in the message because an MCP tool failure
        // carries only the status and the message.
        match reserved.first() {
            Some(host) => Err(CoreError::new(
                "HOST_RESERVED",
                format!("host is reserved by the operator (HOST_RESERVED): {host}"),
            )),
            None => Ok(()),
        }
    }

    /// (EDG-109) The single rule for what a version-root manifest may claim:
    /// the identity of the app it belongs to, no console path and no reserved
    /// host, no host of another app, no new host the principal may not claim
    /// (EDG-103) and a `release` command only from root.
    /// Install, files upload and files delete apply it to every manifest they
    /// bring or put in effect. `identity` is the one the load would give it.
    pub(crate) fn refuse_manifest_claims(
        &self,
        owner: &ManifestOwner,
        manifest: &WorkerManifest,
        identity: &(String, String),
    ) -> Result<(), CoreError> {
        // EDG-24: the command runs outside the Deno sandbox, as a subprocess
        // of the EdgeR process.
        if declares_release(manifest) && !owner.principal.is_root {
            return Err(CoreError::new(
                "RELEASE_REQUIRES_ROOT",
                "only root may declare a release command",
            ));
        }
        owner.refuse_other_identity(identity)?;
        self.refuse_reserved_claims(manifest, owner.origin)?;
        self.refuse_hosts(owner, manifest)?;
        let state = self.inner.read().map_err(|_| lock_err())?;
        let (base, _) = claimable_base(manifest, owner.origin);
        refuse_taken_base(&state, owner.name, base.as_deref())
    }

    /// (EDG-116) Make the app the owner of what `manifests` declare, before they
    /// are written to the version directory. The check and the registration are
    /// one step, and the current claims of the version stay. The routes do not
    /// change. `settle_disk_claims` must follow, whatever the write answers.
    pub(crate) fn reserve_disk_claims(
        &self,
        name: &str,
        version: &str,
        manifests: &[WorkerManifest],
    ) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let Some(origin) = version_entry(&mut state, name, version).map(|entry| entry.origin)
        else {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker {name}@{version} not found"),
            ));
        };
        let mut reserved = DiskClaims::default();
        for manifest in manifests {
            let declared = DiskClaims::declared(&state, manifest, origin);
            refuse_taken_hosts(&state, name, &declared.hosts)?;
            refuse_taken_base(&state, name, declared.bases.first().map(String::as_str))?;
            reserved.hosts.extend(declared.hosts);
            reserved.bases.extend(declared.bases);
        }
        if let Some(entry) = version_entry(&mut state, name, version) {
            entry.on_disk.hosts.extend(reserved.hosts);
            entry.on_disk.bases.extend(reserved.bases);
        }
        Ok(())
    }

    /// (EDG-116) The claims of the version are the ones of `manifest`, the one
    /// now in effect on disk, next to the ones it was loaded with.
    pub(crate) fn settle_disk_claims(&self, name: &str, version: &str, manifest: &WorkerManifest) {
        let secrets = self.workerd_secrets_on_disk(name, version, manifest);
        let Ok(mut state) = self.inner.write() else {
            return;
        };
        let Some(origin) = version_entry(&mut state, name, version).map(|entry| entry.origin)
        else {
            return;
        };
        let declared = DiskClaims::declared(&state, manifest, origin);
        if let Some(entry) = version_entry(&mut state, name, version) {
            entry.on_disk = declared;
            if let Some(config) = secrets {
                entry.worker.config.secrets = config.secrets;
                entry.worker.config.secret_versions = config.secret_versions;
                entry.worker.config.workerd_secrets = config.workerd_secrets;
                entry.worker.config.wrangler_config = config.wrangler_config;
            }
        }
    }

    /// (EDG-152) On workerd each process reads the wrangler file again, so the
    /// secrets and the place of that file (EDG-165) are what follows the files
    /// without a load: with the old names here, a changed pair of lists would
    /// never agree, and with the old place a moved file would never be found.
    fn workerd_secrets_on_disk(
        &self,
        name: &str,
        version: &str,
        manifest: &WorkerManifest,
    ) -> Option<edger_core::WorkerConfig> {
        let engine = self.js_engine();
        let mut worker = {
            let mut state = self.inner.write().ok()?;
            version_entry(&mut state, name, version)?.worker.clone()
        };
        if !engine.uses_wrangler_config(&worker) {
            return None;
        }
        worker.config.secrets = manifest.secrets.clone().unwrap_or_default();
        worker.config.secret_versions = manifest.secret_versions.clone().unwrap_or_default();
        worker.config.wrangler_config = manifest.wrangler_config.clone();
        engine.read_secrets(&mut worker);
        Some(worker.config)
    }

    /// Refuse a manifest that declares a host registered by another app
    /// (EDG-107), with the rule of the index insertion, or a host the app does
    /// not own yet and the principal may not claim (EDG-103). Every version of
    /// the app counts as the owner, a disabled or a staged one too. An alias
    /// that does not normalize is left for the index validation.
    fn refuse_hosts(
        &self,
        owner: &ManifestOwner,
        manifest: &WorkerManifest,
    ) -> Result<(), CoreError> {
        let hosts: Vec<String> = manifest
            .hosts
            .iter()
            .filter_map(|host| normalize_host_alias(host).ok().flatten())
            .collect();
        let state = self.inner.read().map_err(|_| lock_err())?;
        refuse_taken_hosts(&state, owner.name, &hosts)?;
        let owned = |host: &String| {
            state
                .entries
                .get(owner.name)
                .is_some_and(|bucket| bucket.iter().any(|entry| entry.declares_host(host)))
        };
        // The code is repeated in the message because an MCP tool failure
        // carries only the status and the message.
        match hosts
            .iter()
            .find(|host| !owned(host) && !principal_can_claim_host(owner.principal, host))
        {
            Some(host) => Err(CoreError::new(
                "HOST_NOT_ALLOWED",
                format!(
                    "{} does not own the host and the credential may not claim it (HOST_NOT_ALLOWED): {host}",
                    owner.name
                ),
            )),
            None => Ok(()),
        }
    }

    pub fn with_homepage(self, worker: WorkerRef) -> Self {
        {
            let mut state = self.inner.write().expect("manifest index lock");
            if let Some(entry) = version_entry(&mut state, &worker.name, &worker.version) {
                entry.plugin_base = Some("/".into());
            }
        }
        self
    }

    pub fn insert(&mut self, dir: PathBuf, manifest: WorkerManifest) -> Result<(), CoreError> {
        self.insert_with_origin(dir, manifest, WorkerOrigin::User)
    }

    /// Add a version that is already on disk. One with values that an install
    /// refuses (`ignored_manifest_values`) loads, with one `warn`.
    pub fn insert_with_origin(
        &mut self,
        dir: PathBuf,
        manifest: WorkerManifest,
        origin: WorkerOrigin,
    ) -> Result<(), CoreError> {
        let ignored = ignored_manifest_values(&manifest);
        let (name, version) = (manifest.name.clone(), manifest.version.clone());
        self.insert_entry(dir, manifest, origin, BaseClaim::Loaded)?;
        if !ignored.is_empty() {
            let values: Vec<_> = ignored
                .iter()
                .map(|ignored| (ignored.field, shortened(&ignored.value)))
                .collect();
            tracing::warn!(
                worker = ?shortened(&name),
                version = ?shortened(version.as_deref().unwrap_or("latest")),
                ?values,
                "manifest values that EdgeR does not understand are ignored, and the default of each field applies; an install refuses them"
            );
        }
        Ok(())
    }

    /// Add a version being installed: a `base` of another app is a `COLLISION`.
    pub(crate) fn insert_installed(
        &mut self,
        dir: PathBuf,
        manifest: WorkerManifest,
        origin: WorkerOrigin,
    ) -> Result<(), CoreError> {
        self.insert_entry(dir, manifest, origin, BaseClaim::New)
    }

    fn insert_entry(
        &mut self,
        dir: PathBuf,
        manifest: WorkerManifest,
        origin: WorkerOrigin,
        claim: BaseClaim,
    ) -> Result<(), CoreError> {
        let mut worker = create_worker_ref(dir, manifest.clone())?;
        let staged = crate::deploy::worker_is_staged(&worker.dir)?;
        // EDG-21: a persisted operator toggle wins over the manifest value
        // (boot, rescan and readmission all load through here, before any
        // minProcesses prewarm runs).
        if let Some(enabled) = crate::deploy::read_enabled_override(&worker.dir)? {
            worker.config.enabled = enabled;
        }
        crate::app_env::apply(&mut worker.config, &worker.dir)?;
        self.js_engine().complete(&mut worker, &manifest);
        validate_origin_identity(&worker.name, origin)?;
        let key = worker.name.clone();
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        if state
            .entries
            .get(&key)
            .is_some_and(|bucket| bucket.iter().any(|e| e.worker.version == worker.version))
        {
            return Err(CoreError::new(
                "COLLISION",
                format!("duplicate worker {}@{}", worker.name, worker.version),
            ));
        }

        let (host_aliases, reserved_hosts) = claimable_host_aliases(&state, &manifest)?;
        // O domínio pertence ao nome do worker: colide apenas se o dono
        // registrado for outro nome. Versões do mesmo nome podem repetir o
        // host desde a instalação, inclusive staged (reserva para o promote).
        refuse_taken_hosts(&state, &worker.name, &host_aliases)?;

        let (plugin_base, reserved_base) = claimable_base(&manifest, origin);
        let shared_base = admit_base(&state, &worker.name, plugin_base.as_deref(), claim)?;
        let on_disk = DiskClaims::declared(&state, &manifest, origin);
        // cPanel: o boot carrega o bundled antes do overlay (D8 item 3), então
        // uma versão habilitada e não staged mais ANTIGA não pode desabilitar a
        // versão habilitada e não staged mais NOVA: entra desabilitada e as
        // existentes não mudam. Versão semver inválida mantém o comportamento
        // atual (a última inserida vence).
        if key == "cpanel" && worker.config.enabled && !staged {
            let newer_active_exists = state.entries.get(&key).is_some_and(|entries| {
                has_newer_enabled_non_staged_version(entries, &worker.version)
            });
            if newer_active_exists {
                worker.config.enabled = false;
            } else if let Some(entries) = state.entries.get_mut(&key) {
                for entry in entries {
                    entry.worker.config.enabled = false;
                }
            }
        }

        let version = worker.version.clone();
        let unroutable = (worker.config.enabled && !staged && !is_routable_version(&version))
            .then_some(worker.config.visibility);
        let entry = ManifestEntry {
            plugin_base,
            origin,
            worker,
            staged,
            hosts: host_aliases,
            on_disk,
            indexed_at: std::time::Instant::now(),
        };
        register_plugin(&mut state, &entry, &manifest);
        state.entries.entry(key.clone()).or_default().push(entry);
        rebuild_host_routes(&mut state, &key);
        drop(state);
        warn_reserved_claims(&key, &version, reserved_base.as_deref(), &reserved_hosts);
        warn_shared_base(&key, &version, shared_base.as_deref());
        match unroutable {
            None => {}
            Some(WorkerVisibility::Public) => tracing::warn!(
                worker = ?key,
                version = ?version,
                "this version is not a full semantic version nor `latest`: while it is enabled, the app answers neither `/<name>/` nor its base; install the app again with a full version, such as 1.0.0, and disable or delete this one"
            ),
            Some(WorkerVisibility::Internal) => tracing::warn!(
                worker = ?key,
                version = ?version,
                "this internal version is not a full semantic version nor `latest`: only a request for exactly this version gets it, and the other versions of the app answer without it; install it again with a full version, such as 1.0.0, and disable or delete this one"
            ),
        }
        Ok(())
    }

    /// D19: `true` só quando `name == "cpanel"` e existe outra entrada com
    /// semver estritamente maior que `version`, habilitada e não staged.
    /// Versões que não são semver (a consultada ou a existente) não contam.
    pub fn cpanel_version_is_older_than_active(&self, name: &str, version: &str) -> bool {
        if name != "cpanel" {
            return false;
        }
        let Ok(state) = self.inner.read() else {
            return false;
        };
        state
            .entries
            .get(name)
            .is_some_and(|entries| has_newer_enabled_non_staged_version(entries, version))
    }

    /// Atomically replace the indexed manifest for one existing version by the
    /// one being installed over it, preserving its explicit default-version
    /// pointer. A `base` of another app is a `COLLISION`. The app goes on owning
    /// what the previous version declared until `settle_disk_claims` (commit) or
    /// `restore_replaced` (rollback) with the entry returned here.
    pub(crate) fn replace_installed(
        &self,
        dir: PathBuf,
        manifest: WorkerManifest,
        origin: WorkerOrigin,
    ) -> Result<ManifestEntry, CoreError> {
        let mut worker = create_worker_ref(dir, manifest.clone())?;
        let staged = crate::deploy::worker_is_staged(&worker.dir)?;
        // EDG-21: a persisted operator toggle wins over the manifest value (a
        // force reinstall lands a fresh dir without the marker).
        if let Some(enabled) = crate::deploy::read_enabled_override(&worker.dir)? {
            worker.config.enabled = enabled;
        }
        crate::app_env::apply(&mut worker.config, &worker.dir)?;
        self.js_engine().complete(&mut worker, &manifest);
        validate_origin_identity(&worker.name, origin)?;
        let key = worker.name.clone();
        let (plugin_base, reserved_base) = claimable_base(&manifest, origin);
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let (host_aliases, reserved_hosts) = claimable_host_aliases(&state, &manifest)?;
        let (position, previous) = {
            let bucket = state
                .entries
                .get(&key)
                .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {key}")))?;
            let position = bucket
                .iter()
                .position(|entry| entry.worker.version == worker.version)
                .ok_or_else(|| {
                    CoreError::new(
                        "NOT_FOUND",
                        format!("worker {}@{} not found", worker.name, worker.version),
                    )
                })?;
            (position, bucket[position].clone())
        };
        if previous.origin == WorkerOrigin::CoreBundled {
            return Err(CoreError::new(
                "CORE_BUNDLED_IMMUTABLE",
                format!(
                    "bundled core worker {}@{} cannot be replaced",
                    worker.name, worker.version
                ),
            ));
        }
        if previous.origin != origin || previous.worker.dir != worker.dir {
            return Err(CoreError::new(
                "DEPLOY_TARGET_MISMATCH",
                format!(
                    "replacement target for {}@{} does not match the indexed deployment",
                    worker.name, worker.version
                ),
            ));
        }
        refuse_taken_hosts(&state, &worker.name, &host_aliases)?;
        refuse_taken_base(&state, &worker.name, plugin_base.as_deref())?;

        let mut on_disk = DiskClaims::declared(&state, &manifest, origin);
        on_disk.keep_all_of(&previous);
        unregister_plugins(&mut state, &key, &previous.worker.dir);
        let replacement = ManifestEntry {
            worker,
            plugin_base,
            origin,
            staged,
            hosts: host_aliases,
            on_disk,
            indexed_at: previous.indexed_at,
        };
        state
            .entries
            .get_mut(&key)
            .expect("replacement bucket exists")[position] = replacement.clone();
        register_plugin(&mut state, &replacement, &manifest);
        rebuild_host_routes(&mut state, &key);
        drop(state);
        warn_reserved_claims(
            &key,
            &previous.worker.version,
            reserved_base.as_deref(),
            &reserved_hosts,
        );
        Ok(previous)
    }

    /// Undo `replace_installed`: the entry it returned goes back as it was, with
    /// `manifest`, the one of its directory. Nothing is checked again, because
    /// the app never stopped owning what the entry declares.
    pub(crate) fn restore_replaced(
        &self,
        previous: &ManifestEntry,
        manifest: &WorkerManifest,
    ) -> Result<(), CoreError> {
        let name = &previous.worker.name;
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        unregister_plugins(&mut state, name, &previous.worker.dir);
        let bucket = state.entries.entry(name.clone()).or_default();
        match bucket
            .iter_mut()
            .find(|entry| entry.worker.version == previous.worker.version)
        {
            Some(entry) => *entry = previous.clone(),
            None => bucket.push(previous.clone()),
        }
        register_plugin(&mut state, previous, manifest);
        rebuild_host_routes(&mut state, name);
        Ok(())
    }

    pub fn resolve_worker(
        &self,
        name: &str,
        version: Option<&str>,
    ) -> Result<WorkerRef, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let resolved_version = resolve_version_locked(&state, name, version)?;
        state
            .entries
            .get(name)
            .and_then(|bucket| {
                bucket
                    .iter()
                    .filter(|entry| {
                        entry.worker.config.enabled && (version.is_some() || !entry.staged)
                    })
                    .find(|entry| entry.worker.version == resolved_version)
            })
            .map(|entry| entry.worker.clone())
            .ok_or_else(|| {
                CoreError::new(
                    "NOT_FOUND",
                    format!("worker {name}@{resolved_version} not found"),
                )
            })
    }

    /// (EDG-34, round 4, F1) The version the unversioned route `/<name>/`
    /// resolves to right now — the SAME rule as `resolve_worker(name, None)`
    /// (the promoted default pointer when it still points to an enabled,
    /// non-staged version, otherwise the highest enabled, non-staged
    /// semver) — but it returns ONLY the version value. Callers that need
    /// the whole `WorkerRef` keep `resolve_worker`; callers that need just
    /// the version (the cron read-out) avoid cloning the entry — the
    /// `WorkerRef` carries the worker's `cron[]` list, so resolving once
    /// per job would cost O(jobs²) in the job count. `None` when the worker
    /// does not resolve (absent, nothing enabled and non-staged, a version
    /// that does not parse as semver, or a poisoned lock).
    pub fn resolve_default_version(&self, name: &str) -> Option<String> {
        self.inner
            .read()
            .ok()
            .and_then(|state| resolve_version_locked(&state, name, None).ok())
    }

    /// (EDG-153) The version that answers for the app when nobody names one. An
    /// app with only internal versions has the one of its internal callers.
    pub(crate) fn served_version(&self, name: &str) -> Option<String> {
        let state = self.inner.read().ok()?;
        served_version_locked(&state, name)
    }

    /// (EDG-153) The served versions that need a process without any visit.
    /// `crons` is `EDGER_CRON_ENABLED`.
    pub(crate) fn workerd_apps_without_visits(&self, crons: bool) -> Vec<WorkerRef> {
        let Ok(state) = self.inner.read() else {
            return Vec::new();
        };
        let mut apps = Vec::new();
        for (name, entries) in &state.entries {
            let needs = |worker: &WorkerRef| worker.config.workerd_data.needs_process(crons);
            if !entries.iter().any(|entry| needs(&entry.worker)) {
                continue;
            }
            let served = served_version_locked(&state, name);
            apps.extend(
                entries
                    .iter()
                    .map(|entry| &entry.worker)
                    .find(|worker| Some(&worker.version) == served.as_ref())
                    .filter(|worker| needs(worker))
                    .cloned(),
            );
        }
        apps
    }

    /// (EDG-163) Whether some version of the app is installed, turned on or not,
    /// and also one that did not load, whatever the name of its directory. For who
    /// deletes for good: what cannot be read is not taken for nothing.
    pub(crate) fn installation(&self, name: &str) -> Installation {
        let workers = self.admin_workers();
        if workers.iter().any(|worker| worker.name == name) {
            return Installation::Installed;
        }
        let base = crate::deploy::sanitize_dir_name(name);
        let roots = self.all_roots();
        if roots.is_empty() {
            let reason = "the roots of the workers are not known".to_owned();
            return Installation::Unknown(PathBuf::new(), reason);
        }
        let mut unknown = None;
        for (root, origin) in roots {
            let dirs = match crate::manifest_loader::installed_dirs(&root) {
                Ok(dirs) => dirs,
                // It comes with the first change to a core app.
                Err(err)
                    if origin == WorkerOrigin::CoreOverlay
                        && err.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue
                }
                Err(err) => {
                    unknown.get_or_insert(Installation::Unknown(root, err.to_string()));
                    continue;
                }
            };
            for dir in dirs {
                let indexed = workers
                    .iter()
                    .any(|worker| std::path::Path::new(&worker.source) == dir.path);
                let directory = dir.path.file_name().unwrap_or_default().to_string_lossy();
                let named_after_it = directory.split('@').next() == Some(base.as_str());
                match dir.app {
                    // The next load takes it, whoever has the directory now.
                    Ok(app) if app.as_deref() == Some(name) => return Installation::Installed,
                    // Another app, by the index.
                    _ if indexed => {}
                    _ if named_after_it => return Installation::Installed,
                    Ok(_) => {}
                    Err(reason) => {
                        unknown.get_or_insert(Installation::Unknown(dir.path, reason));
                    }
                }
            }
        }
        unknown.unwrap_or(Installation::No)
    }

    /// (EDG-153) What the version keeps, as its files are now.
    pub(crate) fn settle_workerd_data(&self, name: &str, version: &str) {
        let engine = self.js_engine();
        let worker = {
            let Ok(mut state) = self.inner.write() else {
                return;
            };
            version_entry(&mut state, name, version).map(|entry| entry.worker.clone())
        };
        let Some(mut worker) = worker.filter(|worker| engine.uses_wrangler_config(worker)) else {
            return;
        };
        engine.read_data(&mut worker);
        if let Ok(mut state) = self.inner.write() {
            if let Some(entry) = version_entry(&mut state, name, version) {
                entry.worker.config.workerd_data = worker.config.workerd_data;
            }
        }
    }

    /// (EDG-98) The version the public unversioned route serves right now.
    pub(crate) fn public_default_version(&self, name: &str) -> Option<String> {
        let state = self.inner.read().ok()?;
        public_default_locked(&state, name).ok()
    }

    pub fn resolve_public_worker(
        &self,
        name: &str,
        version: Option<&str>,
    ) -> Result<WorkerRef, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let bucket = state
            .entries
            .get(name)
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
        let enabled = bucket
            .iter()
            .filter(|entry| {
                entry.worker.config.enabled
                    && entry.worker.config.visibility == WorkerVisibility::Public
                    && (version.is_some() || !entry.staged)
            })
            .collect::<Vec<_>>();
        if enabled.is_empty() {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker not found: {name}"),
            ));
        }
        let resolved_version = match version {
            Some(version) => resolve_semver(
                enabled
                    .iter()
                    .map(|entry| entry.worker.version.as_str())
                    .collect(),
                Some(version),
            )
            .map_err(|err| {
                // EDG-31: o pin falhou (versão inexistente, `version X not
                // available`, ou requisito semver malformado, `PARSE_ERROR`).
                // Quando a app está escondida na origem pública sem dono
                // (nenhuma versão alcançável por rota pública seria admitida
                // pelo guard de rota de data plane ali), a resposta é a de
                // worker inexistente — qualquer erro detalhado revelaria a
                // existência do app. Os contextos autorizados (host próprio,
                // internas) resolvem por `resolve_worker` e mantêm o detalhe.
                if hidden_on_public_origin_locked(&state, name) {
                    CoreError::new("NOT_FOUND", format!("worker not found: {name}"))
                } else {
                    err
                }
            })?,
            None => public_default_locked(&state, name)?,
        };
        enabled
            .iter()
            .find(|entry| entry.worker.version == resolved_version)
            .map(|entry| entry.worker.clone())
            .ok_or_else(|| {
                CoreError::new(
                    "NOT_FOUND",
                    format!("worker {name}@{resolved_version} not found"),
                )
            })
    }

    /// EDG-31: a app está escondida na origem pública sem dono quando NENHUMA
    /// versão alcançável por alguma rota pública por nome ou pin seria
    /// admitida pelo guard de rota de data plane ali. O agregado conta só as
    /// versões habilitadas e públicas (visibilidade `public`), incluindo as
    /// staged habilitadas — um pin explícito, inclusive `@latest`, alcança
    /// uma staged pública. Versões desabilitadas e internas nunca contam:
    /// nenhuma rota pública as alcança. Se nenhuma versão é alcançável, a
    /// app também conta como escondida. A decisão vem só do índice (sem I/O
    /// novo nem chamada ao identify) e reusa a própria regra do guard
    /// (`admitted_on_public_origin`), então não pode divergir dele. Lock
    /// envenenado responde "não escondida": o erro detalhado do índice
    /// quebrado nunca vira 404 de worker inexistente.
    pub(crate) fn hidden_on_public_origin(&self, name: &str) -> bool {
        match self.inner.read() {
            Ok(state) => hidden_on_public_origin_locked(&state, name),
            Err(_) => false,
        }
    }

    /// The version that answers the `base` of `plugin` right now. A default
    /// change since `plugin_for_path` counts (EDG-101).
    pub fn resolve_plugin_worker(&self, plugin: &PluginRef) -> Result<WorkerRef, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        state
            .served_base(&plugin.name, &plugin.base)
            .map(|entry| entry.worker.clone())
            .ok_or_else(|| {
                CoreError::new("NOT_FOUND", format!("worker not found: {}", plugin.name))
            })
    }

    pub fn plugin_for_path(&self, path: &str) -> Option<(PluginRef, String)> {
        self.plugin_for_path_excluding(path, &HashSet::new(), HostSurface::Shared)
            .map(|(plugin, _, remainder)| (plugin, remainder))
    }

    /// EDG-31 (emenda 3): o mesmo lookup de `plugin_for_path` — mesma ordem
    /// (a base mais longa primeiro) e mesma regra de casamento (caminho
    /// exato ou prefixo com fronteira `/`) — pulando as bases em
    /// `excluded_bases`. O pipeline o usa quando um alias de plugin recusa
    /// a requisição na origem: o caminho original é resolvido de novo como
    /// se a base recusada não estivesse configurada.
    /// (EDG-118) Pula também a base de um app que não responde em `surface`.
    /// (EDG-142) `plugins` has one entry per version, and finding the default
    /// version reads them all, so each app is looked up once per call. The
    /// version that answers comes along, for the caller not to look again.
    pub(crate) fn plugin_for_path_excluding(
        &self,
        path: &str,
        excluded_bases: &HashSet<String>,
        surface: HostSurface,
    ) -> Option<(PluginRef, WorkerRef, String)> {
        let state = self.inner.read().ok()?;
        let mut defaults: HashMap<&str, Option<&ManifestEntry>> = HashMap::new();
        for plugin in &state.plugins {
            if excluded_bases.contains(&plugin.base) || !surface.serves_app(&plugin.name) {
                continue;
            }
            let covered = path
                .strip_prefix(plugin.base.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            if !covered {
                continue;
            }
            let default = *defaults
                .entry(plugin.name.as_str())
                .or_insert_with(|| state.public_default_entry(&plugin.name));
            let served = default.filter(|entry| {
                entry.plugin_base.as_deref() == Some(plugin.base.as_str())
                    && entry.worker.dir == plugin.dir
            });
            if let Some(served) = served {
                // EDG-103: a base of slashes only (`//`) names no core app but
                // still prefixes `///cpanel/`, which the parser gives to one.
                if !CORE_APP_NAMES.contains(&plugin.name.as_str())
                    && PathParser::parse(path)
                        .is_ok_and(|parsed| CORE_APP_NAMES.contains(&parsed.name.as_str()))
                {
                    continue;
                }
                let remainder = path
                    .strip_prefix(&plugin.base)
                    .unwrap_or("")
                    .trim_start_matches('/')
                    .to_string();
                return Some((plugin.clone(), served.worker.clone(), remainder));
            }
        }
        None
    }

    /// O dono do host registrado no `host_routes` (o nome do worker), esteja
    /// ou não alguma versão servindo no momento. `None` para host não
    /// reivindicado ou alias inválido.
    pub fn host_owner(&self, host: &str) -> Option<String> {
        let normalized = normalize_host_alias(host).ok()??;
        let state = self.inner.read().ok()?;
        state.host_routes.get(&normalized).cloned()
    }

    /// Where a visit reaches one version (EDG-204).
    pub(crate) fn address(&self, name: &str, version: &str) -> Option<AppAddress> {
        let state = self.inner.read().ok()?;
        address_locked(&state, indexed_entry(&state, name, version)?)
    }

    pub fn worker_for_host(&self, host: &str) -> Option<WorkerRef> {
        let normalized = normalize_host_alias(host).ok()??;
        let state = self.inner.read().ok()?;
        // O host pertence ao nome do worker; a versão que responde é a que o
        // nome serve no momento e precisa declarar o host no manifesto.
        let name = state.host_routes.get(&normalized)?;
        let entry = served_entry(&state, name)?;
        entry
            .hosts
            .contains(&normalized)
            .then(|| entry.worker.clone())
    }

    pub fn homepage(&self) -> Option<WorkerRef> {
        self.inner.read().ok()?.root_worker()
    }

    pub fn shell(&self) -> Option<WorkerRef> {
        self.homepage()
    }

    pub fn admin_workers(&self) -> Vec<AdminWorkerInfo> {
        let Ok(state) = self.inner.read() else {
            return Vec::new();
        };
        let mut workers = state
            .entries
            .values()
            .flat_map(|entries| {
                entries.iter().map(|entry| AdminWorkerInfo {
                    address: address_locked(&state, entry),
                    ..admin_worker_info(entry)
                })
            })
            .collect::<Vec<_>>();
        // O ponteiro de promoção é por NAME e vive fora das entries; anexado
        // aqui para o list carregar o default explícito corrente.
        for worker in &mut workers {
            worker.default_version = state.default_versions.get(&worker.name).cloned();
        }
        workers.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.version.cmp(&b.version))
                .then_with(|| a.source.cmp(&b.source))
        });
        workers
    }

    pub fn admin_workers_for_principal(&self, principal: &ApiKeyPrincipal) -> Vec<AdminWorkerInfo> {
        self.admin_workers()
            .into_iter()
            .filter(|worker| {
                // O mesmo choke point de escopo de `GET /api/admin/cron/jobs`
                // (EDG-34): um worker só aparece para a key quando o
                // predicado de (namespace + `workers` scope) sobre o nome
                // completo passa — delete, promote, invoke e files enxergam
                // via `require_visible_worker`.
                Self::principal_can_access_worker_name(principal, &worker.name)
            })
            .collect()
    }

    /// (EDG-34) O predicado único de escopo de um worker pelo nome
    /// completo: o namespace é derivado do nome (`@scope/name`, como no
    /// `WorkerRef`) e é combinado com o escopo de `workers` da key — o
    /// mesmo resultado que `admin_workers_for_principal` aplica por entry.
    /// Usado também por `GET /api/admin/cron/jobs`, que o aplica ao nome de
    /// cada job do snapshot: um worker removido com job drenando mantém o
    /// nome no escopo e continua visível (com `version: null`), sem
    /// depender da presença no índice.
    pub fn principal_can_access_worker_name(principal: &ApiKeyPrincipal, name: &str) -> bool {
        let (namespace, _) = parse_namespaced_name(name);
        principal_can_access_optional_namespace(principal, namespace.as_deref())
            && principal_can_access_worker(principal, name)
    }

    /// (EDG-141) Whether the version, enabled or not, is indexed since `moment`
    /// or before: not deleted after it, nor deleted and installed again.
    pub(crate) fn has_version_since(
        &self,
        name: &str,
        version: &str,
        moment: std::time::Instant,
    ) -> bool {
        self.inner.read().is_ok_and(|state| {
            indexed_entry(&state, name, version).is_some_and(|entry| entry.indexed_at <= moment)
        })
    }

    /// Current flag for one exact version, without cloning its configuration.
    /// Missing versions and an unavailable index have no process floor.
    pub fn is_worker_enabled(&self, name: &str, version: &str) -> bool {
        self.inner.read().ok().is_some_and(|state| {
            state.entries.get(name).is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.worker.version == version && entry.worker.config.enabled)
            })
        })
    }

    /// (EDG-60) The next process of the version starts with these variables.
    pub(crate) fn set_env(
        &self,
        name: &str,
        version: &str,
        settings: edger_core::env_vars::EnvSettings,
    ) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        if let Some(entry) = version_entry(&mut state, name, version) {
            entry.worker.config.set_env(settings);
        }
        Ok(())
    }

    /// (EDG-66) The versions of a secret that `secretVersions` of some version of
    /// the app asks for, each with the versions of the app that do.
    pub(crate) fn asked_secret_versions(
        &self,
        name: &str,
        secret: &str,
    ) -> Result<BTreeMap<u32, Vec<String>>, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let mut asked = BTreeMap::<u32, Vec<String>>::new();
        for entry in state.entries.get(name).into_iter().flatten() {
            if let Some(version) = entry.worker.config.secret_versions.get(secret) {
                let apps = asked.entry(*version).or_default();
                apps.push(entry.worker.version.clone());
            }
        }
        Ok(asked)
    }

    pub fn worker_refs(&self) -> Vec<WorkerRef> {
        let Ok(state) = self.inner.read() else {
            return Vec::new();
        };
        let mut workers = state
            .entries
            .values()
            .flat_map(|entries| entries.iter().map(|entry| entry.worker.clone()))
            .collect::<Vec<_>>();
        workers.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.version.cmp(&b.version))
                .then_with(|| a.dir.cmp(&b.dir))
        });
        workers
    }

    pub fn set_root_config(
        &self,
        core_bundled_roots: Vec<PathBuf>,
        core_overlay_root: Option<PathBuf>,
        user_roots: Vec<PathBuf>,
    ) {
        if let Ok(mut state) = self.inner.write() {
            state.core_bundled_roots = core_bundled_roots;
            state.core_overlay_root = core_overlay_root;
            state.user_roots = user_roots;
        }
    }

    pub fn set_roots(&self, user_roots: Vec<PathBuf>) {
        self.set_root_config(Vec::new(), None, user_roots);
    }

    pub fn all_roots(&self) -> Vec<(PathBuf, WorkerOrigin)> {
        self.inner
            .read()
            .map(|state| {
                state
                    .core_bundled_roots
                    .iter()
                    .cloned()
                    .map(|root| (root, WorkerOrigin::CoreBundled))
                    .chain(
                        state
                            .core_overlay_root
                            .iter()
                            .cloned()
                            .map(|root| (root, WorkerOrigin::CoreOverlay)),
                    )
                    .chain(
                        state
                            .user_roots
                            .iter()
                            .cloned()
                            .map(|root| (root, WorkerOrigin::User)),
                    )
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn install_root(&self, core: bool) -> Option<PathBuf> {
        self.inner.read().ok().and_then(|state| {
            if core {
                state.core_overlay_root.clone()
            } else {
                state.user_roots.first().cloned()
            }
        })
    }

    /// Remove one `name@version` entry (rescan of a worker deleted on disk).
    /// (EDG-222) The versions of `name` that nobody needs to go back, the oldest
    /// first: installed by somebody, public, off, and not among the newest. An app
    /// without a version that answers keeps them all, because nothing says which
    /// one it would go back to.
    pub(crate) fn old_versions(
        &self,
        name: &str,
        rule: &KeepRule,
    ) -> Result<Vec<WorkerRef>, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let old = Self::old_versions_locked(&state, name, rule);
        // Its next release may be the one that works. This reads the disk, where
        // the files are not in their place when the version leaves, and only
        // what has the mutation slot can change it.
        Ok(old
            .into_iter()
            .filter(|worker| !crate::deploy::has_pending_release(worker))
            .collect())
    }

    fn old_versions_locked(
        state: &ManifestIndexState,
        name: &str,
        rule: &KeepRule,
    ) -> Vec<WorkerRef> {
        let Ok(current) = public_default_locked(state, name) else {
            return Vec::new();
        };
        let bucket = state.entries.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let keep = bucket
            .iter()
            .find(|entry| entry.worker.version == current)
            .and_then(|entry| entry.worker.config.keep_versions)
            .unwrap_or(rule.keep);
        if keep == 0 {
            return Vec::new();
        }
        let mut public: Vec<&ManifestEntry> = bucket
            .iter()
            .filter(|entry| entry.origin == WorkerOrigin::User && !entry.staged)
            .filter(|entry| entry.worker.config.visibility == WorkerVisibility::Public)
            .collect();
        public.sort_by_cached_key(|entry| {
            let version = &entry.worker.version;
            (semver::Version::parse(version).ok(), version.clone())
        });
        let policy = state.routing_policies.get(name);
        let weighted = |version: &str| {
            let traffic = policy.as_ref().and_then(|policy| policy.traffic.as_ref());
            traffic.is_some_and(|traffic| traffic.versions.iter().any(|of| of.version == version))
        };
        let older = public.len().saturating_sub(keep as usize);
        public
            .into_iter()
            .take(older)
            .filter(|entry| {
                let version = entry.worker.version.as_str();
                !entry.worker.config.enabled
                    && version != current
                    && rule.previous.as_deref() != Some(version)
                    && state.default_versions.get(name).map(String::as_str) != Some(version)
                    && !weighted(version)
            })
            .map(|entry| entry.worker.clone())
            .collect()
    }

    /// (EDG-222) [`Self::remove_worker`], only while the version is old by `rule`.
    pub(crate) fn remove_old_version(
        &self,
        name: &str,
        version: &str,
        rule: &KeepRule,
    ) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let old = Self::old_versions_locked(&state, name, rule);
        if !old.iter().any(|worker| worker.version == version) {
            return Err(CoreError::new(
                VERSION_KEPT,
                format!("the version is in use again: {name}@{version}"),
            ));
        }
        Self::remove_worker_locked(&mut state, name, version)
    }

    pub fn remove_worker(&self, name: &str, version: &str) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        Self::remove_worker_locked(&mut state, name, version)
    }

    fn remove_worker_locked(
        state: &mut ManifestIndexState,
        name: &str,
        version: &str,
    ) -> Result<(), CoreError> {
        let bucket = state
            .entries
            .get_mut(name)
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
        let Some(position) = bucket
            .iter()
            .position(|entry| entry.worker.version == version)
        else {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker {name}@{version} not found"),
            ));
        };
        let removed = bucket.remove(position);
        if removed.origin == WorkerOrigin::CoreBundled {
            bucket.insert(position, removed);
            return Err(CoreError::new(
                "CORE_BUNDLED_IMMUTABLE",
                format!("bundled core worker {name}@{version} cannot be removed"),
            ));
        }
        let removes_last_core_default = removed.origin != WorkerOrigin::User
            && removed.worker.config.enabled
            && !bucket
                .iter()
                .any(|entry| entry.origin != WorkerOrigin::User && entry.worker.config.enabled);
        if removes_last_core_default {
            bucket.insert(position, removed);
            return Err(CoreError::new(
                "CORE_DEFAULT_REQUIRED",
                format!("core worker {name} must keep at least one enabled default version"),
            ));
        }
        if bucket.is_empty() {
            state.entries.remove(name);
        }
        if state
            .default_versions
            .get(name)
            .is_some_and(|default| default == version)
        {
            state.default_versions.remove(name);
        }
        // A política permanece como foi gravada. A versão retirada continua
        // nomeada no snapshot; não há fallback para outra versão do nome.
        let removed_dir = removed.worker.dir.clone();
        rebuild_host_routes(state, name);
        unregister_plugins(state, name, &removed_dir);
        Ok(())
    }

    /// Toggle a worker's enabled flag. With `version = None` the latest version
    /// in the bucket is targeted; with `Some(v)` that exact version is toggled,
    /// which is how rollback disables a bad release while an older one keeps
    /// serving `latest`. The in-memory effect is computed by
    /// `worker_enabled_plan_locked` and applied only after every validation
    /// passed, so an error never leaves the bucket half-mutated.
    pub fn set_worker_enabled(
        &self,
        name: &str,
        version: Option<&str>,
        enabled: bool,
    ) -> Result<AdminWorkerInfo, CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let plan = self.worker_enabled_plan_locked(&state, name, Toggled::One(version), enabled)?;
        Self::apply_plan_locked(&mut state, &plan);
        Ok(plan.info)
    }

    /// The in-memory half of a persisted enable/disable: re-plan under the
    /// write lock and apply ONLY when the fresh plan still matches the
    /// snapshot the disk half was written from. A mismatch (a concurrent
    /// mutation moved memory between the snapshot and the apply) answers
    /// `DEPLOY_IN_PROGRESS` so the caller rolls the disk half back and the
    /// operator retries — memory and disk never apply two different change
    /// sets.
    pub(crate) fn apply_persisted_worker_enabled(
        &self,
        name: &str,
        toggled: Toggled<'_>,
        enabled: bool,
        expected: &WorkerEnabledPlan,
    ) -> Result<WorkerEnabledPlan, CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let mut fresh = self.worker_enabled_plan_locked(&state, name, toggled, enabled)?;
        if !plan_effects_match(expected, &fresh) {
            return Err(CoreError::new(
                "DEPLOY_IN_PROGRESS",
                format!("the enable/disable of {name} raced with a concurrent mutation; retry"),
            ));
        }
        Self::apply_plan_locked(&mut state, &fresh);
        fresh.default_after = public_default_locked(&state, name).ok();
        Ok(fresh)
    }

    /// The in-memory half of an enable/disable operation: assign every flag
    /// the plan moves and drop the default pointer when the plan says the
    /// operation turns the pointed version off. Callers hold the index write
    /// lock and the plan is the same snapshot the disk half was written
    /// from, so memory and disk apply the identical change set.
    fn apply_plan_locked(state: &mut ManifestIndexState, plan: &WorkerEnabledPlan) {
        for change in &plan.changes {
            if let Some(entry) = state.entries.get_mut(&plan.name).and_then(|bucket| {
                bucket
                    .iter_mut()
                    .find(|entry| entry.worker.version == change.version)
            }) {
                entry.worker.config.enabled = change.enabled;
            }
        }
        if plan.removes_default {
            state.default_versions.remove(&plan.name);
        }
    }

    /// Read-only snapshot of the enable/disable operation for `name`: the
    /// same validation and rules as `set_worker_enabled` (NOT_FOUND for the
    /// worker or the resolved version, the core-worker floor, the cPanel
    /// mutual disable when the target is not staged), plus the versions
    /// whose flag the operation assigns and the toggle each one carries on
    /// disk right now. `persist_worker_enabled` claims the slots of EVERY
    /// indexed version before taking this snapshot, writes the markers from
    /// it, and re-plans under the write lock before applying: a plan that no
    /// longer matches the disk half is rolled back, so memory and disk
    /// never apply two different change sets.
    pub fn plan_worker_enabled(
        &self,
        name: &str,
        version: Option<&str>,
        enabled: bool,
    ) -> Result<WorkerEnabledPlan, CoreError> {
        self.plan_toggle(name, Toggled::One(version), enabled)
    }

    pub(crate) fn plan_toggle(
        &self,
        name: &str,
        toggled: Toggled<'_>,
        enabled: bool,
    ) -> Result<WorkerEnabledPlan, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        self.worker_enabled_plan_locked(&state, name, toggled, enabled)
    }

    /// Sorted (version, dir) of every indexed version of `name` under the
    /// read lock. `persist_worker_enabled` claims the mutation slot of ALL
    /// of them before planning — a stale snapshot must never decide the
    /// claim set, because a version the snapshot omitted is exactly the
    /// version a concurrent operation can move between the snapshot and the
    /// writes.
    pub(crate) fn worker_version_dirs(
        &self,
        name: &str,
    ) -> Result<Vec<(String, PathBuf)>, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let bucket = state
            .entries
            .get(name)
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
        let mut versions: Vec<(String, PathBuf)> = bucket
            .iter()
            .map(|entry| (entry.worker.version.clone(), entry.worker.dir.clone()))
            .collect();
        versions.sort();
        Ok(versions)
    }

    fn worker_enabled_plan_locked(
        &self,
        state: &ManifestIndexState,
        name: &str,
        toggled: Toggled<'_>,
        enabled: bool,
    ) -> Result<WorkerEnabledPlan, CoreError> {
        let bucket = state
            .entries
            .get(name)
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
        let default_before = public_default_locked(state, name).ok();
        let target_version = match toggled {
            Toggled::One(Some(version)) => version.to_string(),
            // The one whose row of the history says that the app left the air.
            Toggled::EveryOff if default_before.is_some() => {
                default_before.clone().unwrap_or_default()
            }
            _ => resolve_semver(
                without_unroutable_drafts(bucket.iter().collect())
                    .iter()
                    .map(|entry| entry.worker.version.as_str())
                    .collect(),
                None,
            )?,
        };
        let target = bucket
            .iter()
            .find(|entry| entry.worker.version == target_version)
            .ok_or_else(|| {
                CoreError::new(
                    "NOT_FOUND",
                    format!("worker {name}@{target_version} not found"),
                )
            })?;
        let enabled_count = bucket
            .iter()
            .filter(|entry| entry.worker.config.enabled)
            .count();
        let is_core = bucket
            .iter()
            .any(|entry| entry.origin != WorkerOrigin::User);
        let every = matches!(toggled, Toggled::EveryOff);
        if is_core && (every || (!enabled && target.worker.config.enabled && enabled_count <= 1)) {
            return Err(CoreError::new(
                "CORE_DEFAULT_REQUIRED",
                format!("core worker {name} must keep at least one enabled default version"),
            ));
        }
        // D23: a versão alvo staged não é servida; habilitá-la muda só o
        // flag dela — derrubar as demais versões do cPanel é papel do
        // promote (`set_default_version`).
        let mut changes = Vec::new();
        if name == "cpanel" && enabled && !target.staged {
            // O alvo é tratado no push final; aqui entram as demais versões,
            // que passam a desabilitadas.
            for entry in bucket {
                if entry.worker.version == target_version {
                    continue;
                }
                if entry.worker.config.enabled {
                    changes.push(WorkerEnabledChange {
                        version: entry.worker.version.clone(),
                        dir: entry.worker.dir.clone(),
                        enabled: false,
                        prior: crate::deploy::read_enabled_override(&entry.worker.dir)?,
                    });
                }
            }
        }
        if every {
            for entry in bucket {
                if entry.worker.config.enabled && entry.worker.version != target_version {
                    changes.push(WorkerEnabledChange {
                        version: entry.worker.version.clone(),
                        dir: entry.worker.dir.clone(),
                        enabled: false,
                        prior: crate::deploy::read_enabled_override(&entry.worker.dir)?,
                    });
                }
            }
        }
        if target.worker.config.enabled != enabled {
            changes.push(WorkerEnabledChange {
                version: target_version.clone(),
                dir: target.worker.dir.clone(),
                enabled,
                prior: crate::deploy::read_enabled_override(&target.worker.dir)?,
            });
        }
        let mut info = target.clone();
        info.worker.config.enabled = enabled;
        // The default pointer is dropped whenever ANY change of the
        // operation turns off the version the in-memory default names —
        // not only when the target itself is disabled. The cPanel mutual
        // disable pushes the current default onto `changes` with
        // `enabled: false` while the target is being enabled; without this,
        // the boot restore (`restore_promoted_worker` → `set_default_version`)
        // would re-enable the version the operator just switched off.
        let removes_default = state.default_versions.get(name).is_some_and(|default| {
            changes
                .iter()
                .any(|change| !change.enabled && &change.version == default)
        });
        Ok(WorkerEnabledPlan {
            name: name.to_string(),
            target_version,
            target_dir: info.worker.dir.clone(),
            info: admin_worker_info(&info),
            changes,
            removes_default,
            default_before,
            default_after: None,
        })
    }

    /// (EDG-98) Read-only plan of the retention pass for the default change
    /// `previous -> current`. `Ok(None)` when `current` is no longer the
    /// resolved default: a later change owns the decision.
    pub(crate) fn plan_version_retirement(
        &self,
        name: &str,
        current: &str,
        previous: &str,
    ) -> Result<Option<VersionRetirementPlan>, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        Self::version_retirement_plan_locked(&state, name, current, previous)
    }

    /// (EDG-98) In-memory half of the retention pass: re-plan under the
    /// write lock and apply only when the fresh plan still turns off the
    /// versions the disk half was written for. A mismatch answers
    /// `DEPLOY_IN_PROGRESS` so the caller rolls the markers back.
    pub(crate) fn apply_version_retirement(
        &self,
        name: &str,
        current: &str,
        previous: &str,
        expected: &VersionRetirementPlan,
    ) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let versions = |plan: &VersionRetirementPlan| -> Vec<String> {
            plan.retired
                .iter()
                .map(|worker| worker.version.clone())
                .collect()
        };
        let fresh = Self::version_retirement_plan_locked(&state, name, current, previous)?;
        let Some(fresh) = fresh.filter(|fresh| versions(fresh) == versions(expected)) else {
            return Err(CoreError::new(
                "DEPLOY_IN_PROGRESS",
                format!("the version retention of {name} raced with a concurrent mutation"),
            ));
        };
        for entry in state.entries.get_mut(name).into_iter().flatten() {
            if fresh
                .retired
                .iter()
                .any(|worker| worker.version == entry.worker.version)
            {
                entry.worker.config.enabled = false;
            }
        }
        Ok(())
    }

    fn version_retirement_plan_locked(
        state: &ManifestIndexState,
        name: &str,
        current: &str,
        previous: &str,
    ) -> Result<Option<VersionRetirementPlan>, CoreError> {
        if public_default_locked(state, name).ok().as_deref() != Some(current) {
            return Ok(None);
        }
        let bucket = state.entries.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let policy = state.routing_policies.get(name);
        let weighted: HashSet<&str> = policy
            .iter()
            .filter_map(|policy| policy.traffic.as_ref())
            .flat_map(|traffic| &traffic.versions)
            .map(|version| version.version.as_str())
            .collect();
        let candidates: Vec<RetentionCandidate<'_>> = bucket
            .iter()
            .map(|entry| RetentionCandidate {
                version: &entry.worker.version,
                enabled: entry.worker.config.enabled,
                staged: entry.staged,
                internal: entry.worker.config.visibility == WorkerVisibility::Internal,
                bundled: entry.origin == WorkerOrigin::CoreBundled,
                weighted: weighted.contains(entry.worker.version.as_str()),
            })
            .collect();
        let retired: Vec<WorkerRef> = versions_to_retire(&candidates, current, previous)
            .iter()
            .filter_map(|version| {
                bucket
                    .iter()
                    .find(|entry| &entry.worker.version == version)
                    .map(|entry| entry.worker.clone())
            })
            .collect();
        let mut changes = Vec::new();
        // A bundled version gets no marker at all, not even the correction.
        for entry in bucket.iter().filter(|entry| {
            entry.worker.config.enabled && entry.origin != WorkerOrigin::CoreBundled
        }) {
            let retire = retired
                .iter()
                .any(|worker| worker.version == entry.worker.version);
            let prior = crate::deploy::read_enabled_override(&entry.worker.dir)?;
            if retire || prior == Some(false) {
                changes.push(WorkerEnabledChange {
                    version: entry.worker.version.clone(),
                    dir: entry.worker.dir.clone(),
                    enabled: !retire,
                    prior,
                });
            }
        }
        changes.sort_by(|left, right| left.version.cmp(&right.version));
        Ok(Some(VersionRetirementPlan { changes, retired }))
    }

    pub fn validate_promotion(
        &self,
        name: &str,
        version: &str,
    ) -> Result<AdminWorkerInfo, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        let bucket = state
            .entries
            .get(name)
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
        let position = validate_promotion_entry(bucket, name, version)?;
        Ok(admin_worker_info(&bucket[position]))
    }

    /// Select the public version served by an unversioned worker route after
    /// its durable staged marker has been cleared. Also returns the version
    /// that route resolved to right before, read under the same write lock.
    pub(crate) fn promote_worker(
        &self,
        name: &str,
        version: &str,
    ) -> Result<(AdminWorkerInfo, Option<String>), CoreError> {
        self.set_default_version(name, version, true)
    }

    /// Restore a persisted pointer only when the version is not still staged.
    pub(crate) fn restore_promoted_worker(
        &self,
        name: &str,
        version: &str,
    ) -> Result<AdminWorkerInfo, CoreError> {
        self.set_default_version(name, version, false)
            .map(|(info, _)| info)
    }

    fn set_default_version(
        &self,
        name: &str,
        version: &str,
        clear_staged: bool,
    ) -> Result<(AdminWorkerInfo, Option<String>), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        let previous_default = public_default_locked(&state, name).ok();
        let info = {
            let bucket = state
                .entries
                .get_mut(name)
                .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
            let position = validate_promotion_entry(bucket, name, version)?;
            if bucket[position].staged && !clear_staged {
                return Err(CoreError::new(
                    "PROMOTE_STAGED_MARKER_PRESENT",
                    format!("worker {name}@{version} is still staged"),
                ));
            }
            if name == "cpanel" {
                for (index, entry) in bucket.iter_mut().enumerate() {
                    entry.worker.config.enabled = index == position;
                }
            } else {
                bucket[position].worker.config.enabled = true;
            }
            bucket[position].staged = false;
            admin_worker_info(&bucket[position])
        };
        state
            .default_versions
            .insert(name.to_string(), version.to_string());
        Ok((info, previous_default))
    }

    pub fn default_version(&self, name: &str) -> Option<String> {
        self.inner
            .read()
            .ok()
            .and_then(|state| state.default_versions.get(name).cloned())
    }

    /// Whether the unversioned route would serve `worker` right after its
    /// install, not staged (EDG-71).
    pub(crate) fn would_be_public_default(&self, worker: &WorkerRef) -> bool {
        worker.config.enabled
            && worker.config.visibility == WorkerVisibility::Public
            && self.inner.read().is_ok_and(|state| {
                // An install of `cpanel` turns every other version off, the
                // promoted one too, or stays inactive below a newer one.
                if worker.name == "cpanel" {
                    return !state.entries.get("cpanel").is_some_and(|entries| {
                        has_newer_enabled_non_staged_version(entries, &worker.version)
                    });
                }
                public_default_with(&state, &worker.name, Some(&worker.version))
                    .is_ok_and(|version| version == worker.version)
            })
    }

    /// (EDG-221) Where a visit would reach `worker` right after its install.
    /// `served` is what [`Self::would_be_public_default`] says. The claims of
    /// the package were checked before, so its hosts are free or its own.
    pub(crate) fn address_after_install(
        &self,
        worker: &WorkerRef,
        manifest: &WorkerManifest,
        served: bool,
    ) -> Option<AppAddress> {
        let state = self.inner.read().ok()?;
        let (hosts, _) = claimable_host_aliases(&state, manifest).ok()?;
        address_at(worker, served, hosts.into_iter().next())
    }

    pub fn clear_default_versions(&self) {
        if let Ok(mut state) = self.inner.write() {
            state.default_versions.clear();
        }
    }

    /// Test helper: poison the index lock so the next read or write fails
    /// with `LOCK_ERROR` (the rollback paths of `persist_worker_enabled` need
    /// an apply failure after the disk writes succeeded).
    #[cfg(test)]
    pub(crate) fn poison_lock_for_test(&self) {
        let index = self.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = index.inner.write().expect("manifest index lock");
            panic!("poison manifest index lock");
        }));
    }

    /// Snapshot atual do nome. `Ok(None)` é ausência de política (comportamento
    /// antigo). Lock envenenado é erro, para não parecer ausência e abrir o gate.
    pub fn routing_policy(&self, name: &str) -> Result<Option<RoutingPolicy>, CoreError> {
        let state = self.inner.read().map_err(|_| lock_err())?;
        Ok(state.routing_policies.get(name))
    }

    /// Escolhe uma versão do mesmo app. Não grava `defaultVersion`.
    /// `Ok(None)` mantém a versão já resolvida (sem traffic, ou app core).
    /// Qualquer versão da política inelegível para esta rota falha a seleção
    /// inteira: não rebalanceia o peso nem cai no default.
    pub fn select_weighted_worker(
        &self,
        name: &str,
        cohort: &str,
        policy: &RoutingPolicy,
        required_host: Option<&str>,
        required_plugin_base: Option<&str>,
    ) -> Result<Option<WorkerRef>, CoreError> {
        let Some(traffic) = policy.traffic.as_ref() else {
            return Ok(None);
        };
        if policy.name != name {
            return Err(routing_unavailable());
        }
        let state = self.inner.read().map_err(|_| lock_err())?;
        let Some(bucket) = state.entries.get(name) else {
            return Err(routing_unavailable());
        };
        if bucket
            .iter()
            .any(|entry| entry.origin != WorkerOrigin::User)
        {
            return Ok(None);
        }
        let host = match required_host {
            Some(host) => Some(
                normalize_host_alias(host)
                    .map_err(|_| routing_unavailable())?
                    .ok_or_else(routing_unavailable)?,
            ),
            None => None,
        };
        for version in &traffic.versions {
            let Some(entry) = bucket
                .iter()
                .find(|entry| entry.worker.version == version.version)
            else {
                return Err(routing_unavailable());
            };
            if !entry.worker.config.enabled
                || entry.staged
                || crate::deploy::worker_is_staged(&entry.worker.dir)
                    .map_err(|_| routing_unavailable())?
                || entry.worker.config.visibility != WorkerVisibility::Public
            {
                return Err(routing_unavailable());
            }
            if let Some(host) = host.as_ref() {
                if !entry.hosts.iter().any(|candidate| candidate == host) {
                    return Err(routing_unavailable());
                }
            }
            if let Some(base) = required_plugin_base {
                if entry.plugin_base.as_deref() != Some(base) {
                    return Err(routing_unavailable());
                }
            }
        }
        let chosen = version_for_weight_bucket(traffic, cohort_bucket(name, cohort))
            .ok_or_else(routing_unavailable)?;
        bucket
            .iter()
            .find(|entry| entry.worker.version == chosen)
            .map(|entry| entry.worker.clone())
            .map(Some)
            .ok_or_else(routing_unavailable)
    }

    /// Elegibilidade contra o índice corrente. Uma versão ausente, staged,
    /// interna ou desabilitada falha; o snapshot não é reescrito.
    pub fn validate_routing_policy(&self, policy: &RoutingPolicy) -> Result<(), CoreError> {
        policy.check_invariants()?;
        let state = self.inner.read().map_err(|_| lock_err())?;
        check_routing_policy_eligibility(&state, policy, true)
    }

    /// Troca o snapshot do nome sob o write lock, depois da validação.
    /// Não mexe em `default_versions`.
    pub(crate) fn apply_routing_policy(&self, policy: RoutingPolicy) -> Result<(), CoreError> {
        policy.check_invariants()?;
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        check_routing_policy_eligibility(&state, &policy, true)?;
        state.routing_policies.insert(policy);
        Ok(())
    }

    pub(crate) fn clear_routing_policy(&self, name: &str) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        state.routing_policies.remove(name);
        Ok(())
    }

    /// Substitui o mapa inteiro só depois de aceitar cada documento.
    /// Falha de elegibilidade ou lock deixa o mapa anterior, inclusive a allowlist.
    pub(crate) fn restore_routing_policy_table(
        &self,
        policies: RoutingPolicyTable,
    ) -> Result<(), CoreError> {
        let mut state = self.inner.write().map_err(|_| lock_err())?;
        for policy in policies.iter() {
            policy.check_invariants()?;
            check_routing_policy_eligibility(&state, policy, false)?;
        }
        state.routing_policies = policies;
        Ok(())
    }
}

fn validate_promotion_entry(
    bucket: &[ManifestEntry],
    name: &str,
    version: &str,
) -> Result<usize, CoreError> {
    let mut eligible = bucket
        .iter()
        .filter(|entry| entry.worker.config.visibility == WorkerVisibility::Public)
        .map(|entry| entry.worker.version.clone())
        .collect::<Vec<_>>();
    eligible.sort();
    let eligible_text = if eligible.is_empty() {
        "(none)".to_string()
    } else {
        eligible.join(", ")
    };
    let Some(position) = bucket
        .iter()
        .position(|entry| entry.worker.version == version)
    else {
        return Err(CoreError::new(
            "PROMOTE_INVALID_VERSION",
            format!(
                "worker {name}@{version} does not exist; eligible public versions: {eligible_text}"
            ),
        ));
    };
    if bucket[position].worker.config.visibility == WorkerVisibility::Internal {
        return Err(CoreError::new(
            "PROMOTE_INTERNAL_VERSION",
            format!(
                "worker {name}@{version} is internal and cannot be promoted; eligible public versions: {eligible_text}"
            ),
        ));
    }
    Ok(position)
}

fn version_entry<'a>(
    state: &'a mut ManifestIndexState,
    name: &str,
    version: &str,
) -> Option<&'a mut ManifestEntry> {
    state
        .entries
        .get_mut(name)?
        .iter_mut()
        .find(|entry| entry.worker.version == version)
}

fn indexed_entry<'a>(
    state: &'a ManifestIndexState,
    name: &str,
    version: &str,
) -> Option<&'a ManifestEntry> {
    let bucket = state.entries.get(name)?;
    bucket.iter().find(|entry| entry.worker.version == version)
}

fn unregister_plugins(state: &mut ManifestIndexState, name: &str, dir: &Path) {
    state
        .plugins
        .retain(|plugin| plugin.name != name || plugin.dir != dir);
}

/// Existe uma entrada habilitada e não staged com semver estritamente maior
/// que `version`? A comparação só vale com semver válidos nos dois lados
/// (D8 item 3 / D19): sem semver não há "mais antigo", e o comportamento
/// atual (a última inserida vence) se mantém.
fn has_newer_enabled_non_staged_version(entries: &[ManifestEntry], version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|target| {
        entries.iter().any(|entry| {
            entry.worker.config.enabled
                && !entry.staged
                && semver::Version::parse(&entry.worker.version)
                    .is_ok_and(|existing| existing > target)
        })
    })
}

/// Reafirma o mapa de dominios de um nome: remove as entradas cujo dono é
/// `name` e reinsere a união dos `hosts` de todas as versões ainda indexadas.
fn rebuild_host_routes(state: &mut ManifestIndexState, name: &str) {
    state.host_routes.retain(|_, owner| owner.as_str() != name);
    let Some(bucket) = state.entries.get(name) else {
        return;
    };
    for entry in bucket {
        for host in &entry.hosts {
            state.host_routes.insert(host.clone(), name.to_string());
        }
    }
}

/// A versão que o nome serve no momento, com a mesma regra de
/// `resolve_worker(name, None)`: valem as entradas habilitadas e não staged;
/// o default explícito vale se for uma delas; senão, a maior versão.
/// Sem versão servida (ou semver sem match) não há host route.
fn served_entry<'a>(state: &'a ManifestIndexState, name: &str) -> Option<&'a ManifestEntry> {
    let bucket = state.entries.get(name)?;
    let enabled = without_unroutable_drafts(
        bucket
            .iter()
            .filter(|entry| entry.worker.config.enabled && !entry.staged)
            .collect(),
    );
    if enabled.is_empty() {
        return None;
    }
    let versions: Vec<&str> = enabled
        .iter()
        .map(|entry| entry.worker.version.as_str())
        .collect();
    let resolved_version = match state
        .default_versions
        .get(name)
        .filter(|version| {
            enabled
                .iter()
                .any(|entry| entry.worker.version == version.as_str())
        })
        .cloned()
    {
        Some(version) => version,
        None => resolve_semver(versions, None).ok()?,
    };
    enabled
        .into_iter()
        .find(|entry| entry.worker.version == resolved_version)
}

/// (EDG-204) Where a visit reaches this version, by the same rules as the routes:
/// the name when the public origin admits it, else the own host, which answers
/// only the version that the name serves.
fn address_locked(state: &ManifestIndexState, entry: &ManifestEntry) -> Option<AppAddress> {
    let worker = &entry.worker;
    let served = served_entry(state, &worker.name)
        .is_some_and(|served| served.worker.version == worker.version);
    let owned = |host: &&String| state.host_routes.get(*host) == Some(&worker.name);
    address_at(worker, served, entry.hosts.iter().find(owned).cloned())
}

/// The rule of [`address_locked`], for a version that is in the index and for
/// one that is still a package. `host` is the first one that it owns.
fn address_at(worker: &WorkerRef, served: bool, host: Option<String>) -> Option<AppAddress> {
    if worker.config.visibility != WorkerVisibility::Public {
        return None;
    }
    if admitted_on_public_origin(worker) {
        return Some(AppAddress::Path(if served {
            format!("/{}", worker.name)
        } else {
            format!("/{}@{}", worker.name, worker.version)
        }));
    }
    host.filter(|_| served).map(AppAddress::Host)
}

/// Register the `base` of a version. `/` is not a prefix: `root_worker` reads
/// it from the entries.
fn register_plugin(
    state: &mut ManifestIndexState,
    entry: &ManifestEntry,
    manifest: &WorkerManifest,
) {
    let Some(base) = entry.plugin_base.clone().filter(|base| base != "/") else {
        return;
    };
    state.plugins.push(PluginRef {
        name: entry.worker.name.clone(),
        base,
        dir: entry.worker.dir.clone(),
        manifest: manifest.clone(),
    });
    sort_plugins(&mut state.plugins);
}

/// The longest base first. When two apps on disk declare the same one, the
/// first directory in path order answers, as in the load.
fn sort_plugins(plugins: &mut [PluginRef]) {
    plugins.sort_by(|left, right| {
        (right.base.len().cmp(&left.base.len())).then_with(|| left.dir.cmp(&right.dir))
    });
}

impl ManifestIndexState {
    /// (EDG-101) The single rule for a `base`, `/` included: the version the
    /// public unversioned route of the app serves answers it, and only when
    /// that version declares it.
    fn served_base(&self, name: &str, base: &str) -> Option<&ManifestEntry> {
        self.public_default_entry(name)
            .filter(|entry| entry.plugin_base.as_deref() == Some(base))
    }

    fn public_default_entry(&self, name: &str) -> Option<&ManifestEntry> {
        let served = public_default_locked(self, name).ok()?;
        self.entries
            .get(name)?
            .iter()
            .find(|entry| entry.worker.version == served)
    }

    /// The worker of `/`. When two apps on disk declare it, the last directory
    /// in path order answers, as in the load.
    fn root_worker(&self) -> Option<WorkerRef> {
        self.entries
            .iter()
            .filter(|(_, bucket)| {
                bucket
                    .iter()
                    .any(|entry| entry.plugin_base.as_deref() == Some("/"))
            })
            .filter_map(|(name, _)| self.served_base(name, "/"))
            .max_by(|left, right| left.worker.dir.cmp(&right.worker.dir))
            .map(|entry| entry.worker.clone())
    }
}

fn admin_worker_info(entry: &ManifestEntry) -> AdminWorkerInfo {
    AdminWorkerInfo {
        kind: entry.worker.kind.clone(),
        name: entry.worker.name.clone(),
        namespace: entry.worker.namespace.clone(),
        origin: entry.origin,
        plugin_base: entry.plugin_base.clone(),
        source: entry.worker.dir.display().to_string(),
        status: if entry.worker.config.enabled {
            "loaded"
        } else {
            "disabled"
        }
        .into(),
        version: entry.worker.version.clone(),
        visibility: entry.worker.config.visibility,
        revision: crate::deploy::worker_revision(&entry.worker.dir),
        staged: entry.staged,
        // Preenchidos pelo admin_workers(), que enxerga o índice inteiro.
        default_version: None,
        address: None,
        limits: worker_limits(&entry.worker),
        keep_versions: entry.worker.config.keep_versions,
        health_check: entry.worker.config.health_check.as_ref().map(|check| {
            AdminWorkerHealthCheckInfo {
                path: check.path.clone(),
                method: check.method.clone(),
                mode: match check.mode {
                    WorkerHealthCheckMode::Manual => "manual",
                    WorkerHealthCheckMode::OnDeploy => "on-deploy",
                }
                .into(),
                timeout_ms: check.timeout_ms,
            }
        }),
    }
}

fn worker_limits(worker: &WorkerRef) -> Option<AdminWorkerLimits> {
    let wasm = match &worker.kind {
        ExecutionKind::StaticSpa { .. } => return None,
        ExecutionKind::WasmModule { .. } => true,
        ExecutionKind::Fullstack { adapter } => {
            adapter == edger_core::execution::WASM_FULLSTACK_ADAPTER
        }
        ExecutionKind::FetchHandler | ExecutionKind::RoutesTable => false,
    };
    let limits = edger_isolation::ResourceLimits::from_config(&worker.config);
    Some(AdminWorkerLimits {
        memory_mb: limits.memory_mb.filter(|_| !wasm),
        timeout_ms: limits.wall_timeout_ms,
    })
}

fn validate_origin_identity(name: &str, origin: WorkerOrigin) -> Result<(), CoreError> {
    if origin == WorkerOrigin::User && CORE_APP_NAMES.contains(&name) {
        return Err(CoreError::new(
            "CORE_NAME_RESERVED",
            format!("worker name is reserved for a core app: {name}"),
        ));
    }
    if origin != WorkerOrigin::User && !CORE_APP_NAMES.contains(&name) {
        return Err(CoreError::new(
            "CORE_NAME_INVALID",
            format!("unknown core worker name: {name}"),
        ));
    }
    Ok(())
}

fn normalize_base(base: &str) -> Option<String> {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    Some(normalized)
}

/// (EDG-103) The single rule for the plugin `base` an indexed version may own:
/// the normalized base, or the reason to index without it. A user app may not
/// own a path of a core app. Returns `(owned, refused)`.
fn claimable_base(
    manifest: &WorkerManifest,
    origin: WorkerOrigin,
) -> (Option<String>, Option<String>) {
    match manifest.base.as_deref().and_then(normalize_base) {
        Some(base) if origin == WorkerOrigin::User && claims_core_path(&base) => (None, Some(base)),
        base => (base, None),
    }
}

/// Whether a base covers `/cpanel` or `/webide`, a version pin of them
/// (`/cpanel@1.0.0`) or anything below. The router matches a base literally
/// but skips empty segments when it looks for an app name, and a client or a
/// proxy may resolve `.`, `..`, `\` and percent escapes, so the first segment
/// is checked in the decoded path. What a `..` removes depends on who resolves
/// it (whether `//` and `%2f` separate segments), so with one of them the name
/// of a core app counts in any segment (EDG-188). Case matters, as in the router.
fn claims_core_path(base: &str) -> bool {
    let decoded = percent_decode_fully(base).replace('\\', "/");
    let segments: Vec<&str> = decoded
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    let checked = if segments.contains(&"..") {
        segments.len()
    } else {
        1
    };
    segments.iter().take(checked).any(|segment| {
        let name = segment.split('@').next().unwrap_or_default();
        CORE_APP_NAMES.contains(&name)
    })
}

/// Decode percent escapes, nested ones included, in a single pass.
/// (EDG-220) Shared with the router's rule for what the root app may not
/// answer: the same reading of the EDG-103 spellings, change them together.
pub(crate) fn percent_decode_fully(raw: &str) -> String {
    let mut out = Vec::with_capacity(raw.len());
    for byte in raw.bytes() {
        out.push(byte);
        while let [.., b'%', high, low] = out[..] {
            let (Some(high), Some(low)) = ((high as char).to_digit(16), (low as char).to_digit(16))
            else {
                break;
            };
            out.truncate(out.len() - 3);
            out.push((high * 16 + low) as u8);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (EDG-103) The single rule for the hosts an indexed version may own: the
/// normalized aliases of the manifest minus the reserved ones, returned apart.
/// Every path that indexes a manifest takes its hosts from here. The worker's
/// `config.hosts` keeps what the manifest declared, so losing a host never
/// opens the name route (EDG-27).
fn claimable_host_aliases(
    state: &ManifestIndexState,
    manifest: &WorkerManifest,
) -> Result<(Vec<String>, Vec<String>), CoreError> {
    Ok(state
        .reserved_hosts
        .split(normalize_host_aliases(&manifest.hosts)?))
}

/// At most one line per version and claim. The name and the version come from a manifest, so
/// they are logged escaped.
fn warn_reserved_claims(name: &str, version: &str, base: Option<&str>, reserved: &[String]) {
    if let Some(base) = base {
        tracing::warn!(
            worker = ?name,
            version = ?version,
            base = ?base,
            "worker declares a base reserved for a core app; indexed without it"
        );
    }
    if !reserved.is_empty() {
        tracing::warn!(
            worker = ?name,
            version = ?version,
            hosts = %reserved.join(","),
            "worker declares a host reserved by the operator; indexed without it"
        );
    }
}

fn normalize_host_aliases(hosts: &[String]) -> Result<Vec<String>, CoreError> {
    let mut aliases = Vec::new();
    for host in hosts {
        let Some(alias) = normalize_host_alias(host)? else {
            continue;
        };
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    Ok(aliases)
}

fn lock_err() -> CoreError {
    CoreError::new("LOCK_ERROR", "manifest index lock poisoned")
}

fn routing_unavailable() -> CoreError {
    CoreError::new("ROUTING_UNAVAILABLE", "application not available")
}

#[cfg(test)]
fn poison_manifest_index_lock(index: &ManifestIndex) {
    index.poison_lock_for_test();
}

/// The app a version directory belongs to, and who changes its files.
pub(crate) struct ManifestOwner<'a> {
    pub(crate) principal: &'a ApiKeyPrincipal,
    pub(crate) origin: WorkerOrigin,
    pub(crate) name: &'a str,
    pub(crate) version: &'a str,
    /// What to do when the identity would change; ends the message.
    pub(crate) advice: &'static str,
}

impl ManifestOwner<'_> {
    pub(crate) fn refuse_other_identity(
        &self,
        (name, version): &(String, String),
    ) -> Result<(), CoreError> {
        if (name.as_str(), version.as_str()) == (self.name, self.version) {
            return Ok(());
        }
        Err(CoreError::new(
            "MANIFEST_IDENTITY_CHANGED",
            format!(
                "the files would not keep the name and the version of {}@{} (it would load as {name:?}, version {version:?}); {}",
                self.name, self.version, self.advice
            ),
        ))
    }
}

pub(crate) fn declares_release(manifest: &WorkerManifest) -> bool {
    manifest
        .release
        .as_deref()
        .is_some_and(|release| !release.trim().is_empty())
}

/// The apps that ship with EdgeR.
const CORE_APP_NAMES: [&str; 2] = ["cpanel", "webide"];

pub(crate) fn is_core_app(name: &str) -> bool {
    CORE_APP_NAMES.contains(&name)
}

/// (EDG-107) The single rule for changing a core app: only root may, whatever
/// the permissions, the scope or the role of the caller. The Admin API router
/// applies it to every write route that carries the app name in the path; the
/// callers that learn the name later (package install, routing policy query)
/// call it themselves.
pub(crate) fn require_core_root(principal: &ApiKeyPrincipal, name: &str) -> Result<(), CoreError> {
    if principal.is_root || !is_core_app(name) {
        return Ok(());
    }
    // The code is repeated in the message because an MCP tool failure carries
    // only the status and the message.
    Err(CoreError::new(
        "CORE_REQUIRES_ROOT",
        format!("only root may change a core app (CORE_REQUIRES_ROOT): {name}"),
    ))
}

/// Whether a version of an app other than `name` matches. Every version
/// counts, a disabled, a staged or an internal one too.
fn other_app_declares(
    state: &ManifestIndexState,
    name: &str,
    declares: impl Fn(&ManifestEntry) -> bool,
) -> bool {
    state
        .entries
        .iter()
        .any(|(other, bucket)| other != name && bucket.iter().any(&declares))
}

/// A host belongs to the name of the app that registered it: another name may
/// not declare it. Versions of the same name may repeat it.
fn refuse_taken_hosts(
    state: &ManifestIndexState,
    name: &str,
    hosts: &[String],
) -> Result<(), CoreError> {
    match hosts
        .iter()
        .find(|host| other_app_declares(state, name, |entry| entry.declares_host(host)))
    {
        Some(host) => Err(CoreError::new(
            "COLLISION",
            format!("duplicate host route: {host}"),
        )),
        None => Ok(()),
    }
}

/// `/shop` and `/shop/` are the same base for the ownership.
fn base_owner_key(base: &str) -> &str {
    match base.trim_end_matches('/') {
        "" => base,
        trimmed => trimmed,
    }
}

/// (EDG-101) A `base` belongs to the app that declares it in any version,
/// served or not: another app may not start to declare it. An app that already
/// shares one, from a directory loaded that way, goes on publishing versions.
fn refuse_taken_base(
    state: &ManifestIndexState,
    name: &str,
    base: Option<&str>,
) -> Result<(), CoreError> {
    let Some(base) = base else {
        return Ok(());
    };
    let already_declared = state
        .entries
        .get(name)
        .is_some_and(|bucket| bucket.iter().any(|entry| entry.declares_base(base)));
    if already_declared || !other_app_declares(state, name, |entry| entry.declares_base(base)) {
        return Ok(());
    }
    Err(CoreError::new(
        "COLLISION",
        format!("duplicate base: {base}"),
    ))
}

/// The insertion side of `refuse_taken_base`: the `base` when it is kept
/// although another app declares it too.
fn admit_base(
    state: &ManifestIndexState,
    name: &str,
    base: Option<&str>,
    claim: BaseClaim,
) -> Result<Option<String>, CoreError> {
    match refuse_taken_base(state, name, base) {
        Err(_) if claim == BaseClaim::Loaded => Ok(base.map(str::to_owned)),
        refused => refused.map(|()| None),
    }
}

fn warn_shared_base(name: &str, version: &str, base: Option<&str>) {
    if let Some(base) = base {
        tracing::warn!(
            worker = ?name,
            version = ?version,
            base = ?base,
            "another app already declares this base; keep it in only one of them"
        );
    }
}

fn check_routing_policy_eligibility(
    state: &ManifestIndexState,
    policy: &RoutingPolicy,
    require_indexed_name: bool,
) -> Result<(), CoreError> {
    if CORE_APP_NAMES.contains(&policy.name.as_str()) {
        return Err(CoreError::new(
            "CORE_NAME_RESERVED",
            format!("worker name is reserved for a core app: {}", policy.name),
        ));
    }
    let bucket = state.entries.get(&policy.name);
    if bucket.is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.origin != WorkerOrigin::User)
    }) {
        return Err(CoreError::new(
            "CORE_BUNDLED_IMMUTABLE",
            format!("core worker {} cannot have a routing policy", policy.name),
        ));
    }
    if !require_indexed_name {
        return Ok(());
    }
    let Some(bucket) = bucket else {
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {}", policy.name),
        ));
    };
    let Some(traffic) = &policy.traffic else {
        return Ok(());
    };
    for version in &traffic.versions {
        let Some(entry) = bucket
            .iter()
            .find(|entry| entry.worker.version == version.version)
        else {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker {}@{} does not exist", policy.name, version.version),
            ));
        };
        if entry.staged {
            return Err(CoreError::new(
                "PROMOTE_STAGED_MARKER_PRESENT",
                format!("worker {}@{} is staged", policy.name, version.version),
            ));
        }
        if entry.worker.config.visibility == WorkerVisibility::Internal {
            return Err(CoreError::new(
                "PROMOTE_INTERNAL_VERSION",
                format!("worker {}@{} is internal", policy.name, version.version),
            ));
        }
        if !entry.worker.config.enabled {
            return Err(CoreError::validation(
                "routingPolicy.traffic",
                format!("worker {}@{} is disabled", policy.name, version.version),
            ));
        }
    }
    Ok(())
}

/// The version that the route without a version serves: the public default, or,
/// for an app that has no public version, what `resolve_worker(name, None)`
/// chooses, which may be an internal one.
fn served_version_locked(state: &ManifestIndexState, name: &str) -> Option<String> {
    public_default_locked(state, name)
        .or_else(|_| resolve_version_locked(state, name, None))
        .ok()
}

/// The version the public unversioned route serves: among the enabled,
/// public, non-staged versions, the promoted default when it is one of them,
/// otherwise the highest semver. An internal draft never counts, whatever
/// its semver. `resolve_public_worker` and the retention (EDG-98) share it.
fn public_default_locked(state: &ManifestIndexState, name: &str) -> Result<String, CoreError> {
    public_default_with(state, name, None)
}

/// [`public_default_locked`] as if the version `added`, enabled and public,
/// were in the index too (EDG-71).
fn public_default_with(
    state: &ManifestIndexState,
    name: &str,
    added: Option<&str>,
) -> Result<String, CoreError> {
    #[cfg(test)]
    tests::DEFAULT_LOOKUPS.set(tests::DEFAULT_LOOKUPS.get() + 1);
    let versions: Vec<&str> = state
        .entries
        .get(name)
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry.worker.config.enabled
                && !entry.staged
                && entry.worker.config.visibility == WorkerVisibility::Public
        })
        .map(|entry| entry.worker.version.as_str())
        .chain(added)
        .collect();
    let promoted = state
        .default_versions
        .get(name)
        .filter(|version| versions.contains(&version.as_str()))
        .cloned();
    // Resolved even with a pointer: a version that does not parse fails the
    // route either way.
    let highest = resolve_semver(versions, None)?;
    Ok(promoted.unwrap_or(highest))
}

/// The version rule of `resolve_worker(name, version)` reduced to the
/// version VALUE (EDG-34 round 4, F1): the bucket's enabled entries
/// (non-staged ones when no version is requested), then the promoted
/// default pointer when it still names one of them, otherwise the semver
/// resolution over them (`pick_highest` for no request). Both
/// `resolve_worker` (which then clones the matching entry) and
/// `resolve_default_version` (which returns the value only) run through
/// this, so the rule cannot drift between the two.
fn resolve_version_locked(
    state: &ManifestIndexState,
    name: &str,
    version: Option<&str>,
) -> Result<String, CoreError> {
    let bucket = state
        .entries
        .get(name)
        .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker not found: {name}")))?;
    let enabled = bucket
        .iter()
        .filter(|entry| entry.worker.config.enabled && (version.is_some() || !entry.staged))
        .collect::<Vec<_>>();
    if enabled.is_empty() {
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {name}"),
        ));
    }

    // The exact version is the only way to a draft that cannot be compared.
    if let Some(version) = version.filter(|version| *version != "latest") {
        if enabled.iter().any(|entry| entry.worker.version == version) {
            return Ok(version.to_string());
        }
    }
    let enabled = without_unroutable_drafts(enabled);

    let resolved = match version {
        Some(version) => resolve_semver(
            enabled
                .iter()
                .map(|entry| entry.worker.version.as_str())
                .collect(),
            Some(version),
        )?,
        None => state
            .default_versions
            .get(name)
            .filter(|version| {
                enabled
                    .iter()
                    .any(|entry| entry.worker.version == version.as_str())
            })
            .cloned()
            .unwrap_or(resolve_semver(
                enabled
                    .iter()
                    .map(|entry| entry.worker.version.as_str())
                    .collect(),
                None,
            )?),
    };
    Ok(resolved)
}

/// (EDG-142) The candidates of a choice that has to compare versions, without the
/// internal drafts that cannot be compared: a draft never takes the others out
/// of service. A public one still does, and drafts alone fail as they did.
fn without_unroutable_drafts(entries: Vec<&ManifestEntry>) -> Vec<&ManifestEntry> {
    let kept: Vec<&ManifestEntry> = entries
        .iter()
        .copied()
        .filter(|entry| {
            entry.worker.config.visibility != WorkerVisibility::Internal
                || is_routable_version(&entry.worker.version)
        })
        .collect();
    if kept.is_empty() {
        entries
    } else {
        kept
    }
}

/// Whether a route without a version can resolve an app that has `version`: one
/// that cannot be compared fails the route of the whole app.
pub(crate) fn is_routable_version(version: &str) -> bool {
    resolve_semver(vec![version], None).is_ok()
}

fn resolve_semver(available: Vec<&str>, requested: Option<&str>) -> Result<String, CoreError> {
    let req = requested.unwrap_or("latest");
    if req == "latest" {
        return pick_highest(available);
    }
    if available.contains(&req) {
        return Ok(req.to_string());
    }
    if looks_like_version_req(req) {
        return pick_highest_matching(available, req);
    }
    Err(CoreError::new(
        "NOT_FOUND",
        format!("version {req} not available"),
    ))
}

/// EDG-27/EDG-31: o guard de rota de data plane reduzido a uma versão — a
/// versão seria admitida na origem pública sem dono (pedido sem credencial
/// interna que não chegou num host do app). Uma versão que declara `hosts`
/// sem `nameRoute: true` não é admitida ali. É a própria regra do guard
/// (`pipeline::require_data_plane_route_allowed` usa este predicado), então
/// a decisão EDG-31 de "escondido na origem" não pode divergir dela.
pub(crate) fn admitted_on_public_origin(worker: &WorkerRef) -> bool {
    worker.config.name_route || worker.config.hosts.is_empty()
}

/// EDG-31 (F1): o agregado "escondido" considera só as versões que alguma
/// rota pública por nome ou pin consegue alcançar — habilitadas e públicas
/// (`WorkerVisibility::Public`), incluindo as staged habilitadas (um pin,
/// inclusive `@latest`, alcança uma staged pública). Desabilitadas e
/// internas não contam. Sem nenhuma versão alcançável o agregado é vazio e
/// a app conta como escondida (a resposta equivalente é a de worker
/// inexistente em todos esses casos).
fn hidden_on_public_origin_locked(state: &ManifestIndexState, name: &str) -> bool {
    state.entries.get(name).is_some_and(|entries| {
        entries
            .iter()
            .filter(|entry| {
                entry.worker.config.enabled
                    && entry.worker.config.visibility == WorkerVisibility::Public
            })
            .all(|entry| !admitted_on_public_origin(&entry.worker))
    })
}

fn looks_like_version_req(req: &str) -> bool {
    req.starts_with(['^', '~', '>', '<', '='])
        || req.contains(',')
        || req.contains("||")
        || req.contains('*')
        || req.contains('x')
        || req.contains('X')
}

fn pick_highest_matching(available: Vec<&str>, req: &str) -> Result<String, CoreError> {
    let requirement = semver::VersionReq::parse(req)
        .map_err(|_| CoreError::new("PARSE_ERROR", format!("invalid semver requirement: {req}")))?;
    let mut best: Option<semver::Version> = None;
    let mut best_raw = String::new();
    for version in available {
        if version == "latest" {
            continue;
        }
        let parsed = semver::Version::parse(version)
            .map_err(|_| CoreError::new("PARSE_ERROR", format!("invalid semver: {version}")))?;
        if requirement.matches(&parsed) && best.as_ref().is_none_or(|current| parsed > *current) {
            best = Some(parsed);
            best_raw = version.to_string();
        }
    }
    if best_raw.is_empty() {
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("no version satisfies {req}"),
        ));
    }
    Ok(best_raw)
}

fn pick_highest(available: Vec<&str>) -> Result<String, CoreError> {
    let mut best: Option<semver::Version> = None;
    let mut best_raw = String::new();
    let mut has_latest = false;
    for v in available {
        if v == "latest" {
            has_latest = true;
            continue;
        }
        let parsed = semver::Version::parse(v)
            .map_err(|_| CoreError::new("PARSE_ERROR", format!("invalid semver: {v}")))?;
        if best.as_ref().is_none_or(|b| parsed > *b) {
            best = Some(parsed);
            best_raw = v.to_string();
        }
    }
    if best_raw.is_empty() && has_latest {
        return Ok("latest".into());
    }
    if best_raw.is_empty() {
        return Err(CoreError::new("NOT_FOUND", "no versions available"));
    }
    Ok(best_raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use edger_core::WorkerManifest;

    use crate::routing_policy::parse_routing_policy;

    fn manifest(name: &str, version: &str) -> WorkerManifest {
        WorkerManifest {
            name: name.into(),
            version: Some(version.into()),
            ..Default::default()
        }
    }

    thread_local! {
        /// How many times this thread looked for the default version of an app.
        pub(super) static DEFAULT_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// EDG-142 [E3]: a visit under a `base` looks for the default version of
    /// each app once, whatever the number of versions, and from the route to the
    /// answer.
    #[tokio::test]
    async fn a_visit_looks_for_the_default_version_once_per_app() {
        use tower::ServiceExt;

        struct Mock;
        impl edger_worker::IsolateFactory for Mock {
            fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn edger_core::Isolate> {
                Box::new(edger_isolation::MockIsolate::new())
            }
        }

        let root = tempfile::tempdir().unwrap();
        // `near` declares the longer base in versions it does not serve.
        for (name, base, versions) in [("near", "/shop/item", 12), ("shop", "/shop", 30)] {
            for minor in 0..versions {
                let dir = root.path().join(format!("{name}@1.{minor}.0"));
                std::fs::create_dir(&dir).unwrap();
                let manifest = format!(
                    "name: {name}\nversion: 1.{minor}.0\nkind: static\nentrypoint: index.html\nbase: {base}\n"
                );
                std::fs::write(dir.join("manifest.yaml"), manifest).unwrap();
                std::fs::write(dir.join("index.html"), format!("{name} {minor}")).unwrap();
            }
        }
        let last = root.path().join("near@2.0.0");
        std::fs::create_dir(&last).unwrap();
        std::fs::write(
            last.join("manifest.yaml"),
            "name: near\nversion: 2.0.0\nkind: static\nentrypoint: index.html\n",
        )
        .unwrap();
        std::fs::write(last.join("index.html"), "near").unwrap();
        let index =
            crate::manifest_loader::load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();

        let looked = |work: &dyn Fn()| {
            let before = DEFAULT_LOOKUPS.get();
            work();
            DEFAULT_LOOKUPS.get() - before
        };
        let route = |path: &str| {
            let found = index.plugin_for_path(path);
            found.map(|(plugin, _)| (plugin.name, plugin.manifest.version.unwrap()))
        };
        let shop = Some(("shop".to_string(), "1.29.0".to_string()));
        assert_eq!(route("/shop/item/1"), shop);
        assert_eq!(looked(&|| drop(route("/shop/item/1"))), 2, "two apps");
        assert_eq!(looked(&|| drop(route("/shop/a"))), 1, "one app");
        assert_eq!(looked(&|| drop(route("/other"))), 0, "no app");

        let server = crate::server::ServerState::new_unready();
        let pool = edger_worker::WorkerPool::with_factory(
            edger_worker::PoolConfig::default(),
            std::sync::Arc::new(Mock),
        );
        server.mark_ready(pool.clone());
        let app = crate::build_pipeline(crate::pipeline::OrchestratorState {
            server,
            pool,
            index: index.clone(),
            auth: crate::auth::ControlAuth::with_static_key("root"),
        });
        let visit = axum::http::Request::get("/shop/item/1")
            .header("host", "edger.local")
            .body(axum::body::Body::empty())
            .unwrap();
        let before = DEFAULT_LOOKUPS.get();
        let status = app.oneshot(visit).await.unwrap().status();
        assert_ne!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(DEFAULT_LOOKUPS.get() - before, 2, "the whole visit");
    }

    #[test]
    fn poisoned_lock_is_not_a_missing_routing_policy() {
        let mut index = ManifestIndex::new();
        index
            .insert(PathBuf::from("/w/app"), manifest("app", "1.0.0"))
            .unwrap();
        let policy = parse_routing_policy(
            br#"{"name":"app","tenantAccess":{"mode":"allowlist","tenants":["acme"]}}"#,
        )
        .unwrap();
        index.apply_routing_policy(policy).unwrap();
        assert!(index.routing_policy("app").unwrap().is_some());

        poison_manifest_index_lock(&index);

        let err = index.routing_policy("app").unwrap_err();
        assert_eq!(err.code, "LOCK_ERROR", "{err}");
        assert!(
            !matches!(index.routing_policy("app"), Ok(None)),
            "a poisoned index must not look like a missing policy"
        );
    }

    #[test]
    fn insert_detects_collision() {
        let mut index = ManifestIndex::new();
        let dir = PathBuf::from("/w/hello");
        index
            .insert(dir.clone(), manifest("hello", "1.0.0"))
            .unwrap();
        let err = index.insert(dir, manifest("hello", "1.0.0")).unwrap_err();
        assert_eq!(err.code, "COLLISION");
    }

    #[test]
    fn latest_picks_highest_semver() {
        let mut index = ManifestIndex::new();
        index
            .insert(PathBuf::from("/w/a"), manifest("@acme/api", "1.0.0"))
            .unwrap();
        index
            .insert(PathBuf::from("/w/b"), manifest("@acme/api", "2.0.0"))
            .unwrap();
        let worker = index.resolve_worker("@acme/api", None).unwrap();
        assert_eq!(worker.version, "2.0.0");
    }

    #[test]
    fn semver_range_picks_highest_matching_version() {
        let mut index = ManifestIndex::new();
        index
            .insert(PathBuf::from("/w/a"), manifest("@acme/api", "1.2.0"))
            .unwrap();
        index
            .insert(PathBuf::from("/w/b"), manifest("@acme/api", "1.4.0"))
            .unwrap();
        index
            .insert(PathBuf::from("/w/c"), manifest("@acme/api", "2.0.0"))
            .unwrap();

        let worker = index.resolve_worker("@acme/api", Some("^1.0.0")).unwrap();

        assert_eq!(worker.version, "1.4.0");
    }

    #[test]
    fn exact_version_request_does_not_behave_like_caret_range() {
        let mut index = ManifestIndex::new();
        index
            .insert(PathBuf::from("/w/a"), manifest("@acme/api", "1.0.1"))
            .unwrap();

        let err = index
            .resolve_worker("@acme/api", Some("1.0.0"))
            .unwrap_err();

        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn semver_range_without_match_returns_not_found() {
        let mut index = ManifestIndex::new();
        index
            .insert(PathBuf::from("/w/a"), manifest("@acme/api", "2.0.0"))
            .unwrap();

        let err = index
            .resolve_worker("@acme/api", Some("~1.2.0"))
            .unwrap_err();

        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn cpanel_rejects_disabling_its_last_enabled_version() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();

        let err = index
            .set_worker_enabled("cpanel", Some("1.0.0"), false)
            .unwrap_err();

        assert_eq!(err.code, "CORE_DEFAULT_REQUIRED");
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
    }

    #[test]
    fn cpanel_can_keep_an_inactive_version_disabled() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        index
            .set_worker_enabled("cpanel", Some("1.0.0"), true)
            .unwrap();
        index
            .set_worker_enabled("cpanel", Some("2.0.0"), false)
            .unwrap();

        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
    }

    #[test]
    fn enabling_cpanel_version_atomically_disables_the_other_versions() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        index
            .set_worker_enabled("cpanel", Some("1.0.0"), true)
            .unwrap();

        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
        let workers = index.admin_workers();
        assert_eq!(
            workers
                .iter()
                .find(|worker| worker.name == "cpanel" && worker.version == "2.0.0")
                .unwrap()
                .status,
            "disabled"
        );
    }

    #[test]
    fn inserting_enabled_cpanel_version_disables_the_previous_default() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );
        let workers = index.admin_workers();
        assert_eq!(
            workers
                .iter()
                .find(|worker| worker.name == "cpanel" && worker.version == "1.0.0")
                .unwrap()
                .status,
            "disabled"
        );
    }

    // D8 item 3: um cPanel mais antigo inserido depois (overlay carregado
    // após o bundled no boot) não pode desabilitar a versão mais nova ativa.
    #[test]
    fn inserting_older_enabled_cpanel_keeps_the_newer_default() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );
        let workers = index.admin_workers();
        assert_eq!(
            workers
                .iter()
                .find(|worker| worker.name == "cpanel" && worker.version == "1.0.0")
                .unwrap()
                .status,
            "disabled"
        );
    }

    // D19: o install usa esta consulta para não reativar um cPanel mais
    // antigo que o ativo.
    #[test]
    fn cpanel_version_is_older_than_active_follows_semver_and_scope() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert(PathBuf::from("/w/other-1"), manifest("other", "1.0.0"))
            .unwrap();

        // mais antiga que a ativa → true
        assert!(index.cpanel_version_is_older_than_active("cpanel", "1.0.0"));
        // mais nova que a ativa → false
        assert!(!index.cpanel_version_is_older_than_active("cpanel", "2.1.0"));
        // worker que não é cpanel → false
        assert!(!index.cpanel_version_is_older_than_active("other", "1.0.0"));
        // versão que não é semver → false
        assert!(!index.cpanel_version_is_older_than_active("cpanel", "next"));
    }

    // D23: habilitar uma versão STAGED do cPanel muda só o flag dela — a
    // versão ativa continua servida até o promote.
    #[test]
    fn enabling_staged_cpanel_keeps_the_active_version_enabled() {
        let root = tempfile::tempdir().unwrap();
        let active_dir = root.path().join("cpanel-1");
        std::fs::create_dir_all(&active_dir).unwrap();
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                active_dir,
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        let staged_dir = root.path().join("cpanel-2");
        std::fs::create_dir_all(&staged_dir).unwrap();
        std::fs::write(
            staged_dir.join(".edger-revision"),
            "revision-v2\nstaged=true\n",
        )
        .unwrap();
        index
            .insert_with_origin(
                staged_dir,
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        index
            .set_worker_enabled("cpanel", Some("2.0.0"), true)
            .unwrap();

        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "1.0.0"
        );
        let workers = index.admin_workers();
        assert_eq!(
            workers
                .iter()
                .find(|worker| worker.name == "cpanel" && worker.version == "1.0.0")
                .unwrap()
                .status,
            "loaded"
        );
    }

    #[test]
    fn user_worker_cannot_claim_core_name_or_pathname() {
        let mut index = ManifestIndex::new();
        let err = index
            .insert(PathBuf::from("/w/cpanel"), manifest("cpanel", "1.0.0"))
            .unwrap_err();
        assert_eq!(err.code, "CORE_NAME_RESERVED");

        let mut claims_path = manifest("other", "1.0.0");
        claims_path.base = Some("/webide".into());
        let err = index
            .refuse_reserved_claims(&claims_path, WorkerOrigin::User)
            .unwrap_err();
        assert_eq!(err.code, "CORE_NAME_RESERVED");
        // Already on disk: indexed, without the base (EDG-103).
        index
            .insert(PathBuf::from("/w/other"), claims_path)
            .unwrap();
        assert!(index.resolve_worker("other", None).is_ok());
        assert!(index.plugin_for_path("/webide/").is_none());
    }

    #[test]
    fn bundled_core_worker_cannot_be_removed() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/webide"),
                manifest("webide", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();

        let err = index.remove_worker("webide", "1.0.0").unwrap_err();

        assert_eq!(err.code, "CORE_BUNDLED_IMMUTABLE");
        assert_eq!(
            index.resolve_worker("webide", None).unwrap().version,
            "1.0.0"
        );
    }

    #[test]
    fn last_overlay_core_worker_cannot_be_removed() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/overlay/webide"),
                manifest("webide", "1.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        let err = index.remove_worker("webide", "1.0.0").unwrap_err();

        assert_eq!(err.code, "CORE_DEFAULT_REQUIRED");
        assert_eq!(index.admin_workers().len(), 1);
    }

    #[test]
    fn base_root_registers_shell_without_plugin_wildcard() {
        let mut index = ManifestIndex::new();
        let mut manifest = manifest("shell-demo", "1.0.0");
        manifest.base = Some("/".into());
        index.insert(PathBuf::from("/w/shell"), manifest).unwrap();

        let shell = index.shell().unwrap();
        assert_eq!(shell.name, "shell-demo");
        assert!(index.plugin_for_path("/todos").is_none());
        assert!(index.homepage().is_some());
    }

    /// The host of `caiu` that only the disk had went to `dono` meanwhile: the
    /// adopted version does not claim it again.
    #[test]
    fn an_adopted_version_leaves_a_host_that_another_app_took() {
        let root = tempfile::tempdir().unwrap();
        let hosted = |name: &str, host: &str| WorkerManifest {
            hosts: vec![host.into()],
            ..manifest(name, "1.0.0")
        };
        let dir = root.path().join("caiu");
        let mut serving = ManifestIndex::new();
        serving
            .insert(dir.clone(), hosted("caiu", "caiu.test"))
            .unwrap();
        for host in ["novo.test", "livre.test"] {
            serving
                .reserve_disk_claims("caiu", "1.0.0", &[hosted("caiu", host)])
                .unwrap();
        }
        let mut fresh = ManifestIndex::new();
        fresh
            .insert(root.path().join("dono"), hosted("dono", "novo.test"))
            .unwrap();
        assert!(fresh.adopt(&serving, &dir));

        let mut next = hosted("dono", "novo.test");
        next.version = Some("2.0.0".into());
        fresh.insert(root.path().join("dono-2"), next).unwrap();
        for host in ["caiu.test", "livre.test"] {
            let error = fresh
                .insert(root.path().join("outro"), hosted("outro", host))
                .unwrap_err();
            assert_eq!(error.code, "COLLISION", "{host}");
        }
    }

    // Mutation captured: clearing only the name-route staged flag leaves a
    // promoted `base: /` worker absent from homepage and shell routing.
    #[test]
    fn promoting_staged_root_activates_homepage_and_shell_routes() {
        let root = tempfile::tempdir().unwrap();
        let active_dir = root.path().join("shell-v1");
        let staged_dir = root.path().join("shell-v2");
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&staged_dir).unwrap();
        std::fs::write(
            staged_dir.join(crate::deploy::REVISION_FILE),
            "revision-v2\nstaged=true\n",
        )
        .unwrap();

        let mut active = manifest("shell-demo", "1.0.0");
        active.base = Some("/".into());
        let mut staged = manifest("shell-demo", "2.0.0");
        staged.base = Some("/".into());
        let mut index = ManifestIndex::new();
        index.insert(active_dir, active).unwrap();
        index.insert(staged_dir.clone(), staged).unwrap();

        assert_eq!(index.homepage().unwrap().version, "1.0.0");
        assert_eq!(index.shell().unwrap().version, "1.0.0");

        crate::deploy::clear_worker_staged(&staged_dir).unwrap();
        index.promote_worker("shell-demo", "2.0.0").unwrap();

        assert_eq!(index.homepage().unwrap().version, "2.0.0");
        assert_eq!(index.shell().unwrap().version, "2.0.0");
    }

    // Mutation captured: collapsing every marker read error into "not staged"
    // indexes an unreadable staged version as ordinary public traffic.
    #[test]
    fn unreadable_revision_marker_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let worker_dir = root.path().join("worker");
        std::fs::create_dir_all(worker_dir.join(crate::deploy::REVISION_FILE)).unwrap();
        let mut index = ManifestIndex::new();

        let error = index
            .insert(worker_dir, manifest("worker", "1.0.0"))
            .unwrap_err();

        assert_eq!(error.code, "DEPLOY_IO");
    }

    // EDG-21: the persisted toggle inside the version dir wins over the
    // manifest value at load, in both directions; an absent marker keeps the
    // manifest value (default true).
    #[test]
    fn persisted_enabled_marker_wins_over_the_manifest_at_load() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hello@1.0.0");
        std::fs::create_dir_all(&dir).unwrap();
        // manifest says enabled; the marker records an explicit operator
        // disable.
        std::fs::write(
            dir.join("manifest.yaml"),
            "name: hello\nversion: \"1.0.0\"\nenabled: true\nentrypoint: index.html\nkind: static\n",
        )
        .unwrap();
        std::fs::write(dir.join("index.html"), "hello").unwrap();
        std::fs::write(dir.join(crate::deploy::ENABLED_FILE), "enabled=false\n").unwrap();

        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(dir.clone(), manifest("hello", "1.0.0"), WorkerOrigin::User)
            .unwrap();
        assert_eq!(
            index.resolve_worker("hello", None).unwrap_err().code,
            "NOT_FOUND"
        );
        let workers = index.admin_workers();
        assert_eq!(workers[0].status, "disabled");

        // the other direction: manifest disabled, marker records an explicit
        // enable.
        let dir2 = root.path().join("app@2.0.0");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(
            dir2.join("manifest.yaml"),
            "name: app\nversion: \"2.0.0\"\nenabled: false\nentrypoint: index.html\nkind: static\n",
        )
        .unwrap();
        std::fs::write(dir2.join("index.html"), "app").unwrap();
        std::fs::write(dir2.join(crate::deploy::ENABLED_FILE), "enabled=true\n").unwrap();

        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(dir2.clone(), manifest("app", "2.0.0"), WorkerOrigin::User)
            .unwrap();
        assert_eq!(index.resolve_worker("app", None).unwrap().version, "2.0.0");
        let workers = index.admin_workers();
        assert_eq!(workers[0].status, "loaded");

        // and a malformed marker falls back to the manifest value.
        let dir3 = root.path().join("bad@3.0.0");
        std::fs::create_dir_all(&dir3).unwrap();
        std::fs::write(
            dir3.join("manifest.yaml"),
            "name: bad\nversion: \"3.0.0\"\nentrypoint: index.html\nkind: static\n",
        )
        .unwrap();
        std::fs::write(dir3.join("index.html"), "bad").unwrap();
        std::fs::write(dir3.join(crate::deploy::ENABLED_FILE), "not-a-toggle\n").unwrap();

        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(dir3.clone(), manifest("bad", "3.0.0"), WorkerOrigin::User)
            .unwrap();
        assert_eq!(index.resolve_worker("bad", None).unwrap().version, "3.0.0");
    }

    // EDG-21: enabling a cPanel version that does not exist must fail WITHOUT
    // mutating the bucket (the cPanel mutual-disable rule must not run for a
    // target that will be rejected).
    #[test]
    fn enabling_a_missing_cpanel_version_fails_without_mutating() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        let err = index
            .set_worker_enabled("cpanel", Some("9.9.9"), true)
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // the active version is untouched.
        assert_eq!(
            index.resolve_worker("cpanel", None).unwrap().version,
            "2.0.0"
        );
        let workers = index.admin_workers();
        assert_eq!(
            workers
                .iter()
                .find(|worker| worker.version == "2.0.0")
                .unwrap()
                .status,
            "loaded"
        );
    }

    // EDG-21: the plan reports every version whose flag the cPanel
    // enable/disable operation assigns, in insertion order with the target
    // last, and `removes_default` mirrors the pointer rule of
    // `set_worker_enabled`.
    #[test]
    fn plan_worker_enabled_reports_the_cpanel_change_set() {
        let mut index = ManifestIndex::new();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v1"),
                manifest("cpanel", "1.0.0"),
                WorkerOrigin::CoreBundled,
            )
            .unwrap();
        index
            .insert_with_origin(
                PathBuf::from("/w/cpanel-v2"),
                manifest("cpanel", "2.0.0"),
                WorkerOrigin::CoreOverlay,
            )
            .unwrap();

        let plan = index
            .plan_worker_enabled("cpanel", Some("1.0.0"), true)
            .unwrap();
        assert_eq!(plan.target_version, "1.0.0");
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.changes[0].version, "2.0.0");
        assert!(!plan.changes[0].enabled);
        assert_eq!(plan.changes[1].version, "1.0.0");
        assert!(plan.changes[1].enabled);
        assert!(!plan.removes_default);
        assert_eq!(plan.info.status, "loaded");

        // a user worker: disabling the version the pointer names is flagged
        // as a default removal; after the apply the pointer is gone and the
        // plan is a no-op.
        index
            .insert(PathBuf::from("/w/hello-1"), manifest("hello", "1.0.0"))
            .unwrap();
        index
            .insert(PathBuf::from("/w/hello-2"), manifest("hello", "2.0.0"))
            .unwrap();
        index.promote_worker("hello", "1.0.0").unwrap();
        let plan = index
            .plan_worker_enabled("hello", Some("1.0.0"), false)
            .unwrap();
        assert!(plan.removes_default);
        assert_eq!(plan.changes.len(), 1);
        index
            .set_worker_enabled("hello", Some("1.0.0"), false)
            .unwrap();
        let plan = index
            .plan_worker_enabled("hello", Some("1.0.0"), false)
            .unwrap();
        assert!(plan.changes.is_empty());
        assert!(!plan.removes_default);
    }
}
