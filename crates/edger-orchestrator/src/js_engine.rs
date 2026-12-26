//! Which engine runs the JS apps of this installation (EDG-152).

use edger_core::{IsolationError, WorkerRef};
use edger_isolation::workerd::{check_workerd_app, runs_on_workerd, WorkerdFiles};

use crate::deploy::has_pending_release;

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
            "" | "deno" => Some(Self::Deno),
            "bridge" => Some(Self::Bridge),
            "workerd" => Some(Self::Workerd),
            _ => None,
        }
    }

    /// Whether this engine reads the version as an app of Cloudflare Workers.
    pub(crate) fn uses_wrangler_config(self, worker: &WorkerRef) -> bool {
        self == Self::Workerd && runs_on_workerd(&worker.kind)
    }

    /// Refuse a version that this engine cannot run. While its `release` did
    /// not run, a missing file is not a refusal: the command may create it.
    pub(crate) fn refuse_unsupported(self, worker: &WorkerRef) -> Result<(), IsolationError> {
        self.read_app(worker).map(|_| ())
    }

    /// The index knows the secrets of a version, wherever it declares them: an
    /// instance that takes over compares them, and the console lists them. A
    /// version that cannot be read stays as declared, and does not start.
    pub(crate) fn complete(self, worker: &mut WorkerRef) {
        if let Ok(Some(app)) = self.read_app(worker) {
            worker.config.secrets = app.secrets;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_engines_are_accepted() {
        for (value, engine) in [
            ("", Some(JsEngine::Deno)),
            ("deno", Some(JsEngine::Deno)),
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
}
