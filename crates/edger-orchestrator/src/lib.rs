//! edger-orchestrator — HTTP server, routing, auth, and worker dispatch.
// Rust 1.99 clippy `double_must_use` rejects the `#[must_use]` that
// `async_trait` attributes to the generated `JwksSource` methods (a boxed
// `Future` is already considered `#[must_use]`). Lint suppression only —
// no code generation changes.
#![allow(clippy::double_must_use)]

pub mod access_stats;
pub mod admin_api;
pub mod admin_cli;
#[cfg(test)]
mod admin_cli_tests;
pub mod api_keys;
mod app_env;
mod app_secret_versions;
#[cfg(test)]
mod app_secret_versions_tests;
pub mod app_secrets;
mod app_secrets_file;
mod apps_origin;
pub mod auth;
pub mod boot_wait;
pub mod cli_args;
pub mod compression;
mod conditional;
pub mod console_auth;
pub mod cron;
mod cron_expression;
pub mod deno_cache_cleanup;
#[cfg(test)]
mod deno_cache_cleanup_tests;
pub mod deploy;
pub mod deployments;
#[cfg(test)]
mod deployments_tests;
#[cfg(test)]
#[path = "../tests/support/edger_port.rs"]
mod edger_port;
pub mod egress_database;
pub mod egress_guard;
pub mod egress_wasm_bridge;
pub mod external_secrets;
pub mod handover;
pub mod instance;
pub mod interrupted_swaps;
#[cfg(test)]
mod interrupted_swaps_tests;
pub mod interrupted_uploads;
#[cfg(test)]
mod interrupted_uploads_tests;
mod isolated_origin;
mod js_engine;
mod key_rate_limit;
pub mod known_secrets;
pub mod leader_forward;
pub mod leadership;
pub mod log_writer;
pub mod managed_database_config;
pub mod managed_database_egress;
pub mod managed_database_isolate;
pub mod manifest_index_stub;
pub mod manifest_loader;
pub mod mcp_http;
pub mod metrics;
pub mod observability;
pub mod oidc;
pub mod old_versions;
pub mod operational_log;
pub mod pipeline;
pub mod rate_limit;
mod request_host;
pub mod router;
pub mod routing_policy;
pub mod saved_output;
pub mod security;
pub mod server;
mod service_worker;
mod shared_origin;
pub mod spare;
pub mod sqld_admin;
pub mod sqld_backup;
pub mod sqld_managed_config;
pub mod sqld_provision;
pub mod sqld_registry;
pub mod sqld_signer;
mod sqlite_store;
pub mod sse_broker;
pub mod sse_directive;
pub mod state_export;
mod state_file;
pub mod tenant_identity;
pub mod tracing_init;
#[cfg(test)]
mod undo_tests;
pub mod websocket;
pub(crate) use edger_isolation::version_dir;
#[cfg(test)]
mod version_dir_tests;
pub mod wire;
pub mod worker_errors;
mod workerd_backup;
pub mod workerd_data;

pub use admin_api::router as admin_router;
pub use api_keys::{ApiKeyService, API_KEY_PREFIX};
pub use app_secrets::{
    load_master_key_file, AppSecretMeta, AppSecretVault, MAX_SECRET_VALUE_BYTES,
};
pub use auth::{extract_api_key, ControlAuth, ControlAuthConfig};
pub use console_auth::{load_seed_password, ConsoleAuthService, LoginLimiter, SESSION_PREFIX};
pub use cron::{
    CronJobInfo, CronJobState, CronJobsSnapshot, CronMetrics, CronScheduler, CronSchedulerConfig,
    WallClock, JOB_EVENTS_CAPACITY,
};
pub use deploy::{
    install_worker_from_zip, prewarm_min_process_workers, rescan_workers,
    rescan_workers_and_prewarm, rescan_workers_and_prewarm_with_events, InstalledWorker,
    RescanReport, MAX_DEPLOY_PACKAGE_BYTES,
};
pub use egress_database::{EgressDatabaseGrant, EgressDatabaseGrantError};
pub use egress_guard::{
    EgressGuard, EgressGuardConfig, EgressOutcome, EgressResolver, EgressWorkerContext,
    SystemEgressResolver, EGRESS_GUARD_HOST, MAX_REDIRECTS,
};
pub use egress_wasm_bridge::{
    assemble_wasm_isolate, assemble_wasm_isolate_with_database, EgressWasmBridge,
};
pub use js_engine::{absolute_program, JsEngine};
pub use manifest_index_stub::{
    versions_to_retire, ManifestEntry, ManifestIndex, ReservedHosts, RetentionCandidate,
};
pub use manifest_loader::{
    clear_persisted_routing_policy, discover_worker_dirs, load_manifests_at_boot,
    load_manifests_at_boot_with_engine, load_manifests_from_dirs, load_manifests_from_roots,
    parse_runtime_worker_dirs, persist_routing_policy,
};
pub use metrics::{egress_metrics_prometheus, pool_metrics_prometheus, EgressMetrics};
pub use oidc::{JwksSource, OidcConfig, OidcDiscovery, OidcError, OidcValidator};
pub use pipeline::{build_pipeline, OrchestratorState};
pub use router::{
    resolve_host_route, resolve_route, PathParser, PluginRef, ReservedPath, ResolvedRoute,
};
pub use routing_policy::{parse_routing_policy, RoutingPolicy, RoutingTraffic, TenantAccess};
pub use security::validate_admin_mutation_security;
pub use server::{
    bind_ip_from_env, parse_bind_ip, parse_bind_os, port_from_env, router, serve, ServerConfig,
    ServerState,
};
pub use tracing_init::{init_tracing_from_env, TracingInitConfig};

pub use wire::{
    axum_to_serialized, axum_to_serialized_with_limit, serialized_to_axum, MAX_BODY_BYTES,
};
