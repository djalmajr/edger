//! Deno module bundling hooks.

use rustix::fs::FileType;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::version_dir;
use edger_core::IsolationError;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::watch;

#[path = "bundle_limits.rs"]
mod bundle_limits;

pub(crate) use bundle_limits::BundleCancel;
pub use bundle_limits::BundleLimits;
#[cfg(feature = "multiproc")]
pub(crate) use bundle_limits::{evict_running_bundle, EvictedBundle};
use bundle_limits::{
    is_limit_error, output_text, run_bounded, take_turn, take_turn_blocking, BundleRun, BundleTurn,
    RunError,
};
#[cfg(feature = "deno")]
pub use bundle_limits::{stop_bundling, BUNDLE_MEMORY_VAR, BUNDLE_TIMEOUT_VAR};

/// Loaded module bundle metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleBundle {
    pub path: String,
    pub format: BundleFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFormat {
    JavaScript,
}

/// Loads or builds worker module artifacts.
pub trait ModuleBundler: Send + Sync {
    fn bundle_entrypoint(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        output_dir: &Path,
    ) -> Result<ModuleBundle, IsolationError>;
}

/// Bundles a worker entrypoint into one ESM artifact through the Deno CLI.
#[derive(Debug, Clone, Default)]
pub struct DenoCliBundler {
    executable: Option<String>,
    /// `None`: the operator's limits (EDG-108).
    limits: Option<BundleLimits>,
}

impl DenoCliBundler {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: Some(executable.into()),
            limits: None,
        }
    }

    /// Use these limits instead of the operator's.
    pub fn with_limits(mut self, limits: BundleLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn limits(&self) -> BundleLimits {
        self.limits.unwrap_or_else(BundleLimits::from_env)
    }

    pub fn executable_candidates(&self) -> Vec<String> {
        if let Some(executable) = &self.executable {
            return vec![executable.clone()];
        }
        deno_executable_candidates()
    }
}

impl ModuleBundler for DenoCliBundler {
    fn bundle_entrypoint(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        output_dir: &Path,
    ) -> Result<ModuleBundle, IsolationError> {
        // No worker timeout is known here: the wait for the turn takes the
        // time limit of a bundle.
        self.bundle_entrypoint_within(
            worker_dir,
            entrypoint,
            output_dir,
            self.limits().timeout,
            BundleCancel::default(),
        )
    }
}

/// `bundle_entrypoint` with an explicit ORIGIN signal (EDG-30): the returned
/// `cacheable` flag is true ONLY when the real `deno bundle` produced the
/// file (first attempt or the EDG-14 retry). A file written by the minimal
/// relative-module fallback — the real bundler failed on a registry error —
/// comes back `cacheable = false`, so the per-version cache (EDG-20) never
/// publishes it. The signal lives in the return value, not in the bundle's
/// header comment.
impl DenoCliBundler {
    /// `bundle_entrypoint` for a synchronous caller: waits for the turn to
    /// bundle (EDG-108) for at most `wait` and stops when `cancel` says so.
    pub(crate) fn bundle_entrypoint_within(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        output_dir: &Path,
        wait: Duration,
        cancel: BundleCancel,
    ) -> Result<ModuleBundle, IsolationError> {
        // This process runs one Deno, so its version tells nothing apart here.
        let key = worker_bundle_key(worker_dir, "")?;
        let run = BundleRun::new(worker_dir, self.limits(), cancel).with_key(key);
        let _turn = take_turn_blocking(&run, wait)?;
        // The origin signal (EDG-30) is dropped here: these callers never
        // publish to the per-version cache.
        self.bundle_entrypoint_origin(worker_dir, entrypoint, output_dir, &run.start())
            .map(|(bundle, _cacheable)| bundle)
    }

    /// The caller holds the turn to bundle, and `run` is its running clock.
    fn bundle_entrypoint_origin(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        output_dir: &Path,
        run: &BundleRun,
    ) -> Result<(ModuleBundle, bool), IsolationError> {
        self.run_bundler(worker_dir, entrypoint, output_dir, run)
            .inspect(|_| run.succeeded())
    }

    fn run_bundler(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        output_dir: &Path,
        run: &BundleRun,
    ) -> Result<(ModuleBundle, bool), IsolationError> {
        let worker_dir = worker_dir.canonicalize().map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_WORKER_DIR",
                format!("invalid worker_dir: {err}"),
            )
        })?;
        let entrypoint = entrypoint.canonicalize().map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_ENTRYPOINT",
                format!("invalid entrypoint: {err}"),
            )
        })?;
        if !entrypoint.starts_with(&worker_dir) {
            return Err(IsolationError::new(
                "DENO_BUNDLE_ENTRYPOINT_DENIED",
                "entrypoint must stay inside worker_dir",
            ));
        }

        std::fs::create_dir_all(output_dir).map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_OUTPUT_DIR",
                format!("failed to create bundle output dir: {err}"),
            )
        })?;
        let output_path = output_dir.join(bundle_file_name(&entrypoint));
        let candidates = self.executable_candidates();
        let mut spawn_errors = Vec::new();

        for executable in &candidates {
            match validate_bundle_graph(executable, &worker_dir, &entrypoint, run) {
                Ok(()) => {}
                Err(BundleCommandError::Limit(err)) => return Err(err),
                Err(BundleCommandError::Spawn(err))
                    if err.kind() == std::io::ErrorKind::NotFound =>
                {
                    spawn_errors.push(format!("{executable}: {err}"));
                    continue;
                }
                Err(BundleCommandError::Spawn(err)) => {
                    return Err(IsolationError::new(
                        "DENO_BUNDLE_GRAPH_FAILED",
                        format!("failed to inspect bundle graph with {executable}: {err}"),
                    ));
                }
                Err(BundleCommandError::Status {
                    code,
                    stderr,
                    stdout,
                }) => {
                    return Err(IsolationError::new(
                        "DENO_BUNDLE_GRAPH_DENIED",
                        format!(
                            "bundle dependency graph rejected with status {code:?}; stderr={}; stdout={}",
                            stderr.trim(),
                            stdout.trim()
                        ),
                    ));
                }
            }
            match run_bundle_command(executable, &worker_dir, &entrypoint, &output_path, run) {
                Ok(()) => {
                    return bundle_from_output(&output_path).map(|bundle| (bundle, true));
                }
                Err(BundleCommandError::Limit(err)) => return Err(err),
                Err(BundleCommandError::Spawn(err))
                    if err.kind() == std::io::ErrorKind::NotFound =>
                {
                    spawn_errors.push(format!("{executable}: {err}"));
                }
                Err(BundleCommandError::Spawn(err)) => {
                    return Err(IsolationError::new(
                        "DENO_BUNDLE_SPAWN_FAILED",
                        format!("failed to spawn {executable}: {err}"),
                    ));
                }
                Err(BundleCommandError::Status {
                    code,
                    stderr,
                    stdout,
                }) => {
                    if !should_try_minimal_relative_fallback(&stderr) {
                        return Err(IsolationError::new(
                            "DENO_BUNDLE_FAILED",
                            format!(
                                "deno bundle exited with status {code:?}; stderr={}; stdout={}",
                                stderr.trim(),
                                stdout.trim()
                            ),
                        ));
                    }
                    // EDG-14: a transient esbuild fetch failure (registry
                    // connect error under load, cold cache) recovers on a
                    // bounded retry, so the real `deno bundle` output wins
                    // before the minimal relative-module fallback is used.
                    std::thread::sleep(BUNDLE_RETRY_DELAY);
                    match run_bundle_command(
                        executable,
                        &worker_dir,
                        &entrypoint,
                        &output_path,
                        run,
                    ) {
                        Ok(()) => {
                            return bundle_from_output(&output_path).map(|bundle| (bundle, true));
                        }
                        Err(BundleCommandError::Limit(err)) => return Err(err),
                        Err(BundleCommandError::Spawn(err))
                            if err.kind() == std::io::ErrorKind::NotFound =>
                        {
                            spawn_errors.push(format!("{executable}: {err}"));
                            continue;
                        }
                        Err(BundleCommandError::Spawn(err)) => {
                            return Err(IsolationError::new(
                                "DENO_BUNDLE_SPAWN_FAILED",
                                format!("failed to spawn {executable} on retry: {err}"),
                            ));
                        }
                        Err(BundleCommandError::Status {
                            code: retry_code,
                            stderr: retry_stderr,
                            stdout: retry_stdout,
                        }) => {
                            if should_try_minimal_relative_fallback(&retry_stderr) {
                                // EDG-30: the fallback output is a single
                                // file; a relative import left in it (any
                                // form) would break at runtime, so the
                                // output is validated with the same
                                // `deno info --json` graph the bundler uses
                                // before `deno bundle` (the real Deno
                                // parser, the SAME executable that produced
                                // the original error).
                                let fallback = write_minimal_relative_bundle(
                                    &worker_dir,
                                    &entrypoint,
                                    &output_path,
                                )
                                .and_then(|()| {
                                    validate_fallback_output(executable, &output_path, run)
                                });
                                match fallback {
                                    Ok(()) => {
                                        return bundle_from_output(&output_path)
                                            .map(|bundle| (bundle, false));
                                    }
                                    // A limit keeps its own code (EDG-108).
                                    Err(err) if is_limit_error(&err) => return Err(err),
                                    Err(fallback_err) => {
                                        return Err(IsolationError::new(
                                            "DENO_BUNDLE_FAILED",
                                            format!(
                                                "deno bundle exited with status {retry_code:?}; stderr={}; stdout={}; minimal fallback failed: {}",
                                                retry_stderr.trim(),
                                                retry_stdout.trim(),
                                                fallback_err
                                            ),
                                        ));
                                    }
                                }
                            }
                            return Err(IsolationError::new(
                                "DENO_BUNDLE_FAILED",
                                format!(
                                    "deno bundle exited with status {retry_code:?}; stderr={}; stdout={}",
                                    retry_stderr.trim(),
                                    retry_stdout.trim()
                                ),
                            ));
                        }
                    }
                }
            }
        }

        Err(IsolationError::new(
            "DENO_BUNDLE_UNAVAILABLE",
            format!(
                "failed to spawn deno bundler; tried {}; errors={}",
                candidates.join(", "),
                spawn_errors.join("; ")
            ),
        ))
    }
}

fn validate_bundle_graph(
    executable: &str,
    worker_dir: &Path,
    entrypoint: &Path,
    run: &BundleRun,
) -> Result<(), BundleCommandError> {
    let mut command = Command::new(executable);
    command.arg("info").arg("--json").current_dir(worker_dir);
    if let Some(config_path) = deno_config_path(worker_dir) {
        command.arg("--config").arg(config_path);
    }
    command.arg(entrypoint);

    let output = run_bounded(&mut command, run)?;
    if !output.status.success() {
        return Err(BundleCommandError::Status {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            stdout: output_text(&output.stdout),
        });
    }
    validate_dependency_graph_json(worker_dir, &output.stdout).map_err(|message| {
        BundleCommandError::Status {
            code: output.status.code(),
            stderr: message,
            stdout: output_text(&output.stdout),
        }
    })
}

fn validate_dependency_graph_json(worker_dir: &Path, raw: &[u8]) -> Result<(), String> {
    let graph: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|err| format!("Deno dependency graph JSON is invalid: {err}"))?;
    let modules = graph
        .get("modules")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Deno dependency graph has no modules array".to_string())?;
    // D29: a dependência só de tipo (JSDoc `import(...)`) aparece no grafo do
    // `deno info` mas o `deno bundle` a descarta e o runtime nunca a carrega;
    // módulos só alcançáveis por arestas de tipo não devem falhar aqui.
    let roots: HashSet<String> = graph
        .get("roots")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect();
    let mut code_targets: HashSet<String> = modules
        .iter()
        .filter_map(|module| module.get("dependencies"))
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(|dependency| {
            dependency
                .get("code")
                .and_then(|code| code.get("specifier"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    if let Some(redirects) = graph
        .get("redirects")
        .and_then(serde_json::Value::as_object)
    {
        let redirected: HashSet<String> = redirects
            .iter()
            .filter(|(from, _)| code_targets.contains(from.as_str()))
            .filter_map(|(_, to)| to.as_str().map(str::to_string))
            .collect();
        code_targets.extend(redirected);
    }
    for module in modules {
        let Some(specifier) = module.get("specifier").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !specifier.starts_with("file:") {
            continue;
        }
        if !roots.contains(specifier) && !code_targets.contains(specifier) {
            continue;
        }
        let local = module
            .get("local")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("local module has no filesystem path: {specifier}"))?;
        let local = Path::new(local)
            .canonicalize()
            .map_err(|err| format!("invalid local module {local}: {err}"))?;
        if !local.starts_with(worker_dir) {
            return Err(format!(
                "local module escapes worker_dir: {}",
                local.display()
            ));
        }
    }
    Ok(())
}

pub fn entry_needs_bundle(worker_dir: &Path, entrypoint: &Path) -> Result<bool, IsolationError> {
    let worker_dir = worker_dir.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_WORKER_DIR",
            format!("invalid worker_dir: {err}"),
        )
    })?;
    let entrypoint = entrypoint.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_ENTRYPOINT",
            format!("invalid entrypoint: {err}"),
        )
    })?;
    if !entrypoint.starts_with(&worker_dir) {
        return Err(IsolationError::new(
            "DENO_BUNDLE_ENTRYPOINT_DENIED",
            "entrypoint must stay inside worker_dir",
        ));
    }

    let source = std::fs::read_to_string(&entrypoint).map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_ENTRYPOINT_READ",
            format!("failed to read entrypoint: {err}"),
        )
    })?;
    if source_has_relative_module_specifier(&source) {
        return Ok(true);
    }

    worker_dir_has_extra_source_file(&worker_dir, &entrypoint)
}

fn worker_dir_has_extra_source_file(
    worker_dir: &Path,
    entrypoint: &Path,
) -> Result<bool, IsolationError> {
    let entries = std::fs::read_dir(worker_dir).map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_WORKER_DIR",
            format!("failed to read worker_dir: {err}"),
        )
    })?;
    for entry in entries {
        let path = entry
            .map_err(|err| {
                IsolationError::new(
                    "DENO_BUNDLE_WORKER_DIR",
                    format!("failed to read worker_dir entry: {err}"),
                )
            })?
            .path();
        if !path.is_file() || !is_source_file(&path) {
            continue;
        }
        let path = path.canonicalize().map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_WORKER_DIR",
                format!("invalid worker source file: {err}"),
            )
        })?;
        if path != entrypoint {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_source_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("cjs" | "cts" | "js" | "jsx" | "mjs" | "mts" | "ts" | "tsx")
    )
}

