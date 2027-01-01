//! Which engine runs the JS apps of this installation (EDG-152).

use edger_core::{parse_worker_config, IsolationError, WorkerManifest, WorkerRef};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use edger_isolation::workerd::{
    check_workerd_app, has_wrangler_file, runs_on_workerd, WorkerdFiles,
};

use crate::deploy::has_pending_release;

/// Requests that a version serves at once on workerd when its manifest does not
/// say. There they share one process, so a slot costs little; with Deno each one
/// is a process, and the default is 1.
const WORKERD_MAX_PROCESSES: usize = 32;

/// One for the whole installation, read once at boot, and never a choice of an
/// app. A static SPA and a WASM app run the same way with any of them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsEngine {
    /// The persistent Deno process.
    #[default]
    Deno,
    /// One Deno process per request: an emergency fallback.
    Bridge,
    /// workerd, for apps built for Cloudflare Workers. Experimental.
    Workerd,
}

impl JsEngine {
    /// `EDGER_JS_RUNTIME`; any other value warns and is the default.
    pub fn from_env() -> Self {
        let Some(value) = std::env::var_os("EDGER_JS_RUNTIME") else {
            return Self::default();
        };
        let value = value.to_string_lossy();
        Self::parse(&value).unwrap_or_else(|| {
            tracing::warn!(
                var = "EDGER_JS_RUNTIME",
                value = ?edger_isolation::shortened(&value),
                "invalid value (expected deno, bridge or workerd); using the default (deno)"
            );
            Self::default()
        })
    }

    /// `None` for a value that is none of the engines.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            // The image and the chart have always set `process`.
            "" | "deno" | "process" => Some(Self::Deno),
            "bridge" => Some(Self::Bridge),
            "workerd" => Some(Self::Workerd),
            _ => None,
        }
    }

    /// Whether this engine reads the version as an app of Cloudflare Workers.
    pub(crate) fn uses_wrangler_config(self, worker: &WorkerRef) -> bool {
        self == Self::Workerd && runs_on_workerd(&worker.kind)
    }

    /// (EDG-152) A version with a wrangler configuration is an app of Cloudflare
    /// Workers unless its manifest declares a kind or an entrypoint: nothing is
    /// inferred from an `index.*` or from `package.json`, as the load just did.
    pub(crate) fn settle_kind(
        self,
        worker_dir: &Path,
        declares_what_runs: bool,
        manifest: &mut WorkerManifest,
    ) {
        // (EDG-165) A declared place counts even when nothing is there: the check
        // then says so, and nothing else of the package is taken for the app.
        let has_config = manifest.wrangler_config.is_some() || has_wrangler_file(worker_dir);
        if self == Self::Workerd && !declares_what_runs && has_config {
            manifest.kind = Some("fetch".into());
            manifest.entrypoint = None;
        }
    }

    /// Refuse a version that this engine cannot run. While its `release` did
    /// not run, a missing file is not a refusal: the command may create it.
    pub(crate) fn refuse_unsupported(self, worker: &WorkerRef) -> Result<(), IsolationError> {
        self.read_app(worker).map(|_| ())
    }

    /// What the index has to know of a version and its manifest does not say:
    /// the limits in effect, which the pool and the console read there, and the
    /// secrets that it asks for.
    pub(crate) fn complete(self, worker: &mut WorkerRef, manifest: &WorkerManifest) {
        if !self.uses_wrangler_config(worker) {
            return;
        }
        let config = parse_worker_config(&WorkerManifest {
            // An app without a `ttl` is a permanent one. The default depends on
            // a kind or an entrypoint, which the wrangler file makes needless.
            kind: manifest.kind.clone().or_else(|| Some("fetch".into())),
            max_processes: manifest
                .max_processes
                .or(manifest.concurrency)
                .or(Some(WORKERD_MAX_PROCESSES)),
            ..manifest.clone()
        });
        worker.config.ttl_ms = config.ttl_ms;
        worker.config.max_processes = config.max_processes;
        worker.config.concurrency = config.concurrency;
        worker.config.min_processes = config.min_processes;
        self.read_secrets(worker);
        self.read_data(worker);
    }

    /// The secrets of the version as its files are now: an instance that takes
    /// over compares them. A version that cannot be read does not start, and
    /// keeps what was known.
    pub(crate) fn read_secrets(self, worker: &mut WorkerRef) {
        if let Ok(Some(app)) = self.read_app(worker) {
            worker.config.workerd_secrets = app.secrets;
        }
    }

    /// (EDG-153) What the version keeps, as its files are now.
    pub(crate) fn read_data(self, worker: &mut WorkerRef) {
        if let Ok(Some(app)) = self.read_app(worker) {
            worker.config.workerd_data = app.data_use();
        }
    }

    /// (EDG-140) The file that starts the version, absolute, when it can run.
    pub(crate) fn main_file(self, worker: &WorkerRef) -> Option<PathBuf> {
        let app = self.read_app(worker).ok()??;
        Some(app.main_place().to_path_buf())
    }

    /// (EDG-221) The migrations that `worker`, whose files are in `worker.dir`,
    /// would apply to the data that the app has in `state_root`.
    pub(crate) fn database_changes(
        self,
        worker: &WorkerRef,
        state_root: &Path,
    ) -> Vec<edger_isolation::workerd::DatabaseChange> {
        let Ok(Some(app)) = self.read_app(worker) else {
            return Vec::new();
        };
        app.database_changes(state_root, worker.namespace.as_deref(), &worker.name)
    }

    fn read_app(
        self,
        worker: &WorkerRef,
    ) -> Result<Option<edger_isolation::workerd::WorkerdApp>, IsolationError> {
        if !self.uses_wrangler_config(worker) {
            return Ok(None);
        }
        let files = if has_pending_release(worker) {
            WorkerdFiles::BeforeRelease
        } else {
            WorkerdFiles::Present
        };
        check_workerd_app(&worker.dir, &worker.kind, &worker.config, files)
    }
}

