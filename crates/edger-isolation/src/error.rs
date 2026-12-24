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