#[derive(Debug, PartialEq, Eq)]
enum JsToken<'a> {
    Punct(u8),
    String(&'a str),
    Word(&'a str),
}

fn source_has_relative_module_specifier(source: &str) -> bool {
    let tokens = js_tokens(source);
    for index in 0..tokens.len() {
        if token_is_word(&tokens[index], "import") {
            if next_string_is_relative(&tokens, index + 1) {
                return true;
            }
            if matches!(tokens.get(index + 1), Some(JsToken::Punct(b'(')))
                && next_string_is_relative(&tokens, index + 2)
            {
                return true;
            }
            if statement_has_relative_from(&tokens, index + 1) {
                return true;
            }
        } else if token_is_word(&tokens[index], "export")
            && statement_has_relative_from(&tokens, index + 1)
        {
            return true;
        }
    }
    false
}

fn statement_has_relative_from(tokens: &[JsToken<'_>], start: usize) -> bool {
    let mut index = start;
    while let Some(token) = tokens.get(index) {
        if matches!(token, JsToken::Punct(b';')) {
            return false;
        }
        if token_is_word(token, "from") && next_string_is_relative(tokens, index + 1) {
            return true;
        }
        index += 1;
    }
    false
}

fn next_string_is_relative(tokens: &[JsToken<'_>], index: usize) -> bool {
    matches!(tokens.get(index), Some(JsToken::String(specifier)) if is_relative_specifier(specifier))
}

fn token_is_word(token: &JsToken<'_>, expected: &str) -> bool {
    matches!(token, JsToken::Word(word) if *word == expected)
}

fn is_relative_specifier(specifier: &str) -> bool {
    specifier.starts_with("./") || specifier.starts_with("../")
}

fn js_tokens(source: &str) -> Vec<JsToken<'_>> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b' ' | b'\n' | b'\r' | b'\t' => index += 1,
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            b'\'' | b'"' => {
                let quote = bytes[index];
                let start = index + 1;
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index = (index + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[index] == quote {
                        break;
                    }
                    index += 1;
                }
                let end = index.min(bytes.len());
                if index < bytes.len() {
                    index += 1;
                }
                tokens.push(JsToken::String(&source[start..end]));
            }
            b'`' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' {
                        index = (index + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[index] == b'`' {
                        index += 1;
                        break;
                    }
                    index += 1;
                }
            }
            byte if is_ident_start(byte) => {
                let start = index;
                index += 1;
                while index < bytes.len() && is_ident_continue(bytes[index]) {
                    index += 1;
                }
                tokens.push(JsToken::Word(&source[start..index]));
            }
            byte => {
                tokens.push(JsToken::Punct(byte));
                index += 1;
            }
        }
    }
    tokens
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident_continue(byte: u8) -> bool {
    is_ident_start(byte) || byte.is_ascii_digit()
}

/// Per-version bundle cache (EDG-20): the directory that holds the cached
/// bundle keys INSIDE the worker version dir, so it stays under the worker's
/// own `--allow-read` and disappears with the version.
pub const BUNDLE_CACHE_DIR: &str = ".edger-bundle-cache";
/// Prefix of the per-version cache keys (`v1-<sha256 hex>`).
pub const BUNDLE_KEY_PREFIX: &str = "v1-";
/// Prefix of the staging dirs inside the cache dir (a build writes there and
/// atomically renames to the final key dir). Both are excluded from the
/// content fingerprint, as is the cache dir itself.
pub const BUNDLE_STAGING_PREFIX: &str = ".tmp-";
/// Bumping this constant invalidates every cached bundle (it is part of the
/// key) whenever the bundler argument set changes.
const BUNDLE_ARGS_VERSION: &str = "v1";
/// Prefix of the legacy per-process bundle tempdirs (also excluded from the
/// fingerprint).
const LEGACY_BUNDLE_TMP_PREFIX: &str = ".edger-bundle-";
/// Prefix of the legacy bridge scripts written into the worker dir by the
/// v1 bridge (excluded from the fingerprint).
const BRIDGE_SCRIPT_PREFIX: &str = ".edger-bridge-";

/// Process-wide bundle-cache outcomes for `/metrics`
/// (`edger_worker_bundle_total{outcome=...}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BundleCacheStats {
    /// Spawns that reused an existing bundle (from the cache dir or from a
    /// single-flight build another spawn was waiting on): `deno bundle` did
    /// not run for them.
    pub hit_total: u64,
    /// Spawns that ran `deno bundle` and published the result to the cache.
    pub miss_total: u64,
    /// Bundle builds that failed (a failed build is never cached).
    pub error_total: u64,
    /// Spawns that ran `deno bundle` and got a bundle that was NEVER cached:
    /// the legacy per-process fallback (worker dir not writable) or a minimal
    /// relative-module fallback after a real-bundler failure (EDG-30).
    pub uncached_total: u64,
}

#[derive(Debug, Default)]
struct BundleCacheCounters {
    hit: AtomicU64,
    miss: AtomicU64,
    error: AtomicU64,
    uncached: AtomicU64,
}

static BUNDLE_CACHE_COUNTERS: BundleCacheCounters = BundleCacheCounters {
    hit: AtomicU64::new(0),
    miss: AtomicU64::new(0),
    error: AtomicU64::new(0),
    uncached: AtomicU64::new(0),
};

impl BundleCacheCounters {
    fn stats(&self) -> BundleCacheStats {
        BundleCacheStats {
            hit_total: self.hit.load(Ordering::Acquire),
            miss_total: self.miss.load(Ordering::Acquire),
            error_total: self.error.load(Ordering::Acquire),
            uncached_total: self.uncached.load(Ordering::Acquire),
        }
    }

    fn record(&self, outcome: BundleOutcome) {
        let counter = match outcome {
            BundleOutcome::Hit => &self.hit,
            BundleOutcome::Miss => &self.miss,
            BundleOutcome::Error => &self.error,
            BundleOutcome::Uncached => &self.uncached,
        };
        counter.fetch_add(1, Ordering::AcqRel);
    }
}

/// Snapshot of the process-wide bundle-cache counters.
pub fn bundle_cache_stats() -> BundleCacheStats {
    BUNDLE_CACHE_COUNTERS.stats()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BundleOutcome {
    Hit,
    Miss,
    Error,
    Uncached,
}

pub(crate) fn record_bundle_outcome(outcome: BundleOutcome) {
    BUNDLE_CACHE_COUNTERS.record(outcome);
}

fn is_bundle_excluded_name(name: &str) -> bool {
    name == BUNDLE_CACHE_DIR
        || name.starts_with(LEGACY_BUNDLE_TMP_PREFIX)
        || name.starts_with(BRIDGE_SCRIPT_PREFIX)
        // The variables of the version (EDG-60), which no bundle has.
        || name.starts_with(".edger-env")
}

/// SHA-256 hex of every file under `worker_dir` (relative path + size +
/// mtime), sorted by path. The bundle cache dir itself, the legacy
/// `.edger-bundle-*` tempdirs and the `.edger-bridge-*` scripts are excluded
/// (edger-owned artifacts must never invalidate the key). Editing a file in
/// place changes size or mtime and therefore the key (dev dirs and the
/// WebIDE edit files in place).
pub fn fingerprint_worker_dir(worker_dir: &Path) -> Result<String, IsolationError> {
    let root = worker_dir.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FINGERPRINT",
            format!("invalid worker_dir: {err}"),
        )
    })?;
    let mut files: Vec<(String, u64, i64, i32)> = Vec::new();
    collect_fingerprint_files(&root, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for (rel, size, secs, nanos) in &files {
        hasher.update(rel.as_bytes());
        hasher.update(b"|");
        hasher.update(size.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(secs.to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(nanos.to_string().as_bytes());
        hasher.update(b"\n");
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// It does not call itself for each level: a tree can be as deep as a path.
fn collect_fingerprint_files(
    root: &Path,
    out: &mut Vec<(String, u64, i64, i32)>,
) -> Result<(), IsolationError> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_FINGERPRINT",
                format!("failed to read {}: {err}", dir.display()),
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                IsolationError::new(
                    "DENO_BUNDLE_FINGERPRINT",
                    format!("failed to read dir entry: {err}"),
                )
            })?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_bundle_excluded_name(&name) {
                continue; // cache dir, legacy bundle tempdirs and bridge scripts:
                          // edger-owned artifacts never count into the key
            }
            let link_meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(_) => continue, // vanished mid-walk: skip, the next walk re-keys
            };
            let is_dir = link_meta.file_type().is_dir();
            if is_dir {
                // Symlinked dirs are not followed: the bundler resolves them at
                // bundle time and their targets are already covered by the
                // (file:) graph validation.
                pending.push(entry.path());
                continue;
            }
            // Files (including symlinks to files): metadata follows the target.
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok());
            let (secs, nanos) = mtime.map_or((0, 0), |age| {
                (age.as_secs() as i64, age.subsec_nanos() as i32)
            });
            let rel = entry
                .path()
                .strip_prefix(root)
                .map(|rel| rel.to_string_lossy().into_owned())
                .unwrap_or_else(|_| name.into_owned());
            out.push((rel, meta.len(), secs, nanos));
        }
    }
    Ok(())
}

