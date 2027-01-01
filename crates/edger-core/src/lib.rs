//! edger-core: pure vocabulary. No I/O.
//!
//! Leaf crate — manifests, configs, wire formats, traits, errors.
//! Higher crates (`edger-worker`, `edger-isolation`, `edger-orchestrator`) depend on this.
// Rust 1.99 clippy `double_must_use` rejects the `#[must_use]` that
// `async_trait` attributes to the generated `Isolate` methods (a boxed
// `Future` is already considered `#[must_use]`). Lint suppression only —
// no code generation changes.
#![allow(clippy::double_must_use)]

pub mod admin;
pub mod api_key_store;
pub mod auth;
pub mod config;
pub mod egress;
pub mod env_vars;
pub mod error;
pub mod execution;
pub mod hosts;
pub mod isolate;
mod key_rate_limit;
pub mod log_text;
pub mod manifest;
pub mod mcp;
pub mod principal;
pub mod scopes;
pub mod secrets;
pub mod security;
pub mod wire;
pub mod worker_ref;

pub use admin::{
    AdminApiKeyCreatedResponse, AdminApiKeyInfo, AdminApiKeysResponse, AdminCatalogItem,
    AdminCatalogResponse, AdminErrorResponse, AdminMutationResponse, AdminSessionResponse,
    AdminWorkerHealthCheckInfo, AdminWorkerInfo, AdminWorkerLimits, AdminWorkersResponse,
    AppAddress, CreateApiKeyRequest, RotateApiKeyRequest, WorkerOrigin,
    DEFAULT_ROTATION_GRACE_SECS, MAX_ROTATION_GRACE_SECS,
};
pub use api_key_store::{ApiKeyChange, ApiKeyStore, NewApiKey};
pub use auth::{extract_api_key_from_pairs, HeaderPairs};
pub use config::{
    effective_max_body_size_bytes, effective_max_body_size_bytes_usize, ignored_manifest_values,
    infer_execution_kind, parse_duration_string_to_ms, parse_duration_to_ms, parse_size_to_bytes,
    parse_worker_config, EgressSettings, FullstackBasePath, FullstackConfig, IgnoredValue,
    WorkerConfig, WorkerHealthCheckConfig, WorkerWarmupConfig, WorkerdDataUse,
    DEFAULT_MAX_BODY_BYTES,
};
pub use egress::{classify_egress_ip, parse_egress_host, EgressBlock, EgressCidr, EgressHost};
pub use error::{CoreError, IsolationError};
pub use execution::{normalize_fullstack_adapter, ExecutionKind, SUPPORTED_FULLSTACK_ADAPTERS};
pub use hosts::{
    is_dns_name, is_readable_authority, normalize_host_alias, normalize_host_scope,
    principal_can_claim_host,
};
pub use isolate::{Isolate, TerminationOutcome, TerminationReport};
pub use key_rate_limit::{validate_rate_limit_grant, KeyRateLimit, MAX_KEY_RATE};
pub use log_text::without_server_folders;
pub use manifest::{
    CronJob, DenoCacheMode, DurationValue, EgressManifest, LogPathMode, WorkerHealthCheck,
    WorkerHealthCheckMode, WorkerIsolation, WorkerManifest, WorkerVisibility, WorkerWarmup,
};
pub use principal::{
    principal_can_access_namespace, principal_can_access_worker, root_principal, ApiKeyPrincipal,
};
pub use scopes::{validate_scope_entries, ScopeKind};
pub use secrets::{
    is_valid_secret_name, resolve_declared_secret, validate_app_secret_name,
    validate_reference_field, validate_reference_key, AppSecretResolver, SecretProvider,
    SecretProviderError, SecretReference,
};
pub use security::{
    is_mutating_method, is_sensitive_env_key, principal_can_access_optional_namespace,
    principal_has_permission, require_same_origin, validate_key_grant, INTERNAL_REQUEST_HEADER,
    PERMISSION_CATALOG,
};
pub use wire::{
    asks_for_websocket, validate_headers, AbandonedStream, BodyStream, CompletionSignal,
    JoinConnection, SerializedRequest, SerializedResponse, StreamCompletion, StreamedResponse,
    UpgradedResponse, WorkerResponse, MAX_HEADERS, MAX_HEADER_BYTES, MAX_HEADER_VALUE_BYTES,
    STREAM_ABANDON_DRAIN_MAX_BYTES_DEFAULT, STREAM_ABANDON_DRAIN_MAX_MS_DEFAULT,
};
pub use worker_ref::{
    create_worker_ref, parse_namespaced_name, validate_worker_manifest, WorkerRef,
    MAX_CRON_ENTRIES, MIN_CRON_EVERY_MS,
};

/// Crate identity marker for module layout tests.
pub const CRATE_PURE_VOCABULARY: &str = "edger-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_declared_and_reexported() {
        assert_eq!(CRATE_PURE_VOCABULARY, "edger-core");
        let _ = std::any::type_name::<AdminWorkerInfo>();
        let _ = std::any::type_name::<WorkerManifest>();
        let _ = std::any::type_name::<SerializedRequest>();
        let _ = std::any::type_name::<ApiKeyPrincipal>();
        assert_eq!(INTERNAL_REQUEST_HEADER, "x-edger-internal");
    }

    #[test]
    fn execution_kind_roundtrips() {
        let kind = ExecutionKind::FetchHandler;
        let json = serde_json::to_string(&kind).unwrap();
        let back: ExecutionKind = serde_json::from_str(&json).unwrap();
        assert_eq!(kind, back);
    }
}