/// Where `program` is, looked for in the directories of `path` when it is only
/// a name. workerd starts without the environment of EdgeR, `PATH` included, and
/// in another directory, so neither a name nor a relative path would find it.
/// What is not found stays as it is, for the error to name it.
pub fn absolute_program(program: &Path, path: &OsStr) -> PathBuf {
    if program.components().count() > 1 {
        return std::path::absolute(program).unwrap_or_else(|_| program.to_owned());
    }
    std::env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(program))
        .find(|candidate| {
            // As a shell does: a file that cannot run does not hide the next one.
            std::fs::metadata(candidate)
                .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| program.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_engines_are_accepted() {
        for (value, engine) in [
            ("", Some(JsEngine::Deno)),
            ("deno", Some(JsEngine::Deno)),
            ("process", Some(JsEngine::Deno)),
            (" Bridge ", Some(JsEngine::Bridge)),
            ("workerd", Some(JsEngine::Workerd)),
            ("WORKERD", Some(JsEngine::Workerd)),
            ("node", None),
            ("workerd2", None),
        ] {
            assert_eq!(JsEngine::parse(value), engine, "{value:?}");
        }
        assert_eq!(JsEngine::default(), JsEngine::Deno);
    }

    #[test]
    fn a_program_is_found_without_the_path_of_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, third] = ["1", "2", "3"].map(|name| dir.path().join(name));
        for directory in [&first, &second, &third] {
            std::fs::create_dir(directory).unwrap();
        }
        // Neither a directory with the name of the program nor a file that
        // cannot run is the program.
        std::fs::create_dir(first.join("engine")).unwrap();
        for (directory, mode) in [(&second, 0o644), (&third, 0o755)] {
            let file = directory.join("engine");
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([Path::new("relative"), &first, &second, &third]).unwrap();
        let found = |program: &str| absolute_program(Path::new(program), &path);

        assert_eq!(found("engine"), third.join("engine"));
        assert_eq!(found("missing"), Path::new("missing"));
        assert_eq!(found("/opt/engine"), Path::new("/opt/engine"));
        let here = std::env::current_dir().unwrap();
        assert_eq!(found("bin/engine"), here.join("bin/engine"));
    }
}
