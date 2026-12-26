//! Isolation-layer errors (maps from edger-core wire/domain errors).

use edger_core::IsolationError as CoreIsolationError;

/// The error of a request whose process was killed for its memory.
pub const MEMORY_LIMIT_CODE: &str = "WORKER_MEMORY_LIMIT";
/// The same, inside EdgeR, when the limit was the container's: it says nothing
/// about the app, so the pool does not count it in the circuit breaker. The
/// HTTP answer has [`MEMORY_LIMIT_CODE`] for both.
pub const CONTAINER_MEMORY_CODE: &str = "WORKER_MEMORY_LIMIT_CONTAINER";

/// The version directory has a symbolic link that leaves it, or cannot be
/// checked for one.
pub const OUTSIDE_SYMLINK_CODE: &str = "WORKER_SYMLINK_OUTSIDE";

/// How the message of a paused bundle starts. No other bundle error starts so:
/// the one of the limit itself starts with "bundling".
pub(crate) const BUNDLE_PAUSE_PREFIX: &str = "bundle paused for ";

/// Whether an error is the answer of a bundle paused for a limit it reached
/// before (EDG-110). It has the code of that limit, but nothing was tried, so
/// the pool does not count it in the circuit breaker.
pub fn is_bundle_pause(err: &CoreIsolationError) -> bool {
    ["DENO_BUNDLE_TIMEOUT", "DENO_BUNDLE_MEMORY"].contains(&err.code.as_str())
        && err.message.starts_with(BUNDLE_PAUSE_PREFIX)
}

/// Backend-specific isolation errors for mock and future embedders.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum IsolationBackendError {
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("memory exceeded: {0}")]
    MemoryExceeded(String),
    #[error("module load: {0}")]
    ModuleLoad(String),
    #[error("wire: {0}")]
    Wire(String),
    #[error("internal: {0}")]
    Internal(String),
}

impl IsolationBackendError {
    pub fn into_core(self) -> CoreIsolationError {
        let (code, message) = match self {
            Self::Timeout(m) => ("TIMEOUT", m),
            Self::MemoryExceeded(m) => ("MEMORY_EXCEEDED", m),
            Self::ModuleLoad(m) => ("MODULE_LOAD", m),
            Self::Wire(m) => ("WIRE", m),
            Self::Internal(m) => ("INTERNAL", m),
        };
        CoreIsolationError::new(code, message)
    }
}

impl From<edger_core::CoreError> for IsolationBackendError {
    fn from(err: edger_core::CoreError) -> Self {
        Self::Wire(err.message)
    }
}