/// The per-version bundle cache key: content fingerprint of the worker dir
/// plus the deno executable version and the bundler argument set, so the
/// key changes whenever anything that affects the bundle output changes.
pub fn worker_bundle_key(worker_dir: &Path, deno_version: &str) -> Result<String, IsolationError> {
    let worker_dir = worker_dir.canonicalize().map_err(|err| {
        IsolationError::new("DENO_BUNDLE_KEY", format!("invalid worker_dir: {err}"))
    })?;
    let fingerprint = fingerprint_worker_dir(&worker_dir)?;
    let mut hasher = Sha256::new();
    hasher.update(worker_dir.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(deno_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(BUNDLE_ARGS_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(fingerprint.as_bytes());
    Ok(format!("{BUNDLE_KEY_PREFIX}{:x}", hasher.finalize()))
}

static DENO_VERSION_MEMO: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// `deno --version` of the first candidate that spawns, computed once per
/// process lifetime and memoized per executable. A candidate that cannot be
/// spawned is memoized as `unknown` (its absence does not change within the
/// process lifetime); one stopped by a limit is not (EDG-108), and answers
/// `unknown` for this call only.
pub fn deno_version_for_candidates(candidates: &[String]) -> String {
    let run = BundleRun::new(
        Path::new("deno"),
        BundleLimits::from_env(),
        BundleCancel::default(),
    );
    probe_deno_version(candidates, &run).unwrap_or_else(|_| UNKNOWN_DENO_VERSION.to_string())
}

const UNKNOWN_DENO_VERSION: &str = "unknown";

/// The memo is not locked while the probe runs: a Deno that hangs must not
/// hold the workers that use another one.
fn probe_deno_version(candidates: &[String], run: &BundleRun) -> Result<String, IsolationError> {
    let memo = DENO_VERSION_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    for candidate in candidates {
        let known = memo
            .lock()
            .expect("deno version memo lock")
            .get(candidate)
            .cloned();
        let version = match known {
            Some(version) => version,
            None => {
                let mut command = Command::new(candidate);
                command.arg("--version");
                let version = match run_bounded(&mut command, &run.version_probe()) {
                    Ok(output) if output.status.success() => {
                        String::from_utf8_lossy(&output.stdout).trim().to_string()
                    }
                    Err(RunError::Limit(err)) => return Err(err),
                    _ => UNKNOWN_DENO_VERSION.to_string(),
                };
                memo.lock()
                    .expect("deno version memo lock")
                    .insert(candidate.clone(), version.clone());
                version
            }
        };
        // A memoized `unknown` means this executable could not be probed:
        // keep trying the next candidate (the bundler skips unspawnable
        // candidates the same way).
        if version != UNKNOWN_DENO_VERSION {
            return Ok(version);
        }
    }
    Ok(UNKNOWN_DENO_VERSION.to_string())
}

/// A resolved worker entry for a multiproc spawn. `dir` is `Some` when the
/// bundle is a PER-PROCESS file that must be kept alive for the process
/// lifetime: the legacy fallback (worker dir not writable) or a minimal
/// relative-module fallback bundle (EDG-30: the real `deno bundle` failed and
/// nothing was cached). `None` when the bundle was read from or published to
/// the per-version cache dir.
#[derive(Debug)]
pub struct BundleEntry {
    pub bundle: ModuleBundle,
    pub dir: Option<TempDir>,
}

/// The single-flight build result shared with the waiters (EDG-30). `inline`
/// is `Some` only for a minimal relative-module fallback bundle, which is
/// never published to the per-version cache: every waiter materializes its
/// own copy in its own per-process tempdir and never reads the builder's
/// temp file.
#[derive(Clone, Debug)]
struct BundleJobResult {
    bundle: ModuleBundle,
    inline: Option<(String, Vec<u8>)>,
}

#[derive(Clone, Debug)]
enum BundleJobState {
    Building,
    Finished(Result<BundleJobResult, IsolationError>),
}

/// One in-flight bundle build. Concurrent spawns of the same key subscribe
/// here instead of bundling again.
struct BundleJob {
    outcome: watch::Sender<BundleJobState>,
}

impl BundleJob {
    fn new() -> Self {
        let (outcome, _rx) = watch::channel(BundleJobState::Building);
        Self { outcome }
    }

    fn finish(&self, result: Result<BundleJobResult, IsolationError>) {
        let _ = self.outcome.send(BundleJobState::Finished(result));
    }
}

static BUNDLE_JOBS: OnceLock<Mutex<HashMap<String, Arc<BundleJob>>>> = OnceLock::new();

fn register_bundle_job(key: &str) -> (Arc<BundleJob>, bool) {
    let jobs = BUNDLE_JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut jobs = jobs.lock().expect("bundle job registry lock");
    match jobs.get(key) {
        Some(job) => (Arc::clone(job), false),
        None => {
            let job = Arc::new(BundleJob::new());
            jobs.insert(key.to_string(), Arc::clone(&job));
            (job, true)
        }
    }
}

fn remove_bundle_job(key: &str, job: &Arc<BundleJob>) {
    let jobs = BUNDLE_JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut jobs = jobs.lock().expect("bundle job registry lock");
    if jobs
        .get(key)
        .is_some_and(|existing| Arc::ptr_eq(existing, job))
    {
        jobs.remove(key);
    }
}

/// The builder's side of a job: whatever happens to the build (an error, a
/// panic, the runtime going away), the waiters get an answer and the key is
/// free again, so the next spawn retries.
struct BuilderJob {
    key: String,
    job: Arc<BundleJob>,
    finished: bool,
}

impl BuilderJob {
    fn finish(mut self, result: Result<BundleJobResult, IsolationError>) {
        self.job.finish(result);
        self.finished = true;
    }
}

impl Drop for BuilderJob {
    fn drop(&mut self) {
        if !self.finished {
            self.job.finish(Err(IsolationError::new(
                "DENO_BUNDLE_WAIT_LOST",
                "bundle builder went away without a result",
            )));
        }
        remove_bundle_job(&self.key, &self.job);
    }
}

async fn wait_for_bundle_job(
    job: &BundleJob,
    timeout: Duration,
) -> Result<BundleJobResult, IsolationError> {
    let mut rx = job.outcome.subscribe();
    let finished = tokio::time::timeout(timeout, async {
        loop {
            match rx.borrow_and_update().clone() {
                BundleJobState::Finished(result) => return result,
                BundleJobState::Building => {}
            }
            if rx.changed().await.is_err() {
                return Err(IsolationError::new(
                    "DENO_BUNDLE_WAIT_LOST",
                    "bundle builder went away without a result",
                ));
            }
        }
    })
    .await;
    match finished {
        Ok(result) => result,
        Err(_) => Err(IsolationError::new(
            "DENO_BUNDLE_WAIT_TIMEOUT",
            "timed out waiting for the in-flight bundle build",
        )),
    }
}

/// The cache root of a version, open. Everything that EdgeR does in the cache
/// goes through the descriptor, so a link put at the path later is not followed.
/// Two things go by the path, because another process opens it: what
/// `deno bundle` writes and what the process of the app runs. `is_in_place` is
/// looked at just before each of them; a swap after that look is not seen.
struct CacheRoot {
    path: PathBuf,
    fd: OwnedFd,
}

impl CacheRoot {
    /// Whether the path is still this directory, and not a link or another one.
    fn is_in_place(&self) -> bool {
        match (rustix::fs::lstat(&self.path), rustix::fs::fstat(&self.fd)) {
            (Ok(path), Ok(fd)) => (path.st_dev, path.st_ino) == (fd.st_dev, fd.st_ino),
            _ => false,
        }
    }

    /// The path of the bundle of `key`: a regular file, never behind a link.
    fn bundle(&self, key: &str, entrypoint: &Path) -> Option<String> {
        let file_name = bundle_file_name(entrypoint);
        let key_fd =
            version_dir::open_subdir(&self.fd, key.as_ref(), version_dir::SEARCH_DIR).ok()?;
        let kind = version_dir::entry_kind(&key_fd, file_name.as_ref()).ok()?;
        if kind != Some(FileType::RegularFile) || !self.is_in_place() {
            return None;
        }
        let path = self.path.join(key).join(file_name);
        Some(path.to_string_lossy().into_owned())
    }

    /// The error of an operation in the cache: a cache that left its place is
    /// not a failure of the bundle.
    fn error(&self, code: &str, what: &str, err: std::io::Error) -> IsolationError {
        if self.is_in_place() {
            IsolationError::new(code, format!("{what}: {err}"))
        } else {
            root_lost_error(what)
        }
    }
}

/// A directory of the cache in which one bundle is made. What is still there
/// goes with it; after `publish` there is nothing.
struct Staging<'a> {
    root: &'a CacheRoot,
    name: String,
    fd: OwnedFd,
}

impl<'a> Staging<'a> {
    fn create(root: &'a CacheRoot) -> Result<Self, IsolationError> {
        version_dir::reached(version_dir::Point::CacheStagingOpened);
        // Never from the PID: two instances that share the volume have the same.
        let name = format!("{BUNDLE_STAGING_PREFIX}{}", uuid::Uuid::new_v4());
        match version_dir::create_subdir(&root.fd, name.as_ref(), 0o700) {
            Ok(fd) => Ok(Self { root, name, fd }),
            Err(err) => {
                let what = "failed to create bundle staging dir";
                Err(root.error("DENO_BUNDLE_STAGING", what, err))
            }
        }
    }

    fn publish(&self, key: &str) -> std::io::Result<()> {
        let root = &self.root.fd;
        version_dir::rename_entry(root, self.name.as_ref(), root, key.as_ref())
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        version_dir::reached(version_dir::Point::CacheCleanupSeen);
        let _ = version_dir::remove_entry(&self.root.fd, self.name.as_ref());
        if !self.root.is_in_place() {
            // `deno bundle` wrote by the path, in the cache that was made there.
            if let Ok(other) = version_dir::open_canonical_dir(&self.root.path) {
                let _ = version_dir::remove_entry(&other, self.name.as_ref());
            }
        }
    }
}

/// Error code for "the cache root stopped being the real worker dir while
/// building": the caller takes the per-process fallback (counted
/// `uncached`) instead of failing the spawn.
const BUNDLE_ROOT_LOST_CODE: &str = "DENO_BUNDLE_ROOT_LOST";

/// The once-per-worker-dir `warn` reason when the cache root is lost mid-
/// build and the per-process fallback is taken.
const ROOT_LOST_FALLBACK_REASON: &str =
    "the bundle cache dir stopped being a real directory while building; the per-process bundle is used instead";

fn root_lost_error(stage: &str) -> IsolationError {
    IsolationError::new(
        BUNDLE_ROOT_LOST_CODE,
        format!(
            "the bundle cache dir is no longer the real worker dir (observed {stage}); the per-process bundle is used instead"
        ),
    )
}

/// The bundle of `key`, when it was already published.
fn cache_hit(root: &CacheRoot, key: &str, entrypoint: &Path) -> Option<String> {
    version_dir::reached(version_dir::Point::CacheHitOpened);
    root.bundle(key, entrypoint)
}

/// Bundle and publish into the opened cache root (EDG-20/EDG-30).
///
/// A bundle produced by the minimal relative-module fallback (the real
/// `deno bundle` failed on a registry error, EDG-30) is NEVER published:
/// it comes back as `BundleBuildStep::Inline` (file name + bytes) so every
/// consumer keeps its own per-process copy, the cache stays entry-less and
/// the next spawn retries the real `deno bundle`. A failed bundle is never
/// cached either.
fn build_and_publish(
    bundler: &DenoCliBundler,
    worker_dir: &Path,
    entrypoint: &Path,
    key: &str,
    root: &CacheRoot,
    run: &BundleRun,
) -> Result<BundleBuildStep, IsolationError> {
    let staging = Staging::create(root)?;
    if !root.is_in_place() {
        return Err(root_lost_error("before the bundle"));
    }
    let staging_path = root.path.join(&staging.name);
    let (_, cacheable) =
        bundler.bundle_entrypoint_origin(worker_dir, entrypoint, &staging_path, run)?;
    if !cacheable {
        let file_name = bundle_file_name(entrypoint);
        let mut bytes = Vec::new();
        version_dir::open_file(&staging.fd, file_name.as_ref())
            .map_err(version_dir::DirError::into_io)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .map_err(|err| {
                let what = "failed to read the fallback bundle from the staging dir";
                root.error("DENO_BUNDLE_FALLBACK", what, err)
            })?;
        return Ok(BundleBuildStep::Inline { file_name, bytes });
    }
    version_dir::reached(version_dir::Point::CacheRenameReady);
    if let Err(mut err) = staging.publish(key) {
        // Published meanwhile, by another instance: that one serves.
        if let Some(path) = cache_hit(root, key, entrypoint) {
            return Ok(BundleBuildStep::Published(ModuleBundle {
                path,
                format: BundleFormat::JavaScript,
            }));
        }
        // What a cut publication left under the key goes, never a link.
        let kind = version_dir::entry_kind(&root.fd, key.as_ref());
        let cleared = matches!(kind, Ok(Some(FileType::Directory)))
            && version_dir::remove_entry(&root.fd, key.as_ref()).is_ok();
        let published = cleared
            && match staging.publish(key) {
                Ok(()) => true,
                Err(second) => {
                    err = second;
                    false
                }
            };
        if !published {
            let what = "failed to publish the bundle cache";
            return Err(root.error("DENO_BUNDLE_PUBLISH", what, err));
        }
    }
    published_bundle(root, entrypoint, key).map(BundleBuildStep::Published)
}

/// The build step of the per-version cache (EDG-20/EDG-30).
#[derive(Debug)]
enum BundleBuildStep {
    /// The real `deno bundle` output, renamed into the cache key dir.
    Published(ModuleBundle),
    /// A minimal relative-module fallback bundle (EDG-30): NEVER published —
    /// the file name and the bytes are returned so every consumer keeps its
    /// own per-process copy and the next spawn retries the real `deno
    /// bundle`.
    Inline { file_name: String, bytes: Vec<u8> },
}

/// The build task result of `resolve_bundle_entry` (EDG-20/EDG-30). `dir`
/// keeps a per-process copy of an inline fallback bundle alive; `inline`
/// carries that bundle's bytes for the single-flight waiters.
#[derive(Debug)]
struct BuiltBundle {
    bundle: ModuleBundle,
    dir: Option<TempDir>,
    inline: Option<(String, Vec<u8>)>,
    rebuilt: bool,
    elapsed_ms: u64,
}

/// The bundle that was just published; the older keys of the version go.
fn published_bundle(
    root: &CacheRoot,
    entrypoint: &Path,
    key: &str,
) -> Result<ModuleBundle, IsolationError> {
    version_dir::reached(version_dir::Point::CachePublished);
    let Some(path) = root.bundle(key, entrypoint) else {
        return Err(root_lost_error("after the publish rename"));
    };
    prune_old_bundle_keys(root, key);
    Ok(ModuleBundle {
        path,
        format: BundleFormat::JavaScript,
    })
}

/// Remove the older keys of this version (a version keeps only its current
/// key) through the opened cache root. Staging dirs are left for their
/// builders. Only real directories whose name matches the key format are
/// removed — never through a link.
fn prune_old_bundle_keys(root: &CacheRoot, keep: &str) {
    version_dir::reached(version_dir::Point::CachePruneSeen);
    for name in version_dir::names(&root.fd).unwrap_or_default() {
        let is_old = name != keep && name.to_str().is_some_and(is_bundle_key_name);
        let kind = is_old.then(|| version_dir::entry_kind(&root.fd, &name));
        if matches!(kind, Some(Ok(Some(FileType::Directory)))) {
            let _ = version_dir::remove_entry(&root.fd, &name);
        }
    }
}

/// True when `name` is a per-version cache key (`v1-` + sha256 hex).
fn is_bundle_key_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix(BUNDLE_KEY_PREFIX) else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

static CACHE_DISABLED_WARNED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// One `warn` per worker dir explaining why the per-version bundle cache is
/// disabled for it (the per-process bundle behavior is kept instead).
fn warn_bundle_cache_disabled(worker_dir: &Path, reason: &str) {
    let warned = CACHE_DISABLED_WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut warned = warned.lock().expect("bundle cache warn lock");
    if warned.insert(worker_dir.to_path_buf()) {
        tracing::warn!(
            worker_dir = %worker_dir.display(),
            reason,
            "edger: the per-version bundle cache is disabled for this worker (per-process bundle behavior kept)"
        );
    }
}

fn create_bundle_tempdir(
    worker_dir: &Path,
    fallback_dir: &Path,
) -> Result<TempDir, IsolationError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(LEGACY_BUNDLE_TMP_PREFIX);
    builder
        .tempdir_in(worker_dir)
        .or_else(|_| {
            let mut fallback = tempfile::Builder::new();
            fallback.prefix("edger-bundle-");
            fallback.tempdir_in(fallback_dir)
        })
        .map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_TMP",
                format!("failed to create bundle tempdir: {err}"),
            )
        })
}

/// Materialize an inline (never-cached, EDG-30) fallback bundle into a
/// per-process tempdir (inside `worker_dir` first, then the caller's
/// `fallback_dir`): the copy lives only as long as the calling spawn's
/// `BundleEntry::dir` keeps the tempdir alive.
fn materialize_fallback_bundle_sync(
    worker_dir: &Path,
    fallback_dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> Result<(ModuleBundle, TempDir), IsolationError> {
    let dir = create_bundle_tempdir(worker_dir, fallback_dir)?;
    let path = dir.path().join(file_name);
    std::fs::write(&path, bytes).map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK",
            format!("failed to write the per-process fallback bundle: {err}"),
        )
    })?;
    let canonical = path.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK",
            format!("invalid fallback bundle path: {err}"),
        )
    })?;
    Ok((
        ModuleBundle {
            path: canonical.to_string_lossy().into_owned(),
            format: BundleFormat::JavaScript,
        },
        dir,
    ))
}

/// `materialize_fallback_bundle_sync`, off the runtime.
async fn materialize_fallback_bundle(
    worker_dir: &Path,
    fallback_dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> Result<(ModuleBundle, TempDir), IsolationError> {
    let worker_dir = worker_dir.to_path_buf();
    let fallback_dir = fallback_dir.to_path_buf();
    let file_name = file_name.to_string();
    let bytes = bytes.to_vec();
    let result = tokio::task::spawn_blocking(move || {
        materialize_fallback_bundle_sync(&worker_dir, &fallback_dir, &file_name, &bytes)
    })
    .await
    .map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_BLOCKING",
            format!("bundle fallback materialization failed: {err}"),
        )
    })?;
    result
}

/// `<worker>/.edger-bundle-cache` before the cache is used (EDG-20). A link, or
/// anything but a directory, is never followed or changed; a missing one is
/// created in the opened worker directory.
enum CacheRootProbe {
    Usable(CacheRoot),
    /// Missing, and it cannot be created or opened (a worker directory without
    /// write access).
    Uncreatable,
    /// A link, or not a directory: it is never touched.
    Ineligible,
}

impl CacheRootProbe {
    /// Why the bundle is made for one process, in the `warn`.
    fn reason(&self) -> &'static str {
        match self {
            Self::Ineligible => "the .edger-bundle-cache path is a symlink or not a directory; it is never followed",
            _ => "the .edger-bundle-cache path cannot be created (the worker dir is probably not writable)",
        }
    }
}

/// The canonical worker directory and what it has as cache root.
fn probe_cache_root(worker_dir: &Path) -> Result<(PathBuf, CacheRootProbe), IsolationError> {
    use version_dir::DirError;
    let worker_dir = worker_dir.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_CACHE_DIR",
            format!("cannot canonicalize the worker dir: {err}"),
        )
    })?;
    let Ok(worker_fd) = version_dir::open_canonical_dir(&worker_dir) else {
        return Ok((worker_dir, CacheRootProbe::Uncreatable));
    };
    version_dir::reached(version_dir::Point::CacheRootOpened);
    let name = BUNDLE_CACHE_DIR.as_ref();
    let opened = match version_dir::create_subdir(&worker_fd, name, 0o777) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            version_dir::open_subdir(&worker_fd, name, version_dir::READ_DIR)
        }
        created => created.map_err(DirError::Io),
    };
    let probe = match opened {
        Ok(fd) => CacheRootProbe::Usable(CacheRoot {
            path: worker_dir.join(BUNDLE_CACHE_DIR),
            fd,
        }),
        Err(DirError::Link) => CacheRootProbe::Ineligible,
        Err(DirError::Io(err)) if err.kind() == std::io::ErrorKind::NotADirectory => {
            CacheRootProbe::Ineligible
        }
        Err(DirError::Io(_)) => CacheRootProbe::Uncreatable,
    };
    Ok((worker_dir, probe))
}

