//! edger-isolation — execution backends (mock, deno, wasm).
//!
//! Depends only on `edger-core`. Real embedders added behind feature flags:
//! - `cargo check -p edger-isolation --features deno` — DenoIsolate skeleton
//! - `cargo check -p edger-isolation --features wasm` — WasmIsolate skeleton

pub mod backend;
#[cfg(any(feature = "deno", feature = "multiproc"))]
pub mod cgroup;
#[cfg(any(test, feature = "deno", feature = "multiproc"))]
mod deno_network;
#[cfg(any(test, feature = "multiproc"))]
mod deno_sandbox_policy;
#[cfg(feature = "multiproc")]
pub mod egress;
pub mod error;
pub mod fullstack;
pub mod guard_env;
pub mod isolate;
pub mod kinds;
#[cfg(any(feature = "deno", feature = "multiproc"))]
mod lifetime;
pub mod limits;
#[cfg(feature = "multiproc")]
pub mod memory_guard;
pub mod mock;
#[cfg(feature = "multiproc")]
mod once;
#[cfg(any(feature = "deno", feature = "multiproc"))]
mod oom;
mod outside_links;
pub mod precompress;
mod quoted;
pub mod static_spa;
#[cfg(all(test, unix, any(feature = "deno", feature = "multiproc")))]
#[path = "../tests/support/test_script.rs"]
mod test_script;
#[cfg(unix)]
pub mod version_dir;
pub mod wire;
#[cfg(feature = "multiproc")]
pub mod workerd;

#[cfg(any(feature = "deno", feature = "multiproc"))]
#[path = "deno/bundle.rs"]
mod deno_bundle;

#[cfg(any(feature = "deno", feature = "multiproc"))]
pub use deno_bundle::{
    bundle_cache_stats, deno_version_for_candidates, entry_needs_bundle, fingerprint_worker_dir,
    worker_bundle_key, BundleCacheStats, BundleEntry, BundleFormat, DenoCliBundler, ModuleBundle,
    ModuleBundler, BUNDLE_CACHE_DIR,
};

#[cfg(feature = "deno")]
pub mod deno;

#[cfg(feature = "multiproc")]
pub mod multiproc;

#[cfg(feature = "wasm")]
pub mod wasm;

pub use backend::{create_isolate, IsolationBackend};
#[cfg(feature = "multiproc")]
pub use deno_sandbox_policy::{deno_cache_protection_roots, worker_cache_key};
pub use error::{
    is_bundle_pause, IsolationBackendError, CONTAINER_MEMORY_CODE, MEMORY_LIMIT_CODE,
    OUTSIDE_SYMLINK_CODE,
};
pub use fullstack::{
    dispatch_fullstack_buffered, dispatch_fullstack_stream, is_fullstack_host_route,
    prepare_fullstack_request, try_serve_fullstack_asset,
};
pub use isolate::Isolate;
pub use kinds::dispatch_execution;
#[cfg(any(feature = "deno", feature = "multiproc"))]
pub use lifetime::end_processes_with_edger;
pub use limits::{execute_with_limits, CpuTimer, LimitGuard, ResourceLimits};
pub use mock::MockIsolate;
pub use outside_links::refuse_outside_links;
pub use quoted::shortened;
pub use wire::{decode_frame, encode_frame, validate_request};

#[cfg(feature = "deno")]
pub use deno::DenoIsolate;

#[cfg(feature = "multiproc")]
pub use egress::{
    warn_egress_unavailable_once, EgressListenerContext, EgressListenerSink, EgressServeFuture,
    EGRESS_GUARD_HOST,
};
pub use guard_env::{is_reserved_guard_env, EGRESS_HOST_ENV, EGRESS_SOCKET_ENV};

#[cfg(feature = "multiproc")]
pub use memory_guard::{MemoryGuard, MemoryKill, MemoryKillCause, SpareMemory};
#[cfg(feature = "multiproc")]
pub use multiproc::{
    AbandonDrain, ConsoleLogContext, ConsoleLogRecord, ConsoleLogSender, ConsoleStream,
    DenoProcessIsolate, DenoSpawnValidator, DenoWorkerProcess, StreamDetach, StreamDetachBudget,
    StreamDetachStats,
};

#[cfg(feature = "wasm")]
pub use wasm::{WasiConfig, WasmHttpHandler, WasmIsolate};

// Re-export core types for convenience.
pub use edger_core::{ExecutionKind, IsolationError, SerializedRequest, SerializedResponse};