impl DenoCliBundler {
    /// Resolve the worker entry for a multiproc spawn through the per-version
    /// bundle cache (EDG-20). Everything that touches the filesystem or the
    /// bundler runs in `tokio::task::spawn_blocking` (no `std::process` on an
    /// async runtime thread); only the single-flight wait (when another spawn
    /// is already building this key) is awaited, bounded by `timeout` (the
    /// worker's spawn timeout, as for every other spawn phase). A hit reuses
    /// the published bundle; a miss builds and publishes atomically; a failed
    /// build is never cached and surfaces the same error as before. When the
    /// cache root is not usable — the worker dir is not writable, or
    /// `.edger-bundle-cache` is a symlink / non-directory (never followed) —
    /// the legacy per-process tempdir behavior is kept (logged once at `warn`
    /// per worker dir).
    ///
    /// Only what runs the bundler waits for the process-wide turn (EDG-108),
    /// for at most `timeout`: a cache hit never does.
    pub async fn resolve_bundle_entry(
        &self,
        worker_dir: &Path,
        entrypoint: &Path,
        fallback_dir: &Path,
        timeout: Duration,
    ) -> Result<BundleEntry, IsolationError> {
        let worker_dir = worker_dir.to_path_buf();
        let entrypoint = entrypoint.to_path_buf();
        let fallback_dir = fallback_dir.to_path_buf();

        // 1. Fingerprint + key, off the runtime (the `deno --version`
        // probe of the first call is a process spawn).
        let key_bundler = self.clone();
        let key_worker_dir = worker_dir.clone();
        let cancel = BundleCancel::default();
        let _cancel_probe = cancel.on_drop();
        let key_run = BundleRun::new(&worker_dir, self.limits(), cancel);
        let key = tokio::task::spawn_blocking(move || {
            let candidates = key_bundler.executable_candidates();
            let deno_version = probe_deno_version(&candidates, &key_run)?;
            worker_bundle_key(&key_worker_dir, &deno_version)
        })
        .await
        .map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_BLOCKING",
                format!("bundle key computation failed: {err}"),
            )
        })??;

        // 2. Probe the cache root, off the runtime: the canonical worker
        // directory opened, and `.edger-bundle-cache` created or opened
        // through it without following a link. A symlinked or non-directory
        // cache root is never followed: the per-process fallback is used.
        let probe_worker_dir = worker_dir.clone();
        let (canonical_worker_dir, probe) =
            tokio::task::spawn_blocking(move || probe_cache_root(&probe_worker_dir))
                .await
                .map_err(|err| {
                    IsolationError::new(
                        "DENO_BUNDLE_BLOCKING",
                        format!("bundle cache root probe failed: {err}"),
                    )
                })??;
        let root = match probe {
            CacheRootProbe::Usable(root) => root,
            unusable => {
                return self
                    .fallback_bundle(
                        &key,
                        &canonical_worker_dir,
                        &entrypoint,
                        &fallback_dir,
                        unusable.reason(),
                        timeout,
                    )
                    .await;
            }
        };

        // 3. Already published? (the hot path after the first process of
        // the version). A reusable entry must be a regular file inside the
        // opened cache root — never a symlink, never outside.
        if let Some(path) = cache_hit(&root, &key, &entrypoint) {
            record_bundle_outcome(BundleOutcome::Hit);
            return Ok(BundleEntry {
                bundle: ModuleBundle {
                    path,
                    format: BundleFormat::JavaScript,
                },
                dir: None,
            });
        }

        // 4. Single flight: one build per key, the others wait (bounded by
        // the worker's spawn timeout).
        let (job, is_builder) = register_bundle_job(&key);
        if !is_builder {
            let (bundle, dir) = match wait_for_bundle_job(&job, timeout).await {
                Ok(result) => match result.inline {
                    // The builder's bundle was a minimal relative-module
                    // fallback, never cached (EDG-30): materialize THIS
                    // spawn's own per-process copy (never read the builder's
                    // temp file).
                    Some((file_name, bytes)) => {
                        let (bundle, dir) = materialize_fallback_bundle(
                            &canonical_worker_dir,
                            &fallback_dir,
                            &file_name,
                            &bytes,
                        )
                        .await?;
                        (bundle, Some(dir))
                    }
                    None => (result.bundle, None),
                },
                // The builder found the cache root replaced while building:
                // take the same per-process fallback (counted `uncached`)
                // instead of failing the spawn.
                Err(err) if err.code == BUNDLE_ROOT_LOST_CODE => {
                    return self
                        .fallback_bundle(
                            &key,
                            &canonical_worker_dir,
                            &entrypoint,
                            &fallback_dir,
                            ROOT_LOST_FALLBACK_REASON,
                            timeout,
                        )
                        .await;
                }
                Err(err) => return Err(err),
            };
            record_bundle_outcome(BundleOutcome::Hit);
            return Ok(BundleEntry { bundle, dir });
        }

        // 5. The build, in a task of its own: the bundle is shared with the
        // waiters and the next spawns, so the cancellation of the request that
        // started it does not stop it. The limits bound it.
        let builder = BuilderJob {
            key: key.clone(),
            job,
            finished: false,
        };
        let build = tokio::spawn(self.clone().build_bundle_entry(
            builder,
            canonical_worker_dir.clone(),
            entrypoint.clone(),
            root,
            fallback_dir.clone(),
            timeout,
        ));
        match build.await {
            // The cache root stopped being the real directory while building:
            // nothing was published through it. Take the per-process fallback
            // (a waiter takes the same path), counted `uncached`, so the
            // spawn still succeeds.
            Ok(Err(err)) if err.code == BUNDLE_ROOT_LOST_CODE => {
                self.fallback_bundle(
                    &key,
                    &canonical_worker_dir,
                    &entrypoint,
                    &fallback_dir,
                    ROOT_LOST_FALLBACK_REASON,
                    timeout,
                )
                .await
            }
            Ok(result) => result,
            Err(join_err) => Err(IsolationError::new(
                "DENO_BUNDLE_BLOCKING",
                format!("bundle build task failed: {join_err}"),
            )),
        }
    }

    /// The single-flight build of `resolve_bundle_entry`: waits for the turn,
    /// bundles, publishes and answers the job.
    #[allow(clippy::too_many_arguments)]
    async fn build_bundle_entry(
        self,
        builder: BuilderJob,
        worker_dir: PathBuf,
        entrypoint: PathBuf,
        root: CacheRoot,
        fallback_dir: PathBuf,
        timeout: Duration,
    ) -> Result<BundleEntry, IsolationError> {
        // This task is dropped before its end only when the runtime goes away.
        let cancel = BundleCancel::default();
        let _cancel_build = cancel.on_drop();
        let run = BundleRun::new(&worker_dir, self.limits(), cancel).with_key(builder.key.clone());
        let turn = match take_turn(&run, timeout).await {
            Ok(turn) => turn,
            Err(err) => {
                record_bundle_outcome(BundleOutcome::Error);
                builder.finish(Err(err.clone()));
                return Err(err);
            }
        };
        let key = builder.key.clone();
        let build_key = key.clone();
        let build_worker_dir = worker_dir.clone();
        let build = tokio::task::spawn_blocking(move || -> Result<BuiltBundle, IsolationError> {
            let _turn: BundleTurn = turn;
            let run = run.start();
            let started = Instant::now();
            // Re-check: the entry may have been published between the
            // step-3 lookup and this point (leftover from a previous
            // process). Same validation: regular file inside the
            // opened cache root, never a symlink.
            if let Some(path) = cache_hit(&root, &build_key, &entrypoint) {
                return Ok(BuiltBundle {
                    bundle: ModuleBundle {
                        path,
                        format: BundleFormat::JavaScript,
                    },
                    dir: None,
                    inline: None,
                    rebuilt: false,
                    elapsed_ms: 0,
                });
            }
            let step = build_and_publish(
                &self,
                &build_worker_dir,
                &entrypoint,
                &build_key,
                &root,
                &run,
            )?;
            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            match step {
                BundleBuildStep::Published(bundle) => Ok(BuiltBundle {
                    bundle,
                    dir: None,
                    inline: None,
                    rebuilt: true,
                    elapsed_ms,
                }),
                // EDG-30: the real `deno bundle` failed (registry) and
                // the minimal relative-module fallback produced the
                // file: it is never published. The builder keeps its own
                // per-process copy (this task is synchronous) and the
                // bytes go to the single-flight job so every waiter
                // materializes its own copy too.
                BundleBuildStep::Inline { file_name, bytes } => {
                    let inline = Some((file_name.clone(), bytes.clone()));
                    let (bundle, dir) = materialize_fallback_bundle_sync(
                        &build_worker_dir,
                        &fallback_dir,
                        &file_name,
                        &bytes,
                    )?;
                    Ok(BuiltBundle {
                        bundle,
                        dir: Some(dir),
                        inline,
                        rebuilt: true,
                        elapsed_ms,
                    })
                }
            }
        })
        .await;
        let build = match build {
            Ok(inner) => inner,
            // The blocking task panicked or the runtime was torn down: the
            // build produced nothing.
            Err(join_err) => Err(IsolationError::new(
                "DENO_BUNDLE_BLOCKING",
                format!("bundle build task failed: {join_err}"),
            )),
        };
        let built = match build {
            Ok(built) => built,
            Err(err) => {
                // A lost cache root is not a failure yet: the per-process
                // fallback comes next and counts its own outcome.
                if err.code != BUNDLE_ROOT_LOST_CODE {
                    record_bundle_outcome(BundleOutcome::Error);
                }
                builder.finish(Err(err.clone()));
                return Err(err);
            }
        };
        let BuiltBundle {
            bundle,
            dir,
            inline,
            rebuilt,
            elapsed_ms,
        } = built;
        let shared = BundleJobResult {
            bundle: bundle.clone(),
            inline: inline.clone(),
        };
        if rebuilt {
            if inline.is_some() {
                // EDG-30: the real `deno bundle` failed and the minimal
                // relative-module fallback produced the bundle: nothing was
                // published, the next spawn retries the real bundler.
                // Counted `uncached` like every per-process bundle.
                record_bundle_outcome(BundleOutcome::Uncached);
                tracing::info!(
                    worker_dir = %worker_dir
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    key = %key.chars().take(16).collect::<String>(),
                    duration_ms = elapsed_ms,
                    "edger: bundle built with the minimal relative-module fallback after the real `deno bundle` failed; not cached, the next spawn retries"
                );
            } else {
                record_bundle_outcome(BundleOutcome::Miss);
                tracing::info!(
                    worker_dir = %worker_dir
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    key = %key.chars().take(16).collect::<String>(),
                    duration_ms = elapsed_ms,
                    "edger: bundle cache miss: built the worker bundle"
                );
            }
        } else {
            record_bundle_outcome(BundleOutcome::Hit);
        }
        builder.finish(Ok(shared));
        Ok(BundleEntry { bundle, dir })
    }

    /// The legacy per-process fallback bundle (EDG-20): today's behavior,
    /// off the runtime. Used when the cache root is not usable (not
    /// writable, or a symlink / non-directory that is never followed).
    /// Single-flight is NOT applied: the bundle file lives in a per-process
    /// tempdir that no other spawn may read. Counted as `uncached`.
    async fn fallback_bundle(
        &self,
        key: &str,
        worker_dir: &Path,
        entrypoint: &Path,
        fallback_dir: &Path,
        warn_reason: &str,
        timeout: Duration,
    ) -> Result<BundleEntry, IsolationError> {
        warn_bundle_cache_disabled(worker_dir, warn_reason);
        // Nobody else can use this bundle: a cancelled request stops it.
        let cancel = BundleCancel::default();
        let _cancel_build = cancel.on_drop();
        let run = BundleRun::new(worker_dir, self.limits(), cancel).with_key(key.to_string());
        let turn = take_turn(&run, timeout)
            .await
            .inspect_err(|_err| record_bundle_outcome(BundleOutcome::Error))?;
        let fb_bundler = self.clone();
        let fb_worker_dir = worker_dir.to_path_buf();
        let fb_entrypoint = entrypoint.to_path_buf();
        let fb_fallback_dir = fallback_dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            let _turn: BundleTurn = turn;
            let dir = create_bundle_tempdir(&fb_worker_dir, &fb_fallback_dir)?;
            let (bundle, _cacheable) = fb_bundler.bundle_entrypoint_origin(
                &fb_worker_dir,
                &fb_entrypoint,
                dir.path(),
                &run.start(),
            )?;
            Ok(BundleEntry {
                bundle,
                dir: Some(dir),
            })
        })
        .await
        .map_err(|err| {
            IsolationError::new(
                "DENO_BUNDLE_BLOCKING",
                format!("bundle fallback failed: {err}"),
            )
        })?;
        match result {
            Ok(entry) => {
                record_bundle_outcome(BundleOutcome::Uncached);
                Ok(entry)
            }
            Err(err) => {
                record_bundle_outcome(BundleOutcome::Error);
                Err(err)
            }
        }
    }
}

fn bundle_from_output(output_path: &Path) -> Result<ModuleBundle, IsolationError> {
    let path = output_path.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_OUTPUT",
            format!("invalid bundle output: {err}"),
        )
    })?;
    Ok(ModuleBundle {
        path: path.to_string_lossy().into_owned(),
        format: BundleFormat::JavaScript,
    })
}

enum BundleCommandError {
    Spawn(std::io::Error),
    /// A limit was reached or the bundle was stopped (EDG-108): final, with
    /// neither the retry nor the minimal fallback.
    Limit(IsolationError),
    Status {
        code: Option<i32>,
        stderr: String,
        stdout: String,
    },
}

impl From<RunError> for BundleCommandError {
    fn from(err: RunError) -> Self {
        match err {
            RunError::Spawn(err) => Self::Spawn(err),
            RunError::Limit(err) => Self::Limit(err),
        }
    }
}

fn run_bundle_command(
    executable: &str,
    worker_dir: &Path,
    entrypoint: &Path,
    output_path: &Path,
    run: &BundleRun,
) -> Result<(), BundleCommandError> {
    let mut command = Command::new(executable);
    command
        .arg("bundle")
        .arg("--no-check")
        .arg("--platform")
        .arg("deno")
        .arg("--packages")
        .arg("bundle")
        .arg("--inline-imports=true")
        .arg("--output")
        .arg(output_path)
        .current_dir(worker_dir);
    if let Some(config_path) = deno_config_path(worker_dir) {
        command.arg("--config").arg(config_path);
    }
    command.arg(entrypoint);

    let output = run_bounded(&mut command, run)?;
    if output.status.success() {
        return Ok(());
    }

    Err(BundleCommandError::Status {
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        stdout: output_text(&output.stdout),
    })
}

/// EDG-14: bounded delay before the single retry of `deno bundle` after a
/// transient esbuild fetch failure, before the minimal relative-module
/// fallback is used.
const BUNDLE_RETRY_DELAY: Duration = Duration::from_millis(300);

fn should_try_minimal_relative_fallback(stderr: &str) -> bool {
    stderr.contains("@esbuild") || stderr.contains("registry.npmjs.org")
}

fn write_minimal_relative_bundle(
    worker_dir: &Path,
    entrypoint: &Path,
    output_path: &Path,
) -> Result<(), IsolationError> {
    let mut visited = HashSet::new();
    let mut output =
        String::from("// Generated by EdgeR's minimal relative-module bundler fallback.\n");
    append_module(worker_dir, entrypoint, &mut visited, &mut output)?;
    std::fs::write(output_path, output).map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_WRITE",
            format!("failed to write fallback bundle: {err}"),
        )
    })
}

/// EDG-30: the fallback's single-file output is validated with the SAME
/// mechanism the bundler already uses before `deno bundle` — a real-parser
/// dependency graph (`deno info --json`, the same command as
/// `validate_bundle_graph`) of the OUTPUT FILE itself, run from the
/// directory the file will be executed in (the staging dir or the
/// per-process tempdir). The real Deno parser catches every surviving
/// relative-import form the hand-written scanner missed — comment
/// (`import(/* chunk */"./x")`), template (`` import(`"./x") ``), escape
/// (`import("\x2e/x")`) and minified (`import{a}from"./x"`) — and does not
/// flag method calls (`o.import("./a")`) or template TEXT that merely looks
/// like an import (`` const s = `import("./a")` ``): the scanner's false
/// positives. `executable` is the SAME Deno that produced the original
/// `deno bundle` failure.
///
/// The output is refused when a CODE dependency of a module REACHABLE from
/// the graph ROOTS by code edges only points at a `file:` module different
/// from the output file itself (the graph ROOT) — a surviving relative
/// import, refused whether or not the target exists or resolves (a correct
/// fallback embeds every relative module, so no `file:` code dependency may
/// survive; the rule does not depend on the directory the graph was
/// inspected in, because the staging dir is one level deeper than the
/// per-process dir the bundle is finally materialized in, so a `../../x.js`
/// that resolves from the staging dir can point outside the worker from the
/// final dir) — or when the ROOT `file:` module (the output file itself)
/// carries an `error` (the generated artifact is broken, e.g. a
/// SyntaxError). Type-only edges never count (D29), and — since amendment 3
/// — the refusal rule does not count modules reachable ONLY by type edges:
/// a subgraph behind a type edge never executes, so its own surviving
/// `file:` code edges cannot refuse a working fallback. Remote, `npm:` and
/// `jsr:` targets are ignored (the previous behavior for them is kept). When
/// `deno info` itself exits with an error status, the output is refused only
/// when the failure output names a `file:` module.
fn validate_fallback_output(
    executable: &str,
    output_path: &Path,
    run: &BundleRun,
) -> Result<(), IsolationError> {
    let working_dir = output_path.parent().ok_or_else(|| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_GRAPH",
            format!(
                "fallback output has no parent directory: {}",
                output_path.display()
            ),
        )
    })?;
    let file_name = output_path.file_name().ok_or_else(|| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_GRAPH",
            format!(
                "fallback output has no file name: {}",
                output_path.display()
            ),
        )
    })?;
    let mut command = Command::new(executable);
    command
        .arg("info")
        .arg("--json")
        .current_dir(working_dir)
        .arg(file_name);
    let output = run_bounded(&mut command, run).map_err(|err| match err {
        RunError::Limit(err) => err,
        RunError::Spawn(err) => IsolationError::new(
            "DENO_BUNDLE_FALLBACK_GRAPH",
            format!("failed to inspect the fallback bundle graph with {executable}: {err}"),
        ),
    })?;
    if !output.status.success() {
        let mut failure = String::from_utf8_lossy(&output.stderr).into_owned();
        failure.push(' ');
        failure.push_str(&output_text(&output.stdout));
        let Some(specifier) = first_file_url(&failure) else {
            // A non-`file:` failure (remote / `npm:` / `jsr:` resolution,
            // environment): the previous behavior is kept — the fallback
            // output is served.
            return Ok(());
        };
        return Err(IsolationError::new(
            "DENO_BUNDLE_FALLBACK_GRAPH",
            format!(
                "deno info failed with status {:?} on a file: module: {}; {}",
                output.status.code(),
                specifier,
                failure.trim()
            ),
        ));
    }
    match first_surviving_fallback_file_dependency(&output.stdout) {
        Some(specifier) => Err(IsolationError::new(
            "DENO_BUNDLE_FALLBACK_GRAPH",
            format!(
                "file: code dependency left in the fallback bundle: {specifier}; a correct fallback embeds every relative module, so the single-file bundle is refused"
            ),
        )),
        // A clean graph (or a graph that could not be parsed, which keeps
        // the previous behavior): the fallback output is served.
        None => Ok(()),
    }
}

/// The first problematic specifier of the fallback-output graph (EDG-30,
/// amendments 2 and 3): a CODE dependency of a module REACHABLE from the
/// graph ROOTS by following CODE edges only (`dependencies[].code.specifier`,
/// with `redirects` applied exactly as the D29 logic in
/// `validate_dependency_graph_json` does) whose (post-redirect) target is a
/// `file:` module DIFFERENT from the output file itself (the graph root),
/// or a ROOT `file:` module (the output file itself) with an `error` field.
/// A correct fallback embeds every relative module, so a `file:` code
/// target other than the output file is a surviving import — it is refused
/// whether or not it exists or resolves: the rule no longer depends on the
/// directory the graph was inspected in (the staging dir is one level
/// deeper than the per-process dir the bundle is finally materialized in,
/// so a `../../x.js` that resolves from the staging dir can point outside
/// the worker from the final dir). `None` for a clean graph or a graph that
/// could not be parsed (the caller keeps the previous behavior).
///
/// Amendment 3: the refusal rule applies ONLY to the modules reached by
/// that code-edge search. Modules reachable exclusively by type edges never
/// execute (the bundle drops type-only imports, D29), so a subgraph behind
/// a type edge — even with its own surviving `file:` code edges — is
/// exempt: the refusal must not refuse a working fallback for code that
/// the runtime never loads. Type-only edges never count (D29), and remote /
/// `npm:` / `jsr:` targets are ignored — the previous behavior for them is
/// kept (a code edge to a remote module still leads the search there, so a
/// `file:` code dependency OF such a reached remote module is refused,
/// exactly as before amendment 3).
fn first_surviving_fallback_file_dependency(raw: &[u8]) -> Option<String> {
    let graph: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let modules = graph.get("modules").and_then(serde_json::Value::as_array)?;
    let roots: HashSet<String> = graph
        .get("roots")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect();
    let redirects: HashMap<String, String> = graph
        .get("redirects")
        .and_then(serde_json::Value::as_object)
        .map(|redirects| {
            redirects
                .iter()
                .filter_map(|(from, to)| to.as_str().map(|to| (from.clone(), to.to_string())))
                .collect()
        })
        .unwrap_or_default();
    // Code-edge adjacency of EVERY module (key: module specifier; value: the
    // post-redirect targets of its CODE edges, in dependency order). Type-
    // only edges never enter the map (D29).
    let mut code_edges: HashMap<String, Vec<String>> = HashMap::new();
    for module in modules {
        let Some(specifier) = module.get("specifier").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(dependencies) = module
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for dependency in dependencies {
            let Some(target) = dependency
                .get("code")
                .and_then(|code| code.get("specifier"))
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            code_edges
                .entry(specifier.to_string())
                .or_default()
                .push(follow_redirects(&redirects, target));
        }
    }
    // EDG-30 amendment 3: the modules REACHABLE from the roots by following
    // CODE edges only. A module reached exclusively through type edges never
    // executes, so the refusal rule below does not count it (nor its code
    // edges).
    let mut reachable: HashSet<String> = roots.clone();
    let mut queue: VecDeque<String> = roots.iter().cloned().collect();
    while let Some(current) = queue.pop_front() {
        let Some(targets) = code_edges.get(&current) else {
            continue;
        };
        for target in targets {
            if reachable.insert(target.clone()) {
                queue.push_back(target.clone());
            }
        }
    }
    for module in modules {
        let Some(specifier) = module.get("specifier").and_then(serde_json::Value::as_str) else {
            continue;
        };
        // Only modules reached from the roots by CODE edges count — a module
        // reachable only by type edges never executes (amendment 3).
        if !reachable.contains(specifier) {
            continue;
        }
        if !specifier.starts_with("file:") {
            continue;
        }
        // The output file itself (a root) with an error: the generated
        // artifact is broken (e.g. a SyntaxError) — refuse it.
        if roots.contains(specifier) && module.get("error").is_some() {
            return Some(specifier.to_string());
        }
        let Some(dependencies) = module
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for dependency in dependencies {
            // A CODE edge only: type-only edges never count (D29).
            let Some(target) = dependency
                .get("code")
                .and_then(|code| code.get("specifier"))
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            if !target.starts_with("file:") {
                continue; // remote / npm: / jsr: targets keep the previous behavior
            }
            let final_target = follow_redirects(&redirects, target);
            if !final_target.starts_with("file:") {
                continue;
            }
            // A correct fallback embeds every relative module: any `file:`
            // code target other than the output file itself (a root) is a
            // surviving import — refused whether or not it exists or
            // resolves (the rule does not depend on the inspection dir).
            if !roots.contains(&final_target) {
                return Some(final_target);
            }
        }
    }
    None
}

/// The redirect resolution of a code edge (EDG-30): up to 8 redirect hops
/// (a cycle or a longer chain stops at the last hop), the same bounded
/// chase the rule applied to every edge before amendment 3.
fn follow_redirects(redirects: &HashMap<String, String>, target: &str) -> String {
    let mut final_target = target.to_string();
    for _ in 0..8 {
        match redirects.get(&final_target) {
            Some(next) if next != &final_target => final_target = next.clone(),
            _ => break,
        }
    }
    final_target
}

/// The first `file:` URL named in a `deno info` failure output (the
/// status-error rule of EDG-30): `None` when the failure does not name a
/// `file:` module (a remote / `npm:` / `jsr:` or environment cause).
fn first_file_url(text: &str) -> Option<String> {
    let start = text.find("file://")?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | ','))
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn append_module(
    worker_dir: &Path,
    module_path: &Path,
    visited: &mut HashSet<PathBuf>,
    output: &mut String,
) -> Result<(), IsolationError> {
    let module_path = module_path.canonicalize().map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_MODULE",
            format!("invalid module path: {err}"),
        )
    })?;
    if !module_path.starts_with(worker_dir) {
        return Err(IsolationError::new(
            "DENO_BUNDLE_FALLBACK_DENIED",
            "relative import must stay inside worker_dir",
        ));
    }
    if !visited.insert(module_path.clone()) {
        return Ok(());
    }

    let source = std::fs::read_to_string(&module_path).map_err(|err| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_READ",
            format!("failed to read {}: {err}", module_path.display()),
        )
    })?;
    let mut body = Vec::new();
    for line in source.lines() {
        if let Some(specifier) = import_specifier(line) {
            if specifier.starts_with("./") || specifier.starts_with("../") {
                let dependency = resolve_relative_import(&module_path, specifier)?;
                append_module(worker_dir, &dependency, visited, output)?;
                continue;
            }
            return Err(IsolationError::new(
                "DENO_BUNDLE_FALLBACK_IMPORT",
                format!("unsupported non-relative import in fallback: {specifier}"),
            ));
        }
        body.push(strip_export(line));
    }

    output.push_str("\n// ");
    output.push_str(&module_path.to_string_lossy());
    output.push('\n');
    for line in body {
        output.push_str(&line);
        output.push('\n');
    }
    Ok(())
}

fn import_specifier(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("import ")?;
    let specifier = if rest.starts_with('"') || rest.starts_with('\'') {
        rest
    } else {
        rest.split_once(" from ")?.1.trim_start()
    };
    quoted_prefix(specifier)
}

fn quoted_prefix(value: &str) -> Option<&str> {
    let quote = value.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let remainder = &value[1..];
    let end = remainder.find(char::from(quote))?;
    Some(&remainder[..end])
}

fn strip_export(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let indent = &line[..indent_len];
    if let Some(rest) = trimmed.strip_prefix("export async function ") {
        return format!("{indent}async function {rest}");
    }
    for prefix in [
        "export function ",
        "export class ",
        "export const ",
        "export let ",
        "export var ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return format!("{indent}{}{rest}", prefix.trim_start_matches("export "));
        }
    }
    if trimmed.starts_with("export {") {
        return String::new();
    }
    line.to_string()
}

fn resolve_relative_import(from: &Path, specifier: &str) -> Result<PathBuf, IsolationError> {
    let base = from.parent().ok_or_else(|| {
        IsolationError::new(
            "DENO_BUNDLE_FALLBACK_IMPORT",
            "module path must have a parent directory",
        )
    })?;
    let candidate = base.join(specifier);
    if candidate.is_file() {
        return Ok(candidate);
    }
    for extension in ["ts", "js", "mjs"] {
        let path = candidate.with_extension(extension);
        if path.is_file() {
            return Ok(path);
        }
    }
    for index in ["index.ts", "index.js", "index.mjs"] {
        let path = candidate.join(index);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(IsolationError::new(
        "DENO_BUNDLE_FALLBACK_IMPORT",
        format!("relative import not found: {specifier}"),
    ))
}

fn bundle_file_name(entrypoint: &Path) -> String {
    let stem = entrypoint
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("worker");
    format!("{stem}.bundle.mjs")
}

fn deno_config_path(worker_dir: &Path) -> Option<PathBuf> {
    ["deno.json", "deno.jsonc"]
        .iter()
        .map(|name| worker_dir.join(name))
        .find(|path| path.is_file())
}

pub(crate) fn default_deno_executable() -> String {
    deno_executable_candidates()
        .into_iter()
        .next()
        .unwrap_or_else(|| "deno".into())
}

fn deno_executable_candidates() -> Vec<String> {
    if let Ok(executable) = env::var("EDGER_DENO_BIN") {
        if !executable.trim().is_empty() {
            return vec![executable];
        }
    }

    let mut candidates = Vec::from(["deno".to_string()]);
    if !binary_exists_on_path("deno") {
        if let Ok(home) = env::var("HOME") {
            let path = Path::new(&home).join(".deno/bin/deno");
            if path.is_file() {
                candidates.push(path.to_string_lossy().into_owned());
            }
        }
    }
    candidates
}

fn binary_exists_on_path(binary: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| dir.join(binary).is_file())
}

#[cfg(test)]
mod tests {
    fn test_run() -> BundleRun {
        BundleRun::new(
            Path::new("app"),
            BundleLimits::default(),
            BundleCancel::default(),
        )
    }

    use super::*;
    use crate::test_script::write_script;

    /// A small two-file worker whose entrypoint imports a relative module:
    /// enough to exercise the key without a real `deno` binary.
    fn write_worker_fixture(root: &Path) -> PathBuf {
        let worker = root.join("bundle-app");
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::write(
            worker.join("index.ts"),
            r#"import { message } from "./lib.ts";
export default () => new Response(message);
"#,
        )
        .unwrap();
        std::fs::write(worker.join("lib.ts"), "export const message = 'ok';\n").unwrap();
        worker
    }

    #[test]
    fn bundle_key_same_tree_same_key() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let deno_version = "deno 2.9.7 (stable, release, aarch64-apple-darwin)";
        let key_a = worker_bundle_key(&worker, deno_version).unwrap();
        let key_b = worker_bundle_key(&worker, deno_version).unwrap();
        assert_eq!(key_a, key_b, "same tree + same deno version = same key");
        assert!(
            key_a.starts_with(BUNDLE_KEY_PREFIX),
            "key keeps its version prefix: {key_a}"
        );
        // 3-byte prefix + 64 hex chars of sha256.
        assert_eq!(key_a.len(), BUNDLE_KEY_PREFIX.len() + 64);
    }

    #[test]
    fn bundle_key_invalidate_on_edit() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let deno_version = "deno 2.9.7";
        let before = worker_bundle_key(&worker, deno_version).unwrap();

        // Content change with a DIFFERENT size: invalidates via size (and
        // mtime).
        std::fs::write(
            worker.join("lib.ts"),
            "export const message = 'edited-differently-longer';\n",
        )
        .unwrap();
        let after_size_change = worker_bundle_key(&worker, deno_version).unwrap();
        assert_ne!(
            before, after_size_change,
            "editing a source file must invalidate"
        );

        // Same-SIZE content change: invalidates via mtime (dev dirs and the
        // WebIDE edit files in place; APFS keeps nanosecond mtimes).
        let same_size = "export const message = 'ok-xyz';\n";
        std::fs::write(worker.join("lib.ts"), same_size).unwrap();
        let after_same_size = worker_bundle_key(&worker, deno_version).unwrap();
        assert_ne!(
            after_size_change, after_same_size,
            "same-size edit invalidates via mtime"
        );

        // Edit the entrypoint too.
        std::fs::write(
            worker.join("index.ts"),
            "import { message } from './lib.ts';\nexport default () => new Response(message + 'x');\n",
        )
        .unwrap();
        let after_entry_change = worker_bundle_key(&worker, deno_version).unwrap();
        assert_ne!(after_same_size, after_entry_change);
    }

    #[test]
    fn bundle_key_invalidate_on_add_and_remove() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let deno_version = "deno 2.9.7";
        let base = worker_bundle_key(&worker, deno_version).unwrap();

        std::fs::write(worker.join("extra.ts"), "export const extra = 1;\n").unwrap();
        let with_extra = worker_bundle_key(&worker, deno_version).unwrap();
        assert_ne!(base, with_extra, "adding a file must invalidate");

        std::fs::remove_file(worker.join("extra.ts")).unwrap();
        let after_remove = worker_bundle_key(&worker, deno_version).unwrap();
        assert_eq!(
            base, after_remove,
            "removing the added file returns to the base key (path+size+mtime are unchanged for the survivors)"
        );

        std::fs::remove_file(worker.join("lib.ts")).unwrap();
        let without_lib = worker_bundle_key(&worker, deno_version).unwrap();
        assert_ne!(base, without_lib, "removing a file must invalidate");
    }

    #[test]
    fn bundle_key_changes_with_deno_version() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let key_a = worker_bundle_key(&worker, "deno 2.9.7").unwrap();
        let key_b = worker_bundle_key(&worker, "deno 2.10.0").unwrap();
        assert_ne!(key_a, key_b, "a different deno version must change the key");
    }

    #[test]
    fn bundle_key_excludes_cache_dir_and_legacy_tempdirs() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let deno_version = "deno 2.9.7";
        let base = worker_bundle_key(&worker, deno_version).unwrap();

        // The per-version cache dir with a published key.
        let cache_key = worker_bundle_key(&worker, deno_version).unwrap();
        std::fs::create_dir_all(worker.join(BUNDLE_CACHE_DIR).join(&cache_key)).unwrap();
        std::fs::write(
            worker
                .join(BUNDLE_CACHE_DIR)
                .join(&cache_key)
                .join("index.bundle.mjs"),
            "// bundle",
        )
        .unwrap();
        // A legacy per-process bundle tempdir inside the worker dir.
        let legacy = worker.join(".edger-bundle-abc123");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("index.bundle.mjs"), "// bundle").unwrap();
        // A legacy bridge script.
        std::fs::write(worker.join(".edger-bridge-zzz.mjs"), "// script").unwrap();

        let after = worker_bundle_key(&worker, deno_version).unwrap();
        assert_eq!(
            base, after,
            "edger-owned artifacts must not invalidate the key"
        );
    }

    #[test]
    fn deno_version_for_candidates_memoizes_once_per_process() {
        let root = tempfile::tempdir().unwrap();
        // A fake deno: a shell script that prints its version. Memoization is
        // per process lifetime, so rewriting the script must NOT change the
        // memoized value for the same executable path.
        let fake = root.path().join("fake-deno");
        write_script(&fake, "#!/bin/sh\necho 'fake 1.0.0'\n");
        let candidates = vec![fake.to_string_lossy().into_owned()];
        let first = deno_version_for_candidates(&candidates);
        assert_eq!(first, "fake 1.0.0");
        write_script(&fake, "#!/bin/sh\necho 'fake 2.0.0'\n");
        let second = deno_version_for_candidates(&candidates);
        assert_eq!(second, "fake 1.0.0", "computed once per process lifetime");

        // A candidate that cannot be spawned is memoized as `unknown`.
        let missing = vec![root.path().join("nope-deno").to_string_lossy().into_owned()];
        assert_eq!(deno_version_for_candidates(&missing), "unknown");
    }

    #[test]
    fn bundle_cache_counters_record_outcomes() {
        // Counters of its own: other tests bundle at the same time.
        let counters = BundleCacheCounters::default();
        counters.record(BundleOutcome::Miss);
        for _ in 0..2 {
            counters.record(BundleOutcome::Hit);
        }
        for _ in 0..3 {
            counters.record(BundleOutcome::Error);
        }
        for _ in 0..4 {
            counters.record(BundleOutcome::Uncached);
        }
        let expected = BundleCacheStats {
            miss_total: 1,
            hit_total: 2,
            error_total: 3,
            uncached_total: 4,
        };
        assert_eq!(counters.stats(), expected);
    }

    #[test]
    fn dependency_graph_rejects_sibling_worker_file() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("alpha");
        let sibling = root.path().join("beta");
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let entry = worker.join("index.ts");
        let secret = sibling.join("secret.ts");
        std::fs::write(&entry, "export default () => null;").unwrap();
        std::fs::write(&secret, "export const secret = 1;").unwrap();
        let worker = worker.canonicalize().unwrap();
        let graph = serde_json::json!({
            "roots": [format!("file://{}", entry.display())],
            "modules": [
                {
                    "specifier": format!("file://{}", entry.display()),
                    "local": entry,
                    "dependencies": [
                        {
                            "specifier": "../beta/secret.ts",
                            "code": {
                                "specifier": format!("file://{}", secret.display())
                            }
                        }
                    ]
                },
                {"specifier": format!("file://{}", secret.display()), "local": secret}
            ]
        });

        let error =
            validate_dependency_graph_json(&worker, graph.to_string().as_bytes()).unwrap_err();
        assert!(error.contains("escapes worker_dir"));
    }

    #[test]
    fn dependency_graph_allows_worker_files_and_remote_cache() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("alpha");
        std::fs::create_dir_all(&worker).unwrap();
        let entry = worker.join("index.ts");
        std::fs::write(&entry, "export default () => null;").unwrap();
        let worker = worker.canonicalize().unwrap();
        let graph = serde_json::json!({
            "modules": [
                {"specifier": format!("file://{}", entry.display()), "local": entry},
                {"specifier": "https://example.test/mod.ts", "local": "/tmp/deno-cache/mod.ts"}
            ]
        });

        validate_dependency_graph_json(&worker, graph.to_string().as_bytes()).unwrap();
    }

    // D29: Q2-1 do levantamento — dependência só de tipo (JSDoc) para um
    // alvo fora do worker que não resolve: o módulo-alvo tem `error` e sem
    // `local`, e a aresta é `type`. O bundle descarta o tipo, então o grafo
    // é válido.
    #[test]
    fn type_only_dependency_outside_worker_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("worker");
        std::fs::create_dir_all(&worker).unwrap();
        let entry = worker.join("index.js");
        std::fs::write(&entry, "Deno.serve(() => null);").unwrap();
        let worker = worker.canonicalize().unwrap();
        let type_target = format!("file://{}/types/index", root.path().display());
        let graph = serde_json::json!({
            "roots": [format!("file://{}", entry.display())],
            "modules": [
                {
                    "specifier": type_target,
                    "error": format!("Module not found \"{type_target}\".")
                },
                {
                    "kind": "esm",
                    "dependencies": [
                        {
                            "specifier": "../types/index",
                            "type": {
                                "specifier": type_target,
                                "span": {
                                    "start": {"line": 0, "character": 18},
                                    "end": {"line": 0, "character": 34}
                                }
                            }
                        }
                    ],
                    "local": entry,
                    "size": 172,
                    "mediaType": "JavaScript",
                    "specifier": format!("file://{}", entry.display())
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });

        validate_dependency_graph_json(&worker, graph.to_string().as_bytes()).unwrap();
    }

    // D29: Q2-3 do levantamento — import de tipo com extensão explícita
    // resolve para um `.d.ts` fora do worker_dir (`local` + `mediaType: "Dts"`);
    // como a aresta é `type`, o módulo é ignorado e o grafo é válido.
    #[test]
    fn type_only_dependency_resolved_outside_worker_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("worker");
        let types_dir = root.path().join("types");
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::create_dir_all(&types_dir).unwrap();
        let entry = worker.join("index.js");
        let dts = types_dir.join("index.d.ts");
        std::fs::write(&entry, "Deno.serve(() => null);").unwrap();
        std::fs::write(&dts, "export type X = { ok: boolean };\n").unwrap();
        let worker = worker.canonicalize().unwrap();
        let graph = serde_json::json!({
            "roots": [format!("file://{}", entry.display())],
            "modules": [
                {
                    "kind": "esm",
                    "local": dts,
                    "size": 30,
                    "mediaType": "Dts",
                    "specifier": format!("file://{}", dts.display())
                },
                {
                    "kind": "esm",
                    "dependencies": [
                        {
                            "specifier": "../types/index.d.ts",
                            "type": {
                                "specifier": format!("file://{}", dts.display()),
                                "span": {
                                    "start": {"line": 0, "character": 18},
                                    "end": {"line": 0, "character": 44}
                                }
                            }
                        }
                    ],
                    "local": entry,
                    "size": 172,
                    "mediaType": "JavaScript",
                    "specifier": format!("file://{}", entry.display())
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });

        validate_dependency_graph_json(&worker, graph.to_string().as_bytes()).unwrap();
    }

    // D29: mesma forma do caso resolvido acima, mas com aresta `code`: o
    // alvo fica no conjunto de alvos de código e continua sendo recusado.
    #[test]
    fn code_dependency_outside_worker_is_still_rejected() {
        let root = tempfile::tempdir().unwrap();
        let worker = root.path().join("worker");
        let types_dir = root.path().join("types");
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::create_dir_all(&types_dir).unwrap();
        let entry = worker.join("index.js");
        let dts = types_dir.join("index.d.ts");
        std::fs::write(&entry, "Deno.serve(() => null);").unwrap();
        std::fs::write(&dts, "export type X = { ok: boolean };\n").unwrap();
        let worker = worker.canonicalize().unwrap();
        let graph = serde_json::json!({
            "roots": [format!("file://{}", entry.display())],
            "modules": [
                {
                    "kind": "esm",
                    "local": dts,
                    "size": 30,
                    "mediaType": "Dts",
                    "specifier": format!("file://{}", dts.display())
                },
                {
                    "kind": "esm",
                    "dependencies": [
                        {
                            "specifier": "../types/index.d.ts",
                            "code": {
                                "specifier": format!("file://{}", dts.display()),
                                "span": {
                                    "start": {"line": 0, "character": 18},
                                    "end": {"line": 0, "character": 44}
                                }
                            }
                        }
                    ],
                    "local": entry,
                    "size": 172,
                    "mediaType": "JavaScript",
                    "specifier": format!("file://{}", entry.display())
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });

        let error =
            validate_dependency_graph_json(&worker, graph.to_string().as_bytes()).unwrap_err();
        assert!(error.contains("escapes worker_dir"), "{error}");
    }

    /// A recursive snapshot of a tree (regular files as (relpath, bytes)) —
    /// proves a tree is byte-for-byte unchanged.
    fn tree_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    walk(&path, root, out);
                } else if meta.is_file() {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    out.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn swap_dir_to_link(path: &Path, moved: &Path, victim: &Path) {
        std::fs::rename(path, moved).unwrap();
        std::os::unix::fs::symlink(victim, path).unwrap();
    }

    fn usable(worker: &Path) -> CacheRoot {
        match probe_cache_root(worker).unwrap().1 {
            CacheRootProbe::Usable(root) => root,
            unusable => panic!("{}", unusable.reason()),
        }
    }

    fn hex_key(seed: u8) -> String {
        format!("{BUNDLE_KEY_PREFIX}{:064x}", seed as u64)
    }

    /// (EDG-150) Creating the cache root: a link planted at the path after the
    /// worker directory is open is never opened, and the victim is untouched.
    #[cfg(unix)]
    #[test]
    fn cache_root_created_through_a_link_is_ineligible() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let victim = root.path().join("victim-root");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("KEEP_ME.txt"), b"keep-me").unwrap();
        let before = tree_snapshot(&victim);
        let link = worker.join(BUNDLE_CACHE_DIR);
        let (hook_victim, hook_link) = (victim.clone(), link.clone());
        at(Point::CacheRootOpened, move || {
            std::os::unix::fs::symlink(&hook_victim, &hook_link).unwrap();
        });
        let (_, probed) = probe_cache_root(&worker).unwrap();
        assert!(!still_waiting());
        assert!(matches!(probed, CacheRootProbe::Ineligible));
        assert_eq!(tree_snapshot(&victim), before);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    /// (EDG-150) Creating the staging directory: after the cache root is open,
    /// swapping its path for a link does not move the staging directory
    /// into the link target.
    #[cfg(unix)]
    #[test]
    fn staging_is_created_in_the_opened_cache_root_after_the_path_becomes_a_link() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let probed = usable(&worker);
        let cache_root = probed.path.clone();
        let moved = root.path().join("moved-cache-root");
        let victim = root.path().join("victim-staging");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("KEEP_ME.txt"), b"keep-me").unwrap();
        let (hook_root, hook_moved, hook_victim) =
            (cache_root.clone(), moved.clone(), victim.clone());
        at(Point::CacheStagingOpened, move || {
            swap_dir_to_link(&hook_root, &hook_moved, &hook_victim);
        });
        let staging = Staging::create(&probed).unwrap();
        assert!(!still_waiting());
        // Another instance on the volume may have the same PID.
        let unique = staging.name.strip_prefix(BUNDLE_STAGING_PREFIX).unwrap();
        uuid::Uuid::parse_str(unique).unwrap();
        assert!(std::fs::read_dir(&victim).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(BUNDLE_STAGING_PREFIX)));
        let staged: Vec<_> = std::fs::read_dir(&moved)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(BUNDLE_STAGING_PREFIX)
            })
            .collect();
        assert_eq!(staged.len(), 1, "the staging dir is in the opened root");
        // As before: only the user of EdgeR reads what is being made.
        use std::os::unix::fs::PermissionsExt;
        let mode = staged[0].metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        drop(staging);
        assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 0);
    }

    /// (EDG-150) Reading a cache hit: a key directory swapped for a link after
    /// the cache root is open is a miss, not a read through the link.
    #[cfg(unix)]
    #[test]
    fn cache_hit_does_not_read_through_a_key_swapped_for_a_link() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let key = hex_key(7);
        let key_dir = probed.path.join(&key);
        std::fs::create_dir_all(&key_dir).unwrap();
        std::fs::write(key_dir.join("index.bundle.mjs"), b"real").unwrap();
        assert!(
            cache_hit(&probed, &key, &entrypoint).is_some(),
            "control: a real hit"
        );
        let moved = root.path().join("moved-key");
        let victim_key = root.path().join("victim-key");
        std::fs::create_dir_all(&victim_key).unwrap();
        std::fs::write(victim_key.join("index.bundle.mjs"), b"victim").unwrap();
        let (hook_key, hook_moved, hook_victim) =
            (key_dir.clone(), moved.clone(), victim_key.clone());
        at(Point::CacheHitOpened, move || {
            swap_dir_to_link(&hook_key, &hook_moved, &hook_victim);
        });
        assert_eq!(cache_hit(&probed, &key, &entrypoint), None);
        assert!(!still_waiting());
        assert_eq!(
            std::fs::read_to_string(victim_key.join("index.bundle.mjs")).unwrap(),
            "victim"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("index.bundle.mjs")).unwrap(),
            "real"
        );
    }

    /// (EDG-150) A cache root swapped for a link is a miss even when what is
    /// behind the link has the same bundle: the process would run that one.
    #[cfg(unix)]
    #[test]
    fn a_hit_never_gives_a_path_behind_a_swapped_root() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path()).canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let key = hex_key(8);
        let victim = root.path().join("victim-hit");
        for place in [&probed.path, &victim] {
            std::fs::create_dir_all(place.join(&key)).unwrap();
            std::fs::write(place.join(&key).join("index.bundle.mjs"), b"x").unwrap();
        }
        assert!(cache_hit(&probed, &key, &entrypoint).is_some());
        swap_dir_to_link(&probed.path, &root.path().join("moved-hit"), &victim);
        assert_eq!(cache_hit(&probed, &key, &entrypoint), None);
    }

    /// The cache that an uninstall removed and another start made again, while
    /// the bundle was made: nothing stays in it, and the caller falls back.
    #[cfg(unix)]
    #[test]
    fn a_cache_made_again_during_the_bundle_keeps_no_staging() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path()).canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let fake = write_fake_deno(root.path(), &worker, &entrypoint, 0);
        let swapping = root.path().join("swapping-deno");
        let (cache, moved) = (probed.path.clone(), root.path().join("moved-cache"));
        write_script(
            &swapping,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = bundle ]; then\n  mv '{0}' '{1}'; mkdir '{0}'\n  for a in \"$@\"; do if [ \"$prev\" = --output ]; then mkdir \"$(dirname \"$a\")\"; fi; prev=$a; done\nfi\nexec '{2}' \"$@\"\n",
                cache.display(),
                moved.display(),
                fake.display()
            ),
        );
        let bundler = DenoCliBundler::new(swapping.to_string_lossy().into_owned());
        let key = hex_key(3);
        let err = build_and_publish(&bundler, &worker, &entrypoint, &key, &probed, &test_run())
            .expect_err("the bundle is not in the cache that was open");
        assert_eq!(err.code, BUNDLE_ROOT_LOST_CODE, "{err}");
        assert!(moved.is_dir());
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
    }

    /// What a cut publication left under the key gives place to the new one.
    #[cfg(unix)]
    #[test]
    fn a_key_without_its_bundle_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path()).canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let fake = write_fake_deno(root.path(), &worker, &entrypoint, 0);
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());
        let key = hex_key(4);
        std::fs::create_dir_all(probed.path.join(&key).join("cut")).unwrap();
        build_and_publish(&bundler, &worker, &entrypoint, &key, &probed, &test_run()).unwrap();
        assert!(cache_hit(&probed, &key, &entrypoint).is_some());
        assert!(!probed.path.join(&key).join("cut").exists());
        let left: Vec<_> = version_dir::names(&probed.fd).unwrap();
        assert_eq!(left, [std::ffi::OsString::from(&key)]);
        // Listed again by the same descriptor.
        assert_eq!(version_dir::names(&probed.fd).unwrap(), left);
    }

    /// (EDG-150) Reading the published package: after the rename, a key
    /// directory swapped for a link is refused, with no prune through it.
    #[cfg(unix)]
    #[test]
    fn publish_reads_the_published_file_through_the_opened_root() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let key = hex_key(9);
        let key_dir = probed.path.join(&key);
        std::fs::create_dir_all(&key_dir).unwrap();
        std::fs::write(key_dir.join("index.bundle.mjs"), b"published").unwrap();
        let moved = root.path().join("moved-published");
        let victim_key = root.path().join("victim-published");
        std::fs::create_dir_all(&victim_key).unwrap();
        std::fs::write(victim_key.join("index.bundle.mjs"), b"victim").unwrap();
        let (hook_key, hook_moved, hook_victim) =
            (key_dir.clone(), moved.clone(), victim_key.clone());
        at(Point::CachePublished, move || {
            swap_dir_to_link(&hook_key, &hook_moved, &hook_victim);
        });
        let err = published_bundle(&probed, &entrypoint, &key)
            .expect_err("a published file behind a link is not read");
        assert!(!still_waiting());
        assert_eq!(err.code, BUNDLE_ROOT_LOST_CODE, "{err}");
        assert_eq!(
            std::fs::read_to_string(victim_key.join("index.bundle.mjs")).unwrap(),
            "victim"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("index.bundle.mjs")).unwrap(),
            "published"
        );
    }

    /// (EDG-150) Publishing: after the bundle is built, swapping the cache root
    /// path for a link does not move the rename into the link target, and the
    /// process never gets a path that goes through the link.
    #[cfg(unix)]
    #[test]
    fn publish_rename_goes_to_the_opened_root_after_the_path_becomes_a_link() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let cache_root = probed.path.clone();
        let fake = write_fake_deno(root.path(), &worker, &entrypoint, 0);
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());
        let key = worker_bundle_key(&worker, "deno 2.9.7 (test)").unwrap();
        let moved = root.path().join("moved-publish-root");
        let victim = root.path().join("victim-publish");
        std::fs::create_dir_all(&victim).unwrap();
        let (hook_root, hook_moved, hook_victim) =
            (cache_root.clone(), moved.clone(), victim.clone());
        at(Point::CacheRenameReady, move || {
            swap_dir_to_link(&hook_root, &hook_moved, &hook_victim);
        });
        let err = build_and_publish(&bundler, &worker, &entrypoint, &key, &probed, &test_run())
            .expect_err("the path of the bundle is behind a link");
        assert!(!still_waiting());
        assert_eq!(err.code, BUNDLE_ROOT_LOST_CODE, "{err}");
        assert_eq!(
            std::fs::read_to_string(moved.join(&key).join("index.bundle.mjs")).unwrap(),
            "var recovered = true;\n",
            "the bundle lands in the opened root"
        );
        assert_eq!(
            std::fs::read_dir(&victim).unwrap().count(),
            0,
            "nothing is written through the link"
        );
    }

    /// (EDG-150) Pruning: after the cache root is open, swapping its path for a
    /// link prunes only the opened root, never the link target.
    #[cfg(unix)]
    #[test]
    fn prune_removes_old_keys_in_the_opened_root_after_the_path_becomes_a_link() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let probed = usable(&worker);
        let keep = hex_key(1);
        let old = hex_key(2);
        for key in [&keep, &old] {
            let dir = probed.path.join(key);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.bundle.mjs"), b"x").unwrap();
        }
        let moved = root.path().join("moved-prune-root");
        let victim = root.path().join("victim-prune");
        std::fs::create_dir_all(victim.join(&old)).unwrap();
        std::fs::write(victim.join(&old).join("index.bundle.mjs"), b"victim").unwrap();
        let before = tree_snapshot(&victim);
        let (hook_root, hook_moved, hook_victim) =
            (probed.path.clone(), moved.clone(), victim.clone());
        at(Point::CachePruneSeen, move || {
            swap_dir_to_link(&hook_root, &hook_moved, &hook_victim);
        });
        prune_old_bundle_keys(&probed, &keep);
        assert!(!still_waiting());
        assert!(
            !moved.join(&old).exists(),
            "the old key is pruned in the opened root"
        );
        assert!(moved.join(&keep).exists(), "the kept key stays");
        assert_eq!(
            tree_snapshot(&victim),
            before,
            "the link target is untouched"
        );
    }

    /// (EDG-150) Cleaning a staging directory: a staging entry swapped for a
    /// link is removed as the link, never through it.
    #[cfg(unix)]
    #[test]
    fn cleanup_staging_removes_the_link_not_its_target() {
        use crate::version_dir::testing::{at, still_waiting};
        use crate::version_dir::Point;
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let probed = usable(&worker);
        let staging = Staging::create(&probed).unwrap();
        let staging_path = probed.path.join(&staging.name);
        let moved = root.path().join("moved-staging");
        let victim = root.path().join("victim-cleanup");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("KEEP_ME.txt"), b"keep-me").unwrap();
        let (hook_staging, hook_moved, hook_victim) =
            (staging_path.clone(), moved.clone(), victim.clone());
        at(Point::CacheCleanupSeen, move || {
            swap_dir_to_link(&hook_staging, &hook_moved, &hook_victim);
        });
        drop(staging);
        assert!(!still_waiting());
        assert!(
            std::fs::symlink_metadata(&staging_path).is_err(),
            "the swapped staging entry is removed as a link"
        );
        assert_eq!(
            std::fs::read_to_string(victim.join("KEEP_ME.txt")).unwrap(),
            "keep-me"
        );
        assert!(moved.exists(), "the original staging directory stays");
    }

    /// A cache root swapped for a link after the probe is refused before the
    /// bundler runs (it writes by the path), and the per-process fallback that
    /// the caller takes on this error resolves the entry as `uncached`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cache_root_swapped_after_the_probe_is_refused_and_falls_back() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap_or_else(|_| worker.clone());
        let cache_root = worker.join(BUNDLE_CACHE_DIR);
        let victim = root.path().join("victim-ineligible");
        std::fs::create_dir_all(victim.join("inner")).unwrap();
        std::fs::write(victim.join("KEEP_ME.txt"), b"keep-me").unwrap();
        std::fs::write(victim.join("inner").join("nested.txt"), b"nested").unwrap();
        let before = tree_snapshot(&victim);
        let probed = usable(&worker);
        let moved = root.path().join("moved-ineligible");
        swap_dir_to_link(&cache_root, &moved, &victim);

        let bundler = DenoCliBundler::default();
        let entrypoint = worker.join("index.ts");
        let key = worker_bundle_key(&worker, "deno 2.9.7 (test)").unwrap();
        let err = build_and_publish(&bundler, &worker, &entrypoint, &key, &probed, &test_run())
            .expect_err("an ineligible cache root must not be written into");
        assert_eq!(err.code, BUNDLE_ROOT_LOST_CODE, "{err}");
        assert_eq!(tree_snapshot(&victim), before);
        assert!(std::fs::symlink_metadata(&cache_root).unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 0);

        let before_stats = bundle_cache_stats();
        let entry = bundler
            .fallback_bundle(
                "key",
                &worker,
                &entrypoint,
                root.path(),
                ROOT_LOST_FALLBACK_REASON,
                Duration::from_secs(30),
            )
            .await
            .expect("the fallback resolves the entry");
        let after_stats = bundle_cache_stats();
        assert!(entry.dir.is_some());
        assert!(!entry.bundle.path.contains(BUNDLE_CACHE_DIR));
        // Of the whole process, and other tests bundle at the same time: the
        // exact count is in `tests/bundle_cache.rs`.
        assert!(after_stats.uncached_total > before_stats.uncached_total);
    }

    /// Publishing prunes the older keys of the version, keeping only the
    /// published one.
    #[cfg(unix)]
    #[test]
    fn a_publication_prunes_the_old_keys() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let worker = worker.canonicalize().unwrap();
        let entrypoint = worker.join("index.ts");
        let probed = usable(&worker);
        let keep = hex_key(5);
        let old = hex_key(6);
        for key in [&keep, &old] {
            let dir = probed.path.join(key);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.bundle.mjs"), b"x").unwrap();
        }
        let bundle = published_bundle(&probed, &entrypoint, &keep).unwrap();
        assert!(bundle.path.ends_with("index.bundle.mjs"));
        assert!(probed.path.join(&keep).exists());
        assert!(!probed.path.join(&old).exists(), "the old key is pruned");
    }

    /// EDG-14: a fake `deno` executable for the retry tests. `info` answers
    /// with a valid two-module graph for the WORKER entrypoint and with a
    /// CLEAN single-module graph for the fallback OUTPUT file
    /// (`index.bundle.mjs` — a fully-resolved single file with no
    /// surviving `file:` code dependency, the shape the amendment-2 rule
    /// accepts); `bundle` fails its first `fail_bundle_attempts` runs with
    /// the esbuild fetch error (the minimal-fallback trigger) and counts
    /// every `bundle` attempt in `root/bundle-attempts`, so a retry is
    /// observable.
    #[cfg(unix)]
    fn write_fake_deno(
        root: &Path,
        worker: &Path,
        entry: &Path,
        fail_bundle_attempts: u32,
    ) -> PathBuf {
        let lib = worker.join("lib.ts");
        let state = root.join("bundle-attempts");
        let graph = serde_json::json!({
            "roots": [format!("file://{}", entry.display())],
            "modules": [
                {
                    "specifier": format!("file://{}", entry.display()),
                    "local": entry,
                    "dependencies": [
                        {"code": {"specifier": format!("file://{}", lib.display())}}
                    ]
                },
                {
                    "specifier": format!("file://{}", lib.display()),
                    "local": lib,
                    "dependencies": []
                }
            ]
        });
        let output_graph = serde_json::json!({
            "roots": ["file://./index.bundle.mjs"],
            "modules": [
                {
                    "specifier": "file://./index.bundle.mjs",
                    "local": "index.bundle.mjs",
                    "dependencies": []
                }
            ]
        });
        let script = format!(
            r#"#!/bin/sh
STATE='{state}'
FAILS={fails}
n=$(cat "$STATE" 2>/dev/null || printf 0)
if [ "$1" = "info" ]; then
  name=$(basename "$3")
  if [ "$name" = "index.bundle.mjs" ]; then
    printf '%s' '{output_graph}'
    exit 0
  fi
  printf '%s' '{graph}'
  exit 0
fi
n=$((n + 1))
printf '%s' "$n" > "$STATE"
out=
prev=
for a in "$@"; do
  if [ "$prev" = "--output" ]; then out="$a"; fi
  prev="$a"
done
if [ "$n" -le "$FAILS" ]; then
  printf 'error: Failed loading https://registry.npmjs.org/@esbuild/darwin-arm64 for package "@esbuild/darwin-arm64"\nCaused by:\n    client error (Connect)\n' 1>&2
  exit 1
fi
printf 'var recovered = true;\n' > "$out"
exit 0
"#,
            state = state.display(),
            fails = fail_bundle_attempts,
            graph = graph,
            output_graph = output_graph,
        );
        let fake = root.join("fake-deno");
        write_script(&fake, &script);
        fake
    }

    // EDG-14: a transient esbuild fetch failure (the fallback trigger)
    // recovers on the single bounded retry: the bundle is the real
    // `deno bundle` output and the command ran exactly twice.
    #[cfg(unix)]
    #[test]
    fn bundle_retries_once_after_transient_esbuild_fetch_failure() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let entry = worker.join("index.ts");
        let state = root.path().join("bundle-attempts");
        let fake = write_fake_deno(root.path(), &worker, &entry, 1);
        let output_dir = root.path().join("out");
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());

        let bundle = bundler
            .bundle_entrypoint(&worker, &entry, &output_dir)
            .expect("a transient esbuild failure must recover on the single retry");
        assert_eq!(
            std::fs::read_to_string(Path::new(&bundle.path)).unwrap(),
            "var recovered = true;\n",
            "the retry must produce the real bundle, not the fallback"
        );
        assert_eq!(
            std::fs::read_to_string(&state).unwrap(),
            "2",
            "the bundle command must run exactly twice (first attempt fails, retry wins)"
        );
    }

    // EDG-14: a persistent esbuild failure (retry fails too) still keeps the
    // minimal relative-module fallback, reached only after the single retry.
    #[cfg(unix)]
    #[test]
    fn bundle_falls_back_after_retry_still_fails() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let entry = worker.join("index.ts");
        let state = root.path().join("bundle-attempts");
        let fake = write_fake_deno(root.path(), &worker, &entry, 99);
        let output_dir = root.path().join("out");
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());

        let bundle = bundler
            .bundle_entrypoint(&worker, &entry, &output_dir)
            .expect("a persistent esbuild failure must keep the minimal fallback");
        let source = std::fs::read_to_string(Path::new(&bundle.path)).unwrap();
        assert!(
            source.starts_with("// Generated by EdgeR's minimal relative-module bundler fallback."),
            "the persistent failure must produce the fallback bundle: {source}"
        );
        assert!(
            source.contains("const message = 'ok';"),
            "the fallback keeps the relative module bodies: {source}"
        );
        assert_eq!(
            std::fs::read_to_string(&state).unwrap(),
            "2",
            "the fallback must be reached only after the single retry"
        );
    }

    // EDG-30 (amendment 1): the fallback-output graph rule — a `file:`
    // CODE dependency whose target is present in the graph with an
    // `error` field (the real `deno info` shape for a surviving relative
    // import) refuses the output, citing the target specifier.
    #[test]
    fn fallback_graph_refuses_errored_file_dependency() {
        let bundle = "file:///staging/index.bundle.mjs";
        let target = "file:///staging/assets/chunk.js";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "size": 52,
                    "mediaType": "Mjs",
                    "specifier": bundle,
                    "dependencies": [
                        {
                            "specifier": "./assets/chunk.js",
                            "code": {
                                "specifier": target,
                                "span": {
                                    "start": {"line": 0, "character": 26},
                                    "end": {"line": 0, "character": 34}
                                }
                            },
                            "isDynamic": true
                        }
                    ]
                },
                {
                    "specifier": target,
                    "error": format!("Module not found \"{target}\".")
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some(target.to_string()),
            "a code edge to an errored file: module refuses the output"
        );
    }

    // EDG-30 (amendment 2): a `file:` CODE dependency whose target is
    // PRESENT in the graph with no error — the relocation case, where the
    // staging dir is one level deeper than the per-process dir the bundle
    // is finally materialized in, so a `../../x.js` that resolves from the
    // staging dir can point outside the worker from the final dir — still
    // refuses the output: a correct fallback embeds every relative module,
    // so the rule no longer depends on the inspection directory.
    #[test]
    fn fallback_graph_refuses_existing_file_dependency() {
        let bundle = "file:///staging/index.bundle.mjs";
        let target = "file:///worker/x.js";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "size": 52,
                    "mediaType": "Mjs",
                    "specifier": bundle,
                    "dependencies": [
                        {
                            "specifier": "../../x.js",
                            "code": {
                                "specifier": target,
                                "span": {
                                    "start": {"line": 0, "character": 26},
                                    "end": {"line": 0, "character": 34}
                                }
                            },
                            "isDynamic": true
                        }
                    ]
                },
                {
                    "kind": "esm",
                    "local": "/worker/x.js",
                    "size": 10,
                    "mediaType": "Js",
                    "specifier": target
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some(target.to_string()),
            "a surviving file: code dependency refuses the output even when the target exists and resolves"
        );
    }

    // EDG-30 (amendment 2): a CODE edge whose target is the output file
    // ITSELF (the graph root) is the one `file:` target the rule allows —
    // the output is accepted.
    #[test]
    fn fallback_graph_accepts_code_edge_to_the_output_root() {
        let bundle = "file:///staging/index.bundle.mjs";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "local": "/staging/index.bundle.mjs",
                    "dependencies": [
                        {"code": {"specifier": bundle}}
                    ]
                }
            ]
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None,
            "a code edge back to the output file itself (the root) does not refuse the output"
        );
    }

    // EDG-30 (amendment 1): a `file:` CODE dependency whose target is
    // absent from the graph entirely refuses the output.
    #[test]
    fn fallback_graph_refuses_missing_file_dependency() {
        let bundle = "file:///staging/index.bundle.mjs";
        let target = "file:///staging/x.js";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "local": "/staging/index.bundle.mjs",
                    "dependencies": [
                        {"code": {"specifier": target}}
                    ]
                }
            ]
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some(target.to_string()),
            "a code edge to an absent file: module refuses the output"
        );
    }

    // EDG-30 (amendment 1) / D29: a type-only edge (a `type` dependency,
    // no `code`) to an errored or missing `file:` target never counts —
    // the bundle drops type-only imports, so the output is accepted.
    #[test]
    fn fallback_graph_ignores_type_only_edges() {
        let bundle = "file:///staging/index.bundle.mjs";
        let target = "file:///outside/types/index";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "mediaType": "Mjs",
                    "specifier": bundle,
                    "dependencies": [
                        {
                            "specifier": "../outside/types/index",
                            "type": {
                                "specifier": target,
                                "span": {
                                    "start": {"line": 0, "character": 18},
                                    "end": {"line": 0, "character": 34}
                                }
                            }
                        }
                    ]
                },
                {
                    "specifier": target,
                    "error": format!("Module not found \"{target}\".")
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None,
            "a type-only edge never counts (D29)"
        );
    }

    // EDG-30 (amendment 3): the refusal rule applies ONLY to the modules
    // reachable from the roots by CODE edges. The reviewer's fixture in
    // fixed JSON: the root references `types.js` through a type edge only
    // (a JSDoc `typeof import('types').v` mapped by the import map), and
    // `types.js` re-exports from `helper.js` through a CODE edge. The
    // subgraph never executes, so the output is ACCEPTED.
    #[test]
    fn fallback_graph_accepts_type_reachable_subgraph() {
        let bundle = "file:///staging/index.bundle.mjs";
        let types = "file:///staging/types.js";
        let helper = "file:///staging/helper.js";
        let graph = serde_json::json!({
            "version": 1,
            "roots": [bundle],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "size": 266,
                    "mediaType": "Mjs",
                    "specifier": bundle,
                    "dependencies": [
                        {
                            "specifier": "types",
                            "type": {
                                "specifier": types,
                                "span": {
                                    "start": {"line": 3, "character": 25},
                                    "end": {"line": 3, "character": 32}
                                }
                            }
                        }
                    ]
                },
                {
                    "kind": "esm",
                    "local": "/staging/types.js",
                    "size": 33,
                    "mediaType": "JavaScript",
                    "specifier": types,
                    "dependencies": [
                        {
                            "specifier": "./helper.js",
                            "code": {
                                "specifier": helper,
                                "span": {
                                    "start": {"line": 0, "character": 18},
                                    "end": {"line": 0, "character": 31}
                                }
                            }
                        }
                    ]
                },
                {
                    "kind": "esm",
                    "local": "/staging/helper.js",
                    "size": 18,
                    "mediaType": "JavaScript",
                    "specifier": helper
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None,
            "a subgraph reachable only by a type edge never executes: its code edges do not count"
        );
    }

    // EDG-30 (amendment 3): the code-edge search LEADS THROUGH remote
    // modules — a code edge from the root to a remote module makes that
    // module count — but the current rule for remotes is kept: the refusal
    // rule only counts code edges that originate in a `file:` module, so a
    // `file:` code dependency OF the reached remote module is NOT refused
    // (exactly as before amendment 3, when every `file:` module was
    // iterated and every non-`file:` module skipped).
    #[test]
    fn fallback_graph_ignores_file_dependency_of_reached_remote_module() {
        let bundle = "file:///staging/index.bundle.mjs";
        let remote = "https://example.test/remote.js";
        let helper = "file:///staging/helper.js";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "mediaType": "Mjs",
                    "specifier": bundle,
                    "dependencies": [
                        {"code": {"specifier": remote}}
                    ]
                },
                {
                    "kind": "esm",
                    "specifier": remote,
                    "dependencies": [
                        {"code": {"specifier": helper}}
                    ]
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None,
            "a code edge that originates in a non-file: (remote) module keeps the previous behavior: not refused"
        );
    }

    // EDG-30 (amendment 1): a CODE dependency on a `npm:` target that
    // carries an `error` does NOT refuse the fallback — the previous
    // behavior for non-`file:` targets is kept.
    #[test]
    fn fallback_graph_ignores_npm_dependency_error() {
        let bundle = "file:///staging/index.bundle.mjs";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "local": "/staging/index.bundle.mjs",
                    "dependencies": [
                        {"code": {"specifier": "npm:lib@1.0.0"}}
                    ]
                },
                {
                    "specifier": "npm:lib@1.0.0",
                    "error": "error: failed to download https://registry.npmjs.org/lib"
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None,
            "an errored npm: target keeps the previous behavior"
        );
    }

    // EDG-30 (amendment 1): a clean graph (only the root module, no
    // dependencies) accepts the output — the fully-resolved fallback.
    #[test]
    fn fallback_graph_accepts_clean_graph() {
        let graph = serde_json::json!({
            "version": 1,
            "roots": ["file:///staging/index.bundle.mjs"],
            "modules": [
                {
                    "kind": "esm",
                    "local": "/staging/index.bundle.mjs",
                    "size": 110,
                    "mediaType": "Mjs",
                    "specifier": "file:///staging/index.bundle.mjs"
                }
            ],
            "redirects": {},
            "npmPackages": {}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            None
        );
        // A graph that could not be parsed keeps the previous behavior.
        assert_eq!(first_surviving_fallback_file_dependency(b"not json"), None);
    }

    // EDG-30 (amendment 1): the output file ITSELF (a root `file:` module)
    // with an `error` field — e.g. a SyntaxError in the generated file —
    // refuses the output, citing the root specifier.
    #[test]
    fn fallback_graph_refuses_broken_root_module() {
        let bundle = "file:///staging/index.bundle.mjs";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "error": "SyntaxError: Expression expected\n  |\n1 | const p = import(.\n    at file:///staging/index.bundle.mjs"
                }
            ]
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some(bundle.to_string()),
            "a broken output file (SyntaxError in the root) refuses the output"
        );
    }

    // EDG-30 (amendment 1): redirects are followed — a code edge whose
    // target is redirected to a missing `file:` module refuses the output,
    // citing the FINAL target.
    #[test]
    fn fallback_graph_follows_redirects_to_missing_target() {
        let bundle = "file:///staging/index.bundle.mjs";
        let from = "file:///staging/old.js";
        let to = "file:///staging/new.js";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "local": "/staging/index.bundle.mjs",
                    "dependencies": [
                        {"code": {"specifier": from}}
                    ]
                }
            ],
            "redirects": {from: to}
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some(to.to_string()),
            "a redirected code edge to a missing file: module refuses the output"
        );
    }

    // EDG-30 (amendment 1): the FIRST problematic specifier in graph order
    // is cited.
    #[test]
    fn fallback_graph_cites_the_first_problem_in_order() {
        let bundle = "file:///staging/index.bundle.mjs";
        let graph = serde_json::json!({
            "roots": [bundle],
            "modules": [
                {
                    "specifier": bundle,
                    "local": "/staging/index.bundle.mjs",
                    "dependencies": [
                        {"code": {"specifier": "file:///staging/two.js"}},
                        {"code": {"specifier": "file:///staging/one.js"}}
                    ]
                }
            ]
        });
        assert_eq!(
            first_surviving_fallback_file_dependency(graph.to_string().as_bytes()),
            Some("file:///staging/two.js".to_string())
        );
    }

    // EDG-30 (amendment 1): the `deno info` status-error rule — a
    // non-zero exit that names a `file:` module refuses the output (citing
    // the specifier); a non-zero exit without a `file:` mention (remote /
    // `npm:` / `jsr:` or environment) keeps the previous behavior.
    #[cfg(unix)]
    #[test]
    fn fallback_output_status_error_refuses_only_file_causes() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("index.bundle.mjs"), "// bundle\n").unwrap();
        let output_path = out.join("index.bundle.mjs");

        let file_cause = root.path().join("deno-file-cause");
        write_script(
            &file_cause,
            "#!/bin/sh\nprintf 'error: Module not found \"file:///staging/x.js\" (imported from \"file:///staging/index.bundle.mjs\")\\n' 1>&2\nexit 1\n",
        );
        let err =
            validate_fallback_output(&file_cause.to_string_lossy(), &output_path, &test_run())
                .expect_err("a non-zero deno info naming a file: module refuses the output");
        assert_eq!(err.code, "DENO_BUNDLE_FALLBACK_GRAPH");
        assert!(
            err.message.contains("file:///staging/x.js"),
            "the failing file: specifier is cited: {err}"
        );

        let remote_cause = root.path().join("deno-remote-cause");
        write_script(
            &remote_cause,
            "#!/bin/sh\nprintf 'error: Failed to download https://registry.npmjs.org/lib\\n' 1>&2\nexit 1\n",
        );
        validate_fallback_output(&remote_cause.to_string_lossy(), &output_path, &test_run())
            .expect("a non-file: deno info failure keeps the previous behavior (served)");
    }

    // EDG-30: the origin signal — a persistent registry failure produces the
    // minimal fallback bundle with `cacheable = false`.
    #[cfg(unix)]
    #[test]
    fn bundle_entrypoint_origin_flags_the_fallback_as_uncacheable() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let entry = worker.join("index.ts");
        let fake = write_fake_deno(root.path(), &worker, &entry, 99);
        let output_dir = root.path().join("out");
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());

        let (bundle, cacheable) = bundler
            .bundle_entrypoint_origin(&worker, &entry, &output_dir, &test_run())
            .expect("a persistent esbuild failure keeps the minimal fallback");
        assert!(
            !cacheable,
            "the fallback bundle must be flagged as not cacheable"
        );
        assert!(
            std::fs::read_to_string(Path::new(&bundle.path))
                .unwrap()
                .starts_with("// Generated by EdgeR's minimal relative-module bundler fallback."),
            "the not-cacheable result is the fallback bundle"
        );
    }

    // EDG-30: the origin signal — a recovered REAL `deno bundle` output is
    // flagged `cacheable = true`.
    #[cfg(unix)]
    #[test]
    fn bundle_entrypoint_origin_flags_the_real_bundle_as_cacheable() {
        let root = tempfile::tempdir().unwrap();
        let worker = write_worker_fixture(root.path());
        let entry = worker.join("index.ts");
        let fake = write_fake_deno(root.path(), &worker, &entry, 1);
        let output_dir = root.path().join("out");
        let bundler = DenoCliBundler::new(fake.to_string_lossy().into_owned());

        let (bundle, cacheable) = bundler
            .bundle_entrypoint_origin(&worker, &entry, &output_dir, &test_run())
            .expect("a transient esbuild failure recovers on the single retry");
        assert!(
            cacheable,
            "the real `deno bundle` output must be flagged as cacheable"
        );
        assert_eq!(
            std::fs::read_to_string(Path::new(&bundle.path)).unwrap(),
            "var recovered = true;\n",
            "the flagged-cacheable result is the real bundle, not the fallback"
        );
    }
}
