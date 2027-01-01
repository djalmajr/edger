//! Admin API routes for operational inventory and root-only controls.

use axum::body::Bytes;
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, MatchedPath, Path, Query, RawPathParams, State,
};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, RETRY_AFTER,
};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, patch, post, put};
use axum::{Json, Router};
use edger_core::admin::{RotateApiKeyRequest, UpdateApiKeyRequest};
use edger_core::{
    principal_can_access_worker, principal_has_permission, require_same_origin, root_principal,
    validate_app_secret_name, AdminApiKeysResponse, AdminCatalogItem, AdminCatalogResponse,
    AdminErrorResponse, AdminSessionResponse, AdminWorkerInfo, AdminWorkersResponse,
    ApiKeyPrincipal, AppAddress, CoreError, CreateApiKeyRequest, SerializedRequest, WorkerManifest,
    WorkerOrigin, WorkerVisibility,
};
use edger_isolation::workerd::{
    WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION, WORKERD_MIGRATION_FAILED,
};
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::{Read, Seek, Write};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::deploy::{
    commit_install, confirm_install, delete_worker_and, extract_zip_entries, inspect_package,
    install_worker_from_zip, main_files, refuse_change_before_release, rollback_install,
    run_worker_release_with_events, with_bounded_message, Below, InspectionWarning,
    MAX_DEPLOY_PACKAGE_BYTES,
};
use crate::deployments::{
    actor_of, breaks_one_line, hide_names_from_keys, via_of, ActorKind, DeployAction,
    DeploymentRecord, ViaMarker, MAX_NOTE_CHARS,
};
use crate::manifest_index_stub::{is_core_app, require_core_root, ManifestOwner, Toggled};
use crate::manifest_loader::{
    clear_persisted_routing_policy, holds_identity, is_root_manifest_name, manifest_after_removal,
    manifest_yaml_options, persist_routing_policy, refuse_upload_claims, removal_error, removes,
    settle_claims,
};
use crate::manifest_loader::{
    persist_default_version, persist_version_retirement, persist_worker_enabled_with_changes,
};
use crate::operational_log::log_operational_error;
use crate::pipeline::{OrchestratorState, ADMIN_CONTROL_AUTH_HEADER, ADMIN_WORKER_VERSION_HEADER};
use crate::routing_policy::parse_routing_policy;
use crate::security::validate_admin_mutation_security;
use crate::server::request_id_from_headers;
use crate::version_dir::{self, entry_kind, open_subdir, segments, DirError, Point, READ_DIR};
use crate::workerd_data::{copy_message, record_data_event, COPY_EVENT};
use crate::{
    auth::extract_api_key,
    console_auth::{
        ConsoleActor, ConsoleAuthError, ConsoleUserCreate, ConsoleUserInfo, ConsoleUserPatch,
        IssuedConsoleUser, RevokeSessionOutcome, LOGIN_MAX_FAILURES, LOGIN_WINDOW,
        PASSWORD_MAX_LEN, PASSWORD_MIN_LEN, SESSION_PREFIX, SESSION_TTL,
    },
};

const MAX_ROUTING_POLICY_BYTES: usize = 16 * 1024;

/// Limite de corpo dos endpoints de console (login/troca de senha): JSON
/// pequeno e delimitado — payload maior não é decodificado.
const CONSOLE_BODY_LIMIT: usize = 4 * 1024;

pub fn router(state: OrchestratorState) -> Router<OrchestratorState> {
    Router::new()
        .route("/api/admin/session", get(session))
        .route("/api/admin/catalog", get(catalog))
        .route("/api/admin/workers", get(list_workers))
        .route(
            "/api/admin/routing-policy",
            get(get_routing_policy)
                .put(put_routing_policy)
                .delete(delete_routing_policy)
                .layer(DefaultBodyLimit::max(MAX_ROUTING_POLICY_BYTES)),
        )
        .route("/api/admin/workers/{name}", delete(delete_worker_route))
        .route(
            "/api/admin/workers/install",
            post(install_worker).layer(DefaultBodyLimit::max(MAX_DEPLOY_PACKAGE_BYTES)),
        )
        .route(
            "/api/admin/workers/inspect",
            post(inspect_worker).layer(DefaultBodyLimit::max(MAX_DEPLOY_PACKAGE_BYTES)),
        )
        .route("/api/admin/workers/rescan", post(rescan_workers_route))
        .route("/api/admin/workers/cleanup", post(remove_old_versions))
        .route(
            "/api/admin/workers/error-summary",
            get(worker_error_summary),
        )
        .route("/api/admin/workers/{name}/errors", get(worker_errors))
        .route("/api/admin/observability/events", get(observability_events))
        .route("/api/admin/observability/series", get(observability_series))
        .route("/api/admin/observability/access", get(observability_access))
        .route("/api/admin/observability/output", get(saved_output))
        .route("/api/admin/cron/jobs", get(list_cron_jobs))
        .route(
            "/api/admin/observability/events/stream",
            get(observability_events_stream),
        )
        .route("/api/admin/workers/{name}/enable", post(enable_worker))
        .route("/api/admin/workers/{name}/disable", post(disable_worker))
        .route("/api/admin/workers/{name}/promote", post(promote_worker))
        .route(
            "/api/admin/workers/{name}/recycle",
            post(recycle_worker_route),
        )
        .route("/api/admin/workers/{name}/invoke", any(invoke_worker_root))
        .route(
            "/api/admin/workers/{name}/invoke/{*path}",
            any(invoke_worker_path),
        )
        .route(
            "/api/admin/workers/{name}/health-check",
            post(run_health_check),
        )
        // (EDG-38) Cofre de segredos de app: a listagem NUNCA devolve o
        // valor (só nomes e datas); o valor é injetado no env do processo
        // do worker que declara o nome no manifest.
        .route("/api/admin/workers/{name}/secrets", get(list_app_secrets))
        .route(
            "/api/admin/workers/{name}/secrets/{secret}",
            put(write_app_secret).delete(delete_app_secret),
        )
        .route(
            "/api/admin/workers/{name}/secrets/{secret}/restore",
            post(restore_app_secret),
        )
        // (EDG-69) Where the value is, in the external vault: no route has the value.
        .route(
            "/api/admin/workers/{name}/secrets/{secret}/reference",
            put(bind_app_secret),
        )
        .route(
            "/api/admin/workers/{name}/secrets/{secret}/rotate",
            post(rotate_app_secret),
        )
        // (EDG-60) As variáveis de uma versão, com o valor: quem as lê já lê o
        // manifesto dela.
        .route("/api/admin/workers/{name}/env", get(list_app_env))
        // (EDG-221) Histórico de mudanças do app: quem, por onde, quando.
        // `no-store`: é a auditoria do estado de agora, não um instantâneo.
        .route(
            "/api/admin/workers/{name}/deployments",
            get(list_worker_deployments).layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/deployments",
            get(list_live_deployments).layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/workers/{name}/env/{variable}",
            put(write_app_env).delete(remove_app_env),
        )
        .route(
            "/api/admin/workers/{name}/env/{variable}/restore",
            post(restore_app_env),
        )
        // (EDG-54) Banco SQLD gerenciado: só root real, `no-store` em tudo.
        .route(
            "/api/admin/workers/{name}/database",
            get(get_worker_database)
                .put(put_worker_database)
                .layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/workers/{name}/database/backup",
            post(backup_worker_database).layer(axum::middleware::map_response(sqld_no_store)),
        )
        // (EDG-163) The data of an app on workerd: only a real root, `no-store`.
        .route(
            "/api/admin/workers/{name}/data",
            get(get_worker_data)
                .delete(delete_worker_data)
                .layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/workers/{name}/data/backup",
            post(backup_worker_data).layer(axum::middleware::map_response(sqld_no_store)),
        )
        // (EDG-212)
        .route(
            "/api/admin/workers/{name}/data/backups",
            get(list_worker_data_backups).layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/workers/{name}/data/restore",
            post(restore_worker_data).layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/workers/{name}/files",
            get(worker_files)
                .post(upload_worker_files)
                .layer(DefaultBodyLimit::max(MAX_DEPLOY_PACKAGE_BYTES)),
        )
        .route(
            "/api/admin/workers/{name}/files/delete",
            post(delete_worker_files),
        )
        .route(
            "/api/admin/workers/{name}/files/download",
            get(download_worker_files),
        )
        .route("/api/admin/state/export", get(state_export_route))
        .route("/api/admin/keys", get(list_api_keys).post(create_api_key))
        .route("/api/admin/keys/{id}/revoke", post(revoke_api_key))
        .route("/api/admin/keys/{id}/rotate", post(rotate_api_key))
        .route(
            "/api/admin/keys/{id}",
            patch(update_api_key).delete(delete_api_key),
        )
        .route(
            "/api/admin/login",
            post(login_route).layer(DefaultBodyLimit::max(CONSOLE_BODY_LIMIT)),
        )
        .route("/api/admin/login-options", get(login_options))
        .route("/api/admin/logout", post(logout_route))
        .route(
            "/api/admin/me/password",
            post(me_password).layer(DefaultBodyLimit::max(CONSOLE_BODY_LIMIT)),
        )
        .route(
            "/api/admin/users",
            // The answer of a creation has the password: never kept, the
            // refusal of a body that is too big included.
            get(list_users_route)
                .post(create_user_route)
                .layer(DefaultBodyLimit::max(CONSOLE_BODY_LIMIT))
                .layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route(
            "/api/admin/users/{id}",
            patch(update_user_route)
                .delete(delete_user_route)
                .layer(DefaultBodyLimit::max(CONSOLE_BODY_LIMIT)),
        )
        .route(
            "/api/admin/users/{id}/reset-password",
            post(reset_user_password_route)
                .layer(DefaultBodyLimit::max(CONSOLE_BODY_LIMIT))
                .layer(axum::middleware::map_response(sqld_no_store)),
        )
        .route("/api/admin/sessions", get(list_sessions_route))
        .route("/api/admin/sessions/{id}", delete(revoke_session_route))
        .route("/api/admin/settings", get(settings_route))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            guard_core_apps,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state,
            guard_leadership,
        ))
        // The last one added runs first.
        .route_layer(axum::middleware::from_fn(share_store_time))
}

/// The operations of one request on the console store share one deadline.
///
/// It is the outermost layer of the router, so the measured build also sees here
/// the refusals of the ones below.
#[allow(unexpected_cfgs)]
async fn share_store_time(
    request: Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    #[cfg(coverage)]
    let operation = measured::operation(&request);
    let response = crate::sqlite_store::one_request(next.run(request)).await;
    #[cfg(coverage)]
    measured::record(&operation, response.status());
    response
}

/// Tells `tools/coverage` which operation ran and how it ended. Only the measured
/// build has it: `cargo llvm-cov` sets the condition `coverage`, and no profile
/// and no feature of this workspace does.
#[allow(unexpected_cfgs)]
mod measured {
    /// The method and the route, never the path.
    #[cfg(coverage)]
    pub(super) fn operation(request: &super::Request<axum::body::Body>) -> String {
        let route = request.extensions().get::<super::MatchedPath>();
        let route = route.expect("a layer of the routes has the route").as_str();
        format!("{} {route}", request.method())
    }

    #[cfg(coverage)]
    pub(super) fn record(operation: &str, status: super::StatusCode) {
        use std::io::Write;
        let Some(dir) = std::env::var_os("COVERAGE_DIR") else {
            return;
        };
        let file = format!("operations-{}.log", std::process::id());
        // A use that cannot be written fails the test, instead of a lower number.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::Path::new(&dir).join(file))
            .and_then(|mut file| {
                file.write_all(format!("{operation} {}\n", status.as_u16()).as_bytes())
            })
            .expect("the use of an operation is written in COVERAGE_DIR");
    }
}

/// Routes with a write method that an instance on standby answers, besides
/// [`APP_CALL_ROUTES`]: they write only the session of who calls, in a SQLite
/// file both instances share, and the console needs them to show anything.
const SESSION_ROUTES: [&str; 2] = ["/api/admin/login", "/api/admin/logout"];

/// Reads that need the leader: an export is consistent only because it holds
/// back the changes, and an instance holds back only its own.
const LEADER_READ_ROUTES: [&str; 1] = ["/api/admin/state/export"];

/// (EDG-142) Changes that end with their request instead of going on without the
/// client. Each one waits in a queue (the password hash, one dump at a time, the
/// database of an app) that a client which left must not hold, and then writes
/// in a single step, or not at all. The database `PUT` goes on by itself once
/// its turn comes (`SqldProvisionService::ensure_to_the_end`).
const REQUEST_BOUND_ROUTES: [&str; 5] = [
    "/api/admin/me/password",
    "/api/admin/users",
    "/api/admin/users/{id}/reset-password",
    "/api/admin/workers/{name}/database",
    "/api/admin/workers/{name}/database/backup",
];

/// (EDG-115) Only the leader changes the shared state. Every route of this
/// router with a write method is refused by the others, before anything else
/// runs, so a new route is covered without doing anything. MCP comes through
/// here too. On the leader, the request counts as a change in progress until
/// its handler ends, and what the handler leaves running keeps it
/// (`leadership::current_change`). The handler of a change runs to its end even
/// when the client goes away (EDG-142), except on [`REQUEST_BOUND_ROUTES`].
async fn guard_leadership(
    State(state): State<OrchestratorState>,
    route: MatchedPath,
    request: Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let reads = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let route = route.as_str();
    let free = if reads {
        !LEADER_READ_ROUTES.contains(&route)
    } else {
        APP_CALL_ROUTES.contains(&route) || SESSION_ROUTES.contains(&route)
    };
    if free {
        return next.run(request).await;
    }
    match state.server.leadership().begin_change() {
        Ok(change) if reads || REQUEST_BOUND_ROUTES.contains(&route) => {
            change.cover(next.run(request)).await
        }
        Ok(change) => {
            let work = async move { next.run(request).await };
            change.cover(crate::leadership::to_the_end(work)).await
        }
        Err(err) => {
            let mut response =
                admin_error(StatusCode::SERVICE_UNAVAILABLE, &err, request.headers());
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                crate::leadership::STANDBY_RETRY_AFTER_SECS.into(),
            );
            // The database routes answer `no-store` in every case.
            sqld_no_store(response).await
        }
    }
}

/// Routes that carry an app name and accept a write method without changing
/// the app: they call it.
const APP_CALL_ROUTES: [&str; 3] = [
    "/api/admin/workers/{name}/invoke",
    "/api/admin/workers/{name}/invoke/{*path}",
    "/api/admin/workers/{name}/health-check",
];

/// (EDG-107) Applies `require_core_root` to every write route of this router
/// with the app in `{name}`, before the handler runs, so a new route is
/// covered without doing anything. The name is the decoded one the handler
/// gets.
async fn guard_core_apps(
    State(state): State<OrchestratorState>,
    route: MatchedPath,
    params: RawPathParams,
    request: Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let reads = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !reads && !APP_CALL_ROUTES.contains(&route.as_str()) {
        let core_app = params
            .iter()
            .find(|(param, value)| *param == "name" && is_core_app(value));
        if let Some((_, name)) = core_app {
            let headers = request.headers();
            let allowed = authenticate(&state, headers)
                .await
                .and_then(|principal| require_core_root(&principal, name));
            if let Err(err) = allowed {
                // The database routes answer `no-store` in every case.
                return sqld_no_store(admin_error(map_error_status(&err), &err, headers)).await;
            }
        }
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct RoutingPolicyQuery {
    name: String,
}

async fn get_routing_policy(
    State(state): State<OrchestratorState>,
    Query(query): Query<RoutingPolicyQuery>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:read")?;
        let policy = state.index.routing_policy(&query.name)?;
        if policy.is_none() || !principal.is_root {
            require_visible_worker(&state, &principal, &query.name, None)?;
        }
        Ok::<_, CoreError>(policy)
    }
    .await;
    match result {
        Ok(policy) => Json(json!({ "policy": policy })).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// Routing policies are root-only for every app; a core app keeps its own
/// error code (EDG-107).
async fn require_policy_root(
    state: &OrchestratorState,
    headers: &HeaderMap,
    name: &str,
) -> Result<ApiKeyPrincipal, CoreError> {
    let principal = authenticate(state, headers).await?;
    require_core_root(&principal, name)?;
    require_root_principal(principal)
}

async fn put_routing_policy(
    State(state): State<OrchestratorState>,
    Query(query): Query<RoutingPolicyQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = require_policy_root(&state, &headers, &query.name).await?;
        validate_admin_mutation_security("PUT", &headers, &principal)?;
        let policy = parse_routing_policy(&body)?;
        if policy.name != query.name {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "routing policy name does not match the query name",
            ));
        }
        persist_routing_policy(&state.index, &policy)?;
        Ok::<_, CoreError>(policy)
    }
    .await;
    match result {
        Ok(policy) => Json(json!({ "policy": policy })).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn delete_routing_policy(
    State(state): State<OrchestratorState>,
    Query(query): Query<RoutingPolicyQuery>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let principal = require_policy_root(&state, &headers, &query.name).await?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        clear_persisted_routing_policy(&state.index, &query.name)?;
        Ok::<_, CoreError>(())
    }
    .await;
    match result {
        Ok(()) => Json(json!({ "deleted": true })).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// O store de keys — 503 quando a instância subiu sem ele (open mode, ou
/// EDGER_API_KEYS_DB inutilizável): a gestão indisponível é um estado
/// operacional explícito, não um 404 mentiroso.
fn key_service(
    state: &OrchestratorState,
) -> Result<&std::sync::Arc<crate::api_keys::ApiKeyService>, CoreError> {
    state.auth.key_service().ok_or_else(|| {
        CoreError::new(
            "KEYS_STORE_UNAVAILABLE",
            "api key store is not configured on this instance",
        )
    })
}

async fn list_api_keys(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        key_service(&state)?.reading(|keys| keys.list()).await
    }
    .await;
    match result {
        Ok(keys) => Json(AdminApiKeysResponse { keys }).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn create_api_key(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        // Store antes do body: sem ele o endpoint é inutilizável qualquer
        // que seja o payload — 503 domina 400.
        let service = key_service(&state)?;
        let request: CreateApiKeyRequest = serde_json::from_slice(&body)
            .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
        // A anti-escalada mora no validate_key_grant do create: o principal
        // criador só concede subconjunto do que TEM.
        service
            .writing(move |keys| keys.create(&principal, request))
            .await
    }
    .await;
    match result {
        Ok(created) => (StatusCode::CREATED, Json(created)).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn revoke_api_key(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        if !key_service(&state)?
            .writing(move |keys| keys.revoke(id))
            .await?
        {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("api key {id} not found"),
            ));
        }
        Ok(json!({ "id": id, "revoked": true }))
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-65) A new secret for the key. The answer is the only place that has it.
async fn rotate_api_key(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let service = key_service(&state)?;
        let request: RotateApiKeyRequest = if body.is_empty() {
            RotateApiKeyRequest::default()
        } else {
            serde_json::from_slice(&body)
                .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?
        };
        service
            .writing(move |keys| keys.rotate(&principal, id, &request))
            .await
    }
    .await;
    match result {
        Ok(rotated) => ([(CACHE_CONTROL, "no-store")], Json(rotated)).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn update_api_key(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        validate_admin_mutation_security("PATCH", &headers, &principal)?;
        let service = key_service(&state)?;
        let request: UpdateApiKeyRequest = serde_json::from_slice(&body)
            .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
        service
            .writing(move |keys| keys.update(&principal, id, &request))
            .await
    }
    .await;
    match result {
        Ok(key) => Json(key).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn delete_api_key(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "keys:manage")?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        if !key_service(&state)?
            .writing(move |keys| keys.delete(id))
            .await?
        {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("api key {id} not found"),
            ));
        }
        Ok(json!({ "id": id, "deleted": true }))
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn session(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    let result = async {
        let principal = authenticate_unrestricted(&state, &headers).await?;
        Ok::<_, CoreError>(AdminSessionResponse {
            apps_url: state.index.apps_url(),
            principal,
            must_change_password: state.auth.must_change_password(&headers).await?,
            saved_output_enabled: state.server.operational_events().saved_output().is_some(),
            tenant_routing_enabled: state.server.tenant_routing_enabled(),
            weighted_routing_enabled: state.server.weighted_routing_enabled(),
        })
    }
    .await;
    match result {
        Ok(response) => Json(response).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

// --------------------------------------------------------------------------
// Console por senha (root user + sessões `ses-` persistentes). O login é
// PÚBLICO (é a porta de entrada da credencial); o logout e a troca de senha
// só aceitam credencial válida. Senha/token nunca entram em log ou em
// mensagem de erro.
// --------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePasswordRequest {
    current: String,
    new: String,
}

/// Requisição com cara de browser (origin/sec-fetch-*) exige origem == host;
/// cliente sem esses headers (curl/API) não é alvo do CSRF check.
fn browser_origin_check(headers: &HeaderMap) -> Result<(), CoreError> {
    let browser_originated = headers.get("origin").is_some()
        || headers.get("sec-fetch-mode").is_some()
        || headers.get("sec-fetch-site").is_some();
    if !browser_originated {
        return Ok(());
    }
    let origin = headers.get("origin").and_then(|value| value.to_str().ok());
    let host = headers.get("host").and_then(|value| value.to_str().ok());
    require_same_origin(origin, host)
}

fn console_unavailable_error() -> CoreError {
    CoreError::new(
        "CONSOLE_STORE_UNAVAILABLE",
        "console password auth is not configured on this instance",
    )
}

fn rate_limited_response(retry: Duration) -> Response {
    let retry_after = retry.as_secs().max(1).to_string();
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (RETRY_AFTER, retry_after.as_str()),
            (CACHE_CONTROL, "no-store"),
        ],
        Json(AdminErrorResponse {
            code: "RATE_LIMITED".into(),
            message: "too many failed attempts".into(),
        }),
    )
        .into_response()
}

/// Limite de cálculos de senha simultâneos esgotado (sem slot no tempo do
/// timeout): o cálculo Argon2 não anda — negação honesta (503), nunca
/// autenticação.
fn console_busy_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(RETRY_AFTER, "1"), (CACHE_CONTROL, "no-store")],
        Json(AdminErrorResponse {
            code: "CONSOLE_BUSY".into(),
            message: "too many concurrent password calculations".into(),
        }),
    )
        .into_response()
}

/// Disponibilidade do login por senha, sem segredos: `passwordEnabled` =
/// root ativo no store; `rootSeeded` = linha de root no store (reflete o
/// banco, não apenas a presença do env de semente).
async fn login_options(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    match state.auth.console_service() {
        Some(console) => match console
            .reading(|console| Ok((console.password_enabled()?, console.has_root_user()?)))
            .await
        {
            Ok((password_enabled, root_seeded)) => Json(json!({
                "passwordEnabled": password_enabled,
                "rootSeeded": root_seeded,
            }))
            .into_response(),
            Err(err) => admin_error(StatusCode::SERVICE_UNAVAILABLE, &err, &headers),
        },
        None => Json(json!({ "passwordEnabled": false, "rootSeeded": false })).into_response(),
    }
}

/// Login público: JSON limitado `{username,password}`, origem igual para
/// browser, 401 genérica em falha (não revela se `root` existe), 429 +
/// Retry-After no budget POR IP REAL (`ConnectInfo` do listener — `XFF`
/// forjado não rotaciona o bucket), 503 sem store. Sucesso:
/// `{"token":"ses-…"}` com `Cache-Control: no-store`. Sem `ConnectInfo`
/// (teste isolado) o extractor falha: 400, login não anda (falha fechado).
async fn login_route(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let console = match state.auth.console_service() {
        Some(console) => console,
        None => {
            return admin_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &console_unavailable_error(),
                &headers,
            )
        }
    };
    if let Err(err) = browser_origin_check(&headers) {
        return admin_error(map_error_status(&err), &err, &headers);
    }
    let request: LoginRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            let error = CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}"));
            return admin_error(map_error_status(&error), &error, &headers);
        }
    };
    let username = request.username.trim().to_string();
    let client_ip: IpAddr = peer.ip();
    match console
        .login_async(client_ip, &username, &request.password)
        .await
    {
        Ok((token, pending)) => {
            tracing::info!(username, "console login issued a session");
            (
                StatusCode::OK,
                [(CACHE_CONTROL, "no-store")],
                Json(json!({ "token": token, "mustChangePassword": pending })),
            )
                .into_response()
        }
        Err(ConsoleAuthError::InvalidCredentials) => {
            // Mesma resposta para usuário inexistente, senha errada, usuário
            // inativo ou root ausente — o corpo não revela o motivo.
            tracing::warn!(username, "console login rejected");
            (
                StatusCode::UNAUTHORIZED,
                Json(AdminErrorResponse {
                    code: "UNAUTHORIZED".into(),
                    message: "invalid credentials".into(),
                }),
            )
                .into_response()
        }
        Err(ConsoleAuthError::RateLimited(retry)) => rate_limited_response(retry),
        Err(ConsoleAuthError::Busy) => console_busy_response(),
        Err(ConsoleAuthError::InvalidRequest(message)) => {
            let error = CoreError::new("VALIDATION_ERROR", message);
            admin_error(map_error_status(&error), &error, &headers)
        }
        Err(ConsoleAuthError::Store(err)) => {
            // Falha fechada: erro de store nunca autentica; 503 honesto.
            let error = CoreError::new("CONSOLE_STORE_UNAVAILABLE", err.message.clone());
            admin_error(StatusCode::SERVICE_UNAVAILABLE, &error, &headers)
        }
    }
}

/// Logout: revoga SOMENTE token de sessão (`ses-`). Root key/`egk_`/OIDC
/// passam autenticados e recebem 204 sem revogação (o logout é local para
/// eles); em open mode o principal sintético root também recebe 204.
async fn logout_route(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    let principal = match authenticate_unrestricted(&state, &headers).await {
        Ok(principal) => principal,
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    let Some(credential) =
        extract_api_key(&headers).filter(|credential| credential.starts_with(SESSION_PREFIX))
    else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(console) = state.auth.console_service() else {
        // Open mode accepts the synthetic root principal, including when a
        // caller sends a session-shaped credential. There is no session store
        // to revoke, so logout remains an idempotent no-op.
        return StatusCode::NO_CONTENT.into_response();
    };
    match console
        .writing(move |console| console.logout(&credential))
        .await
    {
        Ok(_) => {
            tracing::info!(username = %principal.name, "console session revoked (logout)");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => {
            // Revogação falhou: a sessão segue viva — 503 para o cliente
            // não descartar o token em falso.
            let error = CoreError::new("CONSOLE_STORE_UNAVAILABLE", err.message.clone());
            admin_error(StatusCode::SERVICE_UNAVAILABLE, &error, &headers)
        }
    }
}

/// Troca a senha do dono da sessão A PARTIR DA SESSÃO (não da root key,
/// `egk_` ou OIDC) — funciona para qualquer usuário de sessão, sem depender
/// de nome root. Valida a senha atual e a nova (política forte), rotaciona
/// TODAS as sessões do usuário (as antigas — a corrente inclusive — morrem)
/// e devolve o NOVO token: `{"token":"ses-…"}` com `Cache-Control: no-store`.
/// A prova e o hash da nova senha rodam na pool de blocking sob o limite
/// compartilhado de slots de hash (`spawn_blocking` + `Busy` => 503);
/// a transação revalida a sessão solicitante no commit; a troca usa o mesmo
/// budget por IP real do login.
async fn me_password(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let console = match state.auth.console_service() {
        Some(console) => console,
        None => {
            return admin_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &console_unavailable_error(),
                &headers,
            )
        }
    };
    if let Err(err) = browser_origin_check(&headers) {
        return admin_error(map_error_status(&err), &err, &headers);
    }
    // Só sessão muda a senha: credencial não-`ses-` (root key/`egk_`/OIDC)
    // não é aceita mesmo autenticando.
    let Some(credential) = extract_api_key(&headers) else {
        let error = CoreError::new("UNAUTHORIZED", "missing or invalid API key");
        return admin_error(map_error_status(&error), &error, &headers);
    };
    if !credential.starts_with(SESSION_PREFIX) {
        let error = CoreError::new("FORBIDDEN", "password change requires a console session");
        return admin_error(map_error_status(&error), &error, &headers);
    }
    let principal = match console.authenticate_session_async(&credential).await {
        Ok(Some(principal)) => principal,
        Ok(None) => {
            let error = CoreError::new("UNAUTHORIZED", "missing or invalid API key");
            return admin_error(map_error_status(&error), &error, &headers);
        }
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    let request: ChangePasswordRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(err) => {
            let error = CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}"));
            return admin_error(map_error_status(&error), &error, &headers);
        }
    };
    match console
        .change_password_async(peer.ip(), &credential, &request.current, &request.new)
        .await
    {
        Ok(token) => {
            tracing::info!(username = %principal.name, "console password changed; sessions rotated");
            (
                StatusCode::OK,
                [(CACHE_CONTROL, "no-store")],
                Json(json!({ "token": token })),
            )
                .into_response()
        }
        Err(ConsoleAuthError::InvalidCredentials) => {
            let error = CoreError::new("UNAUTHORIZED", "invalid credentials");
            admin_error(map_error_status(&error), &error, &headers)
        }
        Err(ConsoleAuthError::RateLimited(retry)) => rate_limited_response(retry),
        Err(ConsoleAuthError::Busy) => console_busy_response(),
        Err(ConsoleAuthError::InvalidRequest(message)) => {
            let error = CoreError::new("VALIDATION_ERROR", message);
            admin_error(map_error_status(&error), &error, &headers)
        }
        Err(ConsoleAuthError::Store(err)) => {
            let error = CoreError::new("CONSOLE_STORE_UNAVAILABLE", err.message.clone());
            admin_error(StatusCode::SERVICE_UNAVAILABLE, &error, &headers)
        }
    }
}

// --------------------------------------------------------------------------
// Gestão de usuários da console por root ou sessão admin com cobertura.
// `egk_` com papel admin não recebe autoridade de gestão.
// Metadados SEM hash/senha; mutações com `validate_admin_mutation_security`,
// corpo limitado e revogação de sessões na mesma transação (desativação,
// redução de permissões/escopos, reset e exclusão).
// --------------------------------------------------------------------------

/// Store de console quando a instância tem a feature (senão 503 honesto —
/// gestão indisponível é estado operacional, não 404 mentiroso).
fn console_store(
    state: &OrchestratorState,
) -> Result<&std::sync::Arc<crate::console_auth::ConsoleAuthService>, CoreError> {
    state
        .auth
        .console_service()
        .ok_or_else(console_unavailable_error)
}

/// Registro da resposta: o MESMO shape que o cPanel parseia inteiro
/// (`parseAdminUser` de `workers/core/cpanel/src/lib/api.ts`) — `id`,
/// `username`, `role`, `isRoot`, `disabled`, `createdAt` (epoch segundos),
/// arrays `permissions`/`namespaces`/`workers`. Nunca senha/hash.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminConsoleUser {
    id: i64,
    username: String,
    role: String,
    is_root: bool,
    disabled: bool,
    must_change_password: bool,
    manageable: bool,
    permissions: Vec<String>,
    namespaces: Vec<String>,
    workers: Vec<String>,
    created_at: i64,
    updated_at: i64,
}

fn admin_console_user(user: &ConsoleUserInfo) -> AdminConsoleUser {
    AdminConsoleUser {
        id: user.id,
        username: user.username.clone(),
        role: user.role.clone(),
        is_root: user.is_root,
        disabled: !user.active,
        must_change_password: user.must_change_password,
        manageable: user.manageable,
        permissions: user.permissions.clone(),
        namespaces: user.namespaces.clone(),
        workers: user.workers.clone(),
        created_at: user.created_at,
        updated_at: user.updated_at,
    }
}

/// `GET /api/admin/users` — root ou console admin; lista metadados (sem hash/senha/
/// sessões). A linha do root entra com `isRoot=true` (a UI a marca como
/// imutável; as mutações a rejeitam com 403).
async fn list_users_route(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    let result = async {
        let (_, actor) = require_user_manager(&state, &headers).await?;
        let users = console_store(&state)?
            .reading(move |console| console.list_users(&actor))
            .await?;
        Ok::<_, CoreError>(
            users
                .into_iter()
                .map(|user| admin_console_user(&user))
                .collect::<Vec<_>>(),
        )
    }
    .await;
    match result {
        Ok(users) => Json(json!({ "users": users })).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// `POST /api/admin/users` — root ou console admin; cria com username normalizado,
/// senha forte e permissões/escopos validados pelo catálogo. 409 no
/// username duplicado; NUNCA devolve a senha dada. Com o campo `password`
/// ausente, o EdgeR gera uma senha temporária e a devolve UMA vez em
/// `temporaryPassword` (EDG-221); toda resposta é `no-store`.
async fn create_user_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let result = async {
        let (principal, actor) = require_user_manager(&state, &headers).await?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let service = console_store(&state)?;
        let request: ConsoleUserCreate = serde_json::from_slice(&body)
            .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
        service.create_user(&actor, &request).await
    }
    .await;
    match result {
        Ok(issued) => issued_user_response(StatusCode::CREATED, issued),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// Answer of a creation or reset: `{"user":…}` and, only when EdgeR generated
/// the password, `temporaryPassword` next to it (EDG-221). `Cache-Control:
/// no-store` on every answer of both routes — the body carries a credential,
/// generated or not, and errors answer `no-store` too.
fn issued_user_response(status: StatusCode, issued: IssuedConsoleUser) -> Response {
    let mut payload = json!({ "user": admin_console_user(&issued.user) });
    if let Some(password) = issued.temporary_password.as_deref() {
        payload
            .as_object_mut()
            .expect("user payload is an object")
            .insert("temporaryPassword".to_string(), json!(password));
    }
    (status, Json(payload)).into_response()
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateUserRequest {
    role: Option<String>,
    disabled: Option<bool>,
    permissions: Option<Vec<String>>,
    namespaces: Option<Vec<String>>,
    workers: Option<Vec<String>>,
}

/// `PATCH /api/admin/users/{id}` — root ou console admin; altera `disabled`,
/// permissões e escopos de usuário NÃO-ROOT (root => 403). Desativação ou
/// redução de permissões/escopos revoga as sessões na mesma transação.
async fn update_user_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let result = async {
        let (principal, actor) = require_user_manager(&state, &headers).await?;
        validate_admin_mutation_security("PATCH", &headers, &principal)?;
        let service = console_store(&state)?;
        let raw: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
        if !principal.is_root && raw.get("role").is_some() {
            return Err(CoreError::new("FORBIDDEN", "forbidden"));
        }
        let request: UpdateUserRequest = serde_json::from_value(raw)
            .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
        let patch = ConsoleUserPatch {
            role: request.role,
            disabled: request.disabled,
            permissions: request.permissions,
            namespaces: request.namespaces,
            workers: request.workers,
        };
        service
            .writing(move |console| console.update_user(&actor, id, &patch))
            .await
    }
    .await;
    match result {
        Ok(user) => Json(json!({ "user": admin_console_user(&user) })).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetUserPasswordRequest {
    #[serde(
        default,
        deserialize_with = "crate::console_auth::deserialize_password_field"
    )]
    password: Option<String>,
}

/// `POST /api/admin/users/{id}/reset-password` — root ou console admin; define nova
/// senha forte e revoga TODAS as sessões do alvo na mesma transação. Corpo
/// vazio ou sem `password` pede uma senha temporária gerada, devolvida UMA
/// vez em `temporaryPassword` (EDG-221); toda resposta é `no-store`.
async fn reset_user_password_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let result = async {
        let (principal, actor) = require_user_manager(&state, &headers).await?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let service = console_store(&state)?;
        // An empty body says nothing about the password, which is exactly
        // "absent": the generation path. A malformed body still fails.
        let request: ResetUserPasswordRequest = if body.is_empty() {
            ResetUserPasswordRequest { password: None }
        } else {
            serde_json::from_slice(&body)
                .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?
        };
        service
            .reset_user_password(&actor, id, request.password.as_deref())
            .await
    }
    .await;
    match result {
        Ok(issued) => issued_user_response(StatusCode::OK, issued),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// `DELETE /api/admin/users/{id}` — root ou console admin; remove usuário não-root e
/// sessões na mesma transação.
async fn delete_user_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let result = async {
        let (principal, actor) = require_user_manager(&state, &headers).await?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        console_store(&state)?
            .writing(move |console| console.delete_user(&actor, id))
            .await?;
        Ok::<_, CoreError>(json!({ "id": id, "deleted": true }))
    }
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

// --------------------------------------------------------------------------
// Sessões do console (root/admin) e configurações (somente root). Sessões:
// metadados SEM token/hash, `current` pela credencial do chamador; a
// revogação por id é a única mutação (self-revoke negado — logout).
// Configurações: allowlist estrita — sem URL/caminho/senha/chave/env raw e
// sem mutação (nenhum PATCH nesta fatia).
// --------------------------------------------------------------------------

/// `GET /api/admin/sessions` — root ou console admin; sessões vivas (usuário ativo e
/// não expiradas) sem segredos, `createdAt desc/id`, limite 1000 com
/// `truncated`. `current` marca a sessão da credencial quando ela é `ses-…`
/// (root token estático não tem sessão corrente). `no-store`; sem console é
/// 503 honesto.
async fn list_sessions_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let (_, actor) = require_user_manager(&state, &headers).await?;
        let service = console_store(&state)?;
        service
            .reading(move |console| console.list_sessions(&actor))
            .await
    }
    .await;
    match result {
        Ok((sessions, truncated)) => (
            [(CACHE_CONTROL, "no-store")],
            Json(json!({ "sessions": sessions, "truncated": truncated })),
        )
            .into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// Id de sessão no formato existente (Uuid simple): 32 hex ASCII
/// MINÚSCULOS — id fora disso (hostil, maiúsculo, curto, injeção) nunca
/// chega ao SQL (o statement é parametrizado de qualquer forma).
fn valid_session_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// `DELETE /api/admin/sessions/{id}` — root ou console admin + validação de mutação;
/// id estrito (400 `VALIDATION_ERROR` se hostil), SQL parametrizado. Sessão
/// alheia viva => 200 `{ok:true}` e a autenticação daquele token morre na
/// hora; inexistente => 404; a PRÓPRIA sessão do chamador => 403 (sai pelo
/// logout) — a proteção contra self-revoke vive no predicado SQL atômico
/// por `token_hash`, não num pré-check.
async fn revoke_session_route(
    State(state): State<OrchestratorState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let (principal, actor) = require_user_manager(&state, &headers).await?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        if !valid_session_id(&id) {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "session id must be 32 lowercase hex characters",
            ));
        }
        let service = console_store(&state)?;
        service
            .writing(move |console| console.revoke_session_by_id(&actor, &id))
            .await
    }
    .await;
    match result {
        Ok(RevokeSessionOutcome::Revoked) => Json(json!({ "ok": true })).into_response(),
        Ok(RevokeSessionOutcome::NotFound) => {
            let error = CoreError::new("NOT_FOUND", "session not found");
            admin_error(map_error_status(&error), &error, &headers)
        }
        Ok(RevokeSessionOutcome::OwnSession) => {
            let error = CoreError::new(
                "FORBIDDEN",
                "cannot revoke your own session; use the logout endpoint",
            );
            admin_error(map_error_status(&error), &error, &headers)
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// `GET /api/admin/settings` — root apenas; allowlist estrita da
/// configuração ATUAL (somente leitura): versão do runtime, flags de
/// roteamento, disponibilidade do login por senha (reflete `login-options`:
/// `false` sem console; falha de store vira 503) e as políticas FIXAS já
/// implementadas (TTL de sessão, política de senha, janela/limite de
/// login). Nada de URL, caminho, senha, chave, env raw ou configuração
/// mutável; `no-store`.
async fn settings_route(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    if let Err(err) = require_root(&state, &headers).await {
        return admin_error(map_error_status(&err), &err, &headers);
    }
    let password_enabled = match state.auth.console_service() {
        Some(console) => match console.reading(|console| console.password_enabled()).await {
            Ok(enabled) => enabled,
            Err(err) => return admin_error(StatusCode::SERVICE_UNAVAILABLE, &err, &headers),
        },
        None => false,
    };
    (
        [(CACHE_CONTROL, "no-store")],
        Json(json!({
            "runtimeVersion": env!("CARGO_PKG_VERSION"),
            "tenantRoutingEnabled": state.server.tenant_routing_enabled(),
            "weightedRoutingEnabled": state.server.weighted_routing_enabled(),
            "passwordEnabled": password_enabled,
            "sessionTtlSeconds": SESSION_TTL.as_secs(),
            "passwordMinLength": PASSWORD_MIN_LEN,
            "passwordMaxLength": PASSWORD_MAX_LEN,
            "loginWindowSeconds": LOGIN_WINDOW.as_secs(),
            "loginMaxFailures": LOGIN_MAX_FAILURES,
        })),
    )
        .into_response()
}

async fn catalog(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    match require_root(&state, &headers).await {
        Ok(_) => Json(AdminCatalogResponse {
            items: build_catalog(state.index.admin_workers()),
        })
        .into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn list_workers(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "workers:read")?;
        Ok(principal)
    }) {
        Ok(principal) => {
            let mut workers = state.index.admin_workers_for_principal(&principal);
            for worker in &mut workers {
                worker.keep_versions = (worker.origin == WorkerOrigin::User)
                    .then(|| worker.keep_versions.unwrap_or(state.server.keep_versions()));
            }
            Json(AdminWorkersResponse { workers }).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

fn build_catalog(workers: Vec<AdminWorkerInfo>) -> Vec<AdminCatalogItem> {
    let mut items = Vec::new();
    for worker in workers {
        items.push(worker_catalog_item(&worker));
    }
    items.sort_by(|a, b| {
        a.title
            .cmp(&b.title)
            .then_with(|| a.owner.cmp(&b.owner))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

fn worker_catalog_item(worker: &AdminWorkerInfo) -> AdminCatalogItem {
    AdminCatalogItem {
        id: format!("worker:{}", worker.name),
        kind: "worker".into(),
        owner: worker.name.clone(),
        owner_kind: "worker".into(),
        route: worker
            .plugin_base
            .clone()
            .unwrap_or_else(|| format!("/{}", worker.name)),
        source: worker.source.clone(),
        status: worker.status.clone(),
        title: worker.name.clone(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct InstallWorkerQuery {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    staged: bool,
    /// (EDG-221) Uma linha sobre o que foi publicado, para o histórico do
    /// app. Validado antes de qualquer escrita; guardado cifrado de segredo
    /// (ver [`crate::known_secrets`]).
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct InspectWorkerQuery {
    #[serde(default)]
    staged: bool,
}

/// (EDG-12) Queue the background `minProcesses` prewarm for a version that
/// install/promote/enable just left active. The API response never waits for
/// the prewarm; its outcome lands in the operational events in the same
/// envelope as the rescan prewarm, with the worker, version and how many
/// instances were created. A failed attempt records a `warn` event and does
/// not retry (EDG-10 floor replenishment semantics). Returns the `prewarm`
/// response field: `"scheduled"` when the prewarm was queued,
/// `"not_configured"` when the version is inactive, has `minProcesses == 0`,
/// or uses a backend without a process.
fn schedule_min_process_prewarm(
    state: &OrchestratorState,
    name: &str,
    version: &str,
) -> &'static str {
    let Some(worker) = state
        .index
        .worker_refs()
        .into_iter()
        .find(|worker| worker.name == name && worker.version == version)
    else {
        return "not_configured";
    };
    if !worker.config.enabled
        || worker.config.min_processes == 0
        || !worker.kind.uses_process_backend()
    {
        return "not_configured";
    }
    let pool = state.pool.clone();
    let events = state.server.operational_events();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        match pool.prewarm_worker(&worker).await {
            Ok(created) => {
                events.record(prewarm_event_input(
                    &worker,
                    crate::observability::OperationalEventLevel::Info,
                    "completed",
                    format!("prewarmed {created} process(es) for the min-processes floor"),
                    Some(started.elapsed().as_millis().max(1) as u64),
                ));
            }
            Err(error) => {
                events.record(prewarm_event_input(
                    &worker,
                    crate::observability::OperationalEventLevel::Warn,
                    "failed",
                    format!("min-processes prewarm failed: {error}"),
                    Some(started.elapsed().as_millis().max(1) as u64),
                ));
            }
        }
    });
    "scheduled"
}

/// Operational event for a post-activation `minProcesses` prewarm (EDG-12),
/// in the same envelope as the rescan prewarm/release events: source, kind,
/// worker, version, outcome and duration; the created count rides in the
/// message.
fn prewarm_event_input(
    worker: &edger_core::WorkerRef,
    level: crate::observability::OperationalEventLevel,
    outcome: &str,
    message: String,
    duration_ms: Option<u64>,
) -> crate::observability::OperationalEventInput {
    crate::observability::OperationalEventInput {
        source: crate::observability::OperationalEventSource::Orchestrator,
        kind: "worker.prewarm".into(),
        level,
        namespace: worker.namespace.clone(),
        worker: Some(worker.name.clone()),
        version: Some(worker.version.clone()),
        process_id: None,
        request_id: None,
        trace_id: None,
        outcome: Some(outcome.into()),
        status: None,
        duration_ms,
        timeout_ms: None,
        code: None,
        message: Some(message),
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    }
}

/// (EDG-98) What the retention did after a default change: the versions
/// turned off (sorted by semver) and the error code when it failed.
#[derive(Debug, Default)]
struct VersionRetirement {
    retired: Vec<String>,
    error: Option<String>,
}

/// (EDG-98) The default version of `name` moved from `previous` to `current`:
/// keep only those two enabled. A failure never fails the promote or the
/// install that called it; it lands in the log, in a `warn` operational event
/// and in the response. The live processes of the retired versions are
/// drained in the background, after every mutation slot was released.
fn retire_superseded_versions(
    state: &OrchestratorState,
    name: &str,
    current: &str,
    previous: Option<&str>,
) -> VersionRetirement {
    if !state.server.auto_disable_old_versions() {
        return VersionRetirement::default();
    }
    let events = state.server.operational_events();
    match persist_version_retirement(&state.index, name, current, previous) {
        Ok(workers) => {
            for worker in &workers {
                events.record(version_event_input(
                    "worker.version_retired",
                    name,
                    &worker.version,
                    crate::observability::OperationalEventLevel::Info,
                    "completed",
                    None,
                    format!("version disabled: {current} is the new default"),
                ));
            }
            let retired: Vec<String> = workers.into_iter().map(|worker| worker.version).collect();
            if !retired.is_empty() {
                let state = state.clone();
                let name = name.to_string();
                let versions = retired.clone();
                tokio::spawn(async move {
                    for version in versions {
                        state.pool.recycle_worker(&name, Some(&version)).await;
                        // An enable may have won while the version drained;
                        // restore its floor only if it is enabled now.
                        schedule_min_process_prewarm(&state, &name, &version);
                    }
                });
            }
            VersionRetirement {
                retired,
                error: None,
            }
        }
        Err(error) => {
            tracing::warn!(
                worker = %name,
                version = %current,
                error = %error,
                "failed to disable the older versions after a default change"
            );
            events.record(version_event_input(
                "worker.version_retired",
                name,
                current,
                crate::observability::OperationalEventLevel::Warn,
                "failed",
                Some(error.code.clone()),
                format!("failed to disable the versions older than the new default: {error}"),
            ));
            VersionRetirement {
                retired: Vec::new(),
                error: Some(error.code),
            }
        }
    }
}

/// (EDG-98) Operational event of the retention, in the same envelope as
/// `prewarm_event_input`. On success `version` is the one that was turned off or
/// removed (EDG-222); when nothing could be turned off it is the new default.
pub(crate) fn version_event_input(
    kind: &str,
    name: &str,
    version: &str,
    level: crate::observability::OperationalEventLevel,
    outcome: &str,
    code: Option<String>,
    message: String,
) -> crate::observability::OperationalEventInput {
    crate::observability::OperationalEventInput {
        source: crate::observability::OperationalEventSource::Orchestrator,
        kind: kind.into(),
        level,
        namespace: edger_core::parse_namespaced_name(name).0,
        worker: Some(name.into()),
        version: Some(version.into()),
        process_id: None,
        request_id: None,
        trace_id: None,
        outcome: Some(outcome.into()),
        status: None,
        duration_ms: None,
        timeout_ms: None,
        code,
        message: Some(message),
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    }
}

async fn inspect_worker(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<InspectWorkerQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:install")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let package_name_hint = headers
            .get("x-edger-package-name")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let has_secrets_read = principal_has_permission(&principal, "secrets:read");
        let index = state.index.clone();
        let data_root = state
            .server
            .data_folders()
            .map(|folders| folders.state_root().to_path_buf());
        let staged = query.staged;
        let principal = principal.clone();
        let mut inspected = tokio::task::spawn_blocking(move || {
            inspect_package(
                &index,
                &principal,
                &body,
                package_name_hint.as_deref(),
                staged,
                data_root.as_deref(),
            )
        })
        .await
        .map_err(|err| {
            CoreError::new(
                "DEPLOY_INTERNAL",
                format!("the package inspection did not complete: {err}"),
            )
        })??;
        if has_secrets_read {
            if let Some(vault) = state.server.app_secrets() {
                let name = inspected.name.clone();
                if let Ok(secrets) = vault.in_turn(move |vault| vault.list(&name)).await {
                    let missing: Vec<&str> = inspected
                        .declared_secrets
                        .iter()
                        .map(String::as_str)
                        .filter(|name| !secrets.iter().any(|secret| secret.name == **name))
                        .collect::<Vec<_>>();
                    let versions = missing_secret_versions(&secrets, &inspected.secret_versions);
                    if !versions.is_empty() {
                        // The install refuses it.
                        inspected.warnings.push(InspectionWarning {
                            code: SECRET_VERSION_MISSING.into(),
                            message: format!(
                                "versions of secrets not in the vault: {}",
                                versions.join(", ")
                            ),
                            names: Some(versions),
                        });
                    }
                    if !missing.is_empty() {
                        inspected.warnings.push(InspectionWarning {
                            code: "MISSING_SECRETS".into(),
                            message: format!("secrets not in the vault: {}", missing.join(", ")),
                            names: Some(missing.into_iter().map(str::to_owned).collect()),
                        });
                    }
                }
            }
        }
        Ok(inspected)
    }
    .await;
    match result {
        Ok(inspected) => (StatusCode::OK, Json(inspected)).into_response(),
        Err(err) => {
            let err = with_bounded_message(err);
            admin_error(map_error_status(&err), &err, &headers)
        }
    }
}

async fn install_worker(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<InstallWorkerQuery>,
    mcp: ViaMarker,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:install")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        // (EDG-221) A nota é julgada antes de qualquer escrita: um 400 aqui
        // não deixa pacote no disco nem linha no histórico.
        let note = validated_install_note(query.note.as_deref())?;
        let package_name_hint = headers
            .get("x-edger-package-name")
            .and_then(|value| value.to_str().ok());
        // CAS do canal draft: o autosave manda a revisão da qual partiu.
        let expected_revision = headers
            .get("x-edger-expected-revision")
            .and_then(|value| value.to_str().ok());
        let mut transaction = install_worker_from_zip(
            &state.index,
            &principal,
            &body,
            package_name_hint,
            query.force,
            query.staged,
            expected_revision,
        )?;
        // It is on disk: the release and the health check do not need it.
        drop(body);
        let replaced_existing = transaction.replaced_existing();
        let candidate = state
            .index
            .worker_refs()
            .into_iter()
            .find(|worker| {
                worker.name == transaction.installed.name
                    && worker.version == transaction.installed.version
            })
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "installed worker was not indexed"))?;
        // After the insertion in the index, so that a write of the secret at the
        // same time already keeps the versions that this one asks for.
        if let Err(error) = refuse_missing_secret_versions(&state, &candidate).await {
            rollback_failed_install(&state, &transaction).await?;
            return Err(error);
        }
        if let Err(error) =
            run_worker_release_with_events(&candidate, &state.server.operational_events()).await
        {
            rollback_failed_install(&state, &transaction).await?;
            return Err(error);
        }
        transaction.installed.release = if candidate.config.release_command.is_some() {
            "completed"
        } else {
            "not_configured"
        }
        .into();
        if candidate
            .config
            .health_check
            .as_ref()
            .is_some_and(|check| check.mode == edger_core::WorkerHealthCheckMode::OnDeploy)
        {
            if replaced_existing {
                // Or a process of the replaced files would answer the check, and
                // approve code that never ran (EDG-182).
                state
                    .pool
                    .recycle_worker(
                        &transaction.installed.name,
                        Some(&transaction.installed.version),
                    )
                    .await;
            }
            let check = match execute_worker_health_check(
                &state,
                &transaction.installed.name,
                &transaction.installed.version,
                "on-deploy",
            )
            .await
            {
                Ok(check) => check,
                Err(error) => {
                    rollback_failed_install(&state, &transaction).await?;
                    return Err(error);
                }
            };
            if !check.healthy {
                rollback_failed_install(&state, &transaction).await?;
                return Err(CoreError::new(
                    "DEPLOY_HEALTH_CHECK_FAILED",
                    format!(
                        "health check failed for {}@{}: {}",
                        transaction.installed.name, transaction.installed.version, check.message
                    ),
                ));
            }
            transaction.installed.health = "passed".into();
        } else {
            transaction.installed.health = "not_configured".into();
        }
        // Before the activation, so that a refusal undoes no choice of the operator.
        if let Err(error) = confirm_install(&mut transaction) {
            rollback_failed_install(&state, &transaction).await?;
            return Err(error);
        }
        let mut previous_default = None;
        if state.index.cpanel_version_is_older_than_active(
            &transaction.installed.name,
            &transaction.installed.version,
        ) {
            // D19: um cPanel mais antigo que o ativo não é reativado no
            // install — fica inativo até uma promoção explícita.
            transaction.installed.activation = "inactive".into();
        } else {
            // EDG-21: the activation is persisted (marker inside the version
            // dir) before the in-memory flag moves; the slot the install
            // transaction already holds is passed so it is not re-claimed.
            match persist_worker_enabled_with_changes(
                &state.index,
                &transaction.installed.name,
                Toggled::One(Some(&transaction.installed.version)),
                true,
                Some(transaction.mutation_slot()),
            ) {
                Ok(plan) => previous_default = plan.default_before,
                Err(error) => {
                    rollback_failed_install(&state, &transaction).await?;
                    return Err(error);
                }
            }
            transaction.installed.activation = "active".into();
        }
        if replaced_existing {
            state
                .pool
                .recycle_worker(
                    &transaction.installed.name,
                    Some(&transaction.installed.version),
                )
                .await;
        }
        transaction.installed.default_version = state
            .index
            .resolve_public_worker(&transaction.installed.name, None)
            .map(|worker| worker.version)
            .unwrap_or_default();
        transaction.installed.address = state
            .index
            .address(&transaction.installed.name, &transaction.installed.version);
        if let Some(AppAddress::Host(host)) = &transaction.installed.address {
            transaction.installed.url = format!("//{host}/");
        }
        // (EDG-12) prewarm the min-processes floor in the background after
        // the version is active and the replaced old processes are recycled
        // — the response never waits for it.
        transaction.installed.prewarm = schedule_min_process_prewarm(
            &state,
            &transaction.installed.name,
            &transaction.installed.version,
        )
        .into();
        let mut installed = commit_install(&state.index, transaction);
        // The commit released the slot of the installed version.
        let retirement = retire_superseded_versions(
            &state,
            &installed.name,
            &installed.version,
            previous_default.as_deref(),
        );
        installed.retired = retirement.retired;
        installed.retire_error = retirement.error;
        // (EDG-221) After the commit: an install that was refused or rolled
        // back leaves no row. The row carries the default that serves after
        // the commit. `previousDefault` is what the enable plan saw BEFORE —
        // `null` on a first install, which replaces nothing, never itself.
        // A staged or inactive install touched no default: its row carries
        // the default that stands, moved by nothing. A store failure never
        // undoes the install.
        let default_now = state
            .index
            .resolve_public_worker(&installed.name, None)
            .ok()
            .map(|worker| worker.version);
        let replaced = previous_default.clone();
        let previous_default = if installed.activation == "active" && !installed.staged {
            previous_default
        } else {
            default_now.clone()
        };
        record_deployment(
            &state,
            &principal,
            &headers,
            mcp.0,
            DeployAction::Published,
            &installed.name,
            Some(installed.version.clone()),
            previous_default,
            default_now,
            note,
        )
        .await;
        installed.removing = crate::old_versions::remove_after_a_change(
            &state,
            &installed.name,
            replaced.as_deref(),
            crate::old_versions::Author::new(&principal, credential_is_session(&headers)),
        );
        Ok((installed, replaced_existing))
    }
    .await;
    match result {
        Ok((installed, true)) => (StatusCode::OK, Json(installed)).into_response(),
        Ok((installed, false)) => (StatusCode::CREATED, Json(installed)).into_response(),
        Err(err) => {
            let err = with_bounded_message(err);
            admin_error(map_error_status(&err), &err, &headers)
        }
    }
}

async fn rollback_failed_install(
    state: &OrchestratorState,
    transaction: &crate::deploy::InstallTransaction,
) -> Result<(), CoreError> {
    let undone = rollback_install(&state.index, transaction);
    // Also when the files could not be put back: a process of the refused
    // version must not go on answering.
    state
        .pool
        .recycle_worker(
            &transaction.installed.name,
            Some(&transaction.installed.version),
        )
        .await;
    undone
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RescanRequest {
    dry_run: Option<bool>,
}

async fn rescan_workers_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let dry_run = serde_json::from_slice::<RescanRequest>(&body)
        .ok()
        .and_then(|request| request.dry_run)
        .unwrap_or(true);
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:install")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        crate::deploy::rescan_workers_and_prewarm_with_events(
            &state.index,
            &state.pool,
            &state.server.operational_events(),
            dry_run,
        )
        .await
    }
    .await;
    match result {
        Ok(report) => Json(report).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Debug, Default, Deserialize)]
struct CleanupQuery {
    /// Of an app whose manifest does not say; without it, what the installation
    /// keeps.
    keep: Option<u32>,
    #[serde(default)]
    apply: bool,
}

/// (EDG-222) The old versions of every app that the credential sees: a list, and
/// with `apply=true` they leave. It works with the removal turned off too, to look
/// before it is turned on.
async fn remove_old_versions(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<CleanupQuery>,
) -> Response {
    use crate::old_versions::{measure, remove, Author, DEFAULT_KEEP};
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:delete")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let keep = match (query.keep, state.server.keep_versions()) {
            (Some(0), _) => {
                return Err(CoreError::new(
                    "VALIDATION_ERROR",
                    "keep has to be 1 or more",
                ))
            }
            (Some(keep), _) => keep,
            (None, 0) => DEFAULT_KEEP,
            (None, keep) => keep,
        };
        let rule = crate::manifest_index_stub::KeepRule {
            keep,
            previous: None,
        };
        let visible = state.index.admin_workers_for_principal(&principal);
        let apps: std::collections::BTreeSet<String> =
            visible.into_iter().map(|worker| worker.name).collect();
        let mut old = Vec::new();
        for app in &apps {
            old.extend(state.index.old_versions(app, &rule)?);
        }
        let (versions, failures) = match query.apply {
            true => {
                let author = Author::new(&principal, credential_is_session(&headers));
                remove(&state, old, &rule, &author).await
            }
            false => (measure(old).await?, Vec::new()),
        };
        Ok(json!({
            "keep": keep,
            "applied": query.apply,
            "bytes": versions.iter().map(|version| version.bytes).sum::<u64>(),
            "versions": versions,
            "failures": failures,
        }))
    }
    .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerVersionQuery {
    version: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteWorkerQuery {
    version: Option<String>,
    /// (EDG-221) With the data and the secrets of the app.
    #[serde(default)]
    purge: bool,
}

/// What an app leaves behind when its versions go.
struct Leftovers {
    data: bool,
    secrets: Vec<String>,
}

/// (EDG-221) Looks at everything that `purge` removes and refuses before
/// anything leaves, so that an account never deletes half of an app.
async fn purge_leftovers(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    name: &str,
) -> Result<Leftovers, CoreError> {
    let data = state
        .server
        .data_folders()
        .is_some_and(|folders| folders.has_data(name));
    if data {
        sqld_require_real_root(state, headers)
            .await
            .map_err(|refused| refused.err)?;
    }
    let secrets = match state.server.app_secrets() {
        Some(vault) if vault.is_available() => {
            let app = name.to_owned();
            let kept = vault.in_turn(move |vault| vault.list(&app)).await?;
            // The database of a managed app stays, and so does its credential.
            let managed = state.server.sqld_service().is_some();
            kept.into_iter()
                .map(|secret| secret.name)
                .filter(|secret| !managed || secret != crate::sqld_provision::SQLD_TOKEN_SECRET)
                .collect()
        }
        _ => Vec::new(),
    };
    if !secrets.is_empty() {
        require_permission(principal, "secrets:write")?;
        require_secret_worker_scope(principal, name)?;
    }
    Ok(Leftovers { data, secrets })
}

/// The versions are gone: a failure here is told next to what left, never as
/// if nothing had happened. The same request again tries what stayed.
async fn purge(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    name: &str,
    leftovers: Leftovers,
    body: &mut serde_json::Value,
) {
    let mut failures = Vec::new();
    if leftovers.data {
        let since = std::time::Instant::now();
        let removed = match (state.server.data_folders(), state.server.workerd()) {
            (Some(folders), Some(runtime)) => folders.remove(runtime, &state.index, name).await,
            _ => Err(CoreError::new(
                crate::workerd_data::DATA_UNAVAILABLE,
                "this installation does not run apps on workerd",
            )),
        };
        record_data_event(
            &state.server.operational_events(),
            "workerd.data_deleted",
            name,
            since.elapsed(),
            &removed,
            |removed| format!("{} bytes", removed.bytes),
        );
        match removed {
            Ok(removed) => {
                body["data"] = json!("deleted");
                body["backups"] = json!(removed.backups);
            }
            Err(error) => {
                body["data"] = json!("kept");
                failures.push(error.message);
            }
        }
    }
    if leftovers.secrets.is_empty() {
        if !failures.is_empty() {
            body["failures"] = json!(failures);
        }
        return;
    }
    let (app, index) = (name.to_owned(), state.index.clone());
    let vault = app_secrets_vault(state);
    let (removed, error) = match vault {
        Ok(vault) => vault
            .in_turn(move |vault| {
                let mut removed = Vec::new();
                for secret in leftovers.secrets {
                    // Somebody installed the app again in the meantime.
                    if index.worker_refs().iter().any(|worker| worker.name == app) {
                        let again =
                            CoreError::new("DEPLOY_IN_PROGRESS", "the app is installed again");
                        return Ok((removed, Some(again)));
                    }
                    match vault.delete(&app, &secret) {
                        Ok(true) => removed.push(secret),
                        Ok(false) => {}
                        Err(error) => return Ok((removed, Some(error))),
                    }
                }
                Ok((removed, None))
            })
            .await
            .unwrap_or_else(|error| (Vec::new(), Some(error))),
        Err(error) => (Vec::new(), Some(error)),
    };
    for secret in &removed {
        state
            .server
            .operational_events()
            .record(secret_operational_event(
                "secret.deleted",
                request_id_from_headers(headers),
                principal,
                name,
                secret,
            ));
    }
    body["secrets"] = json!(if error.is_none() { "deleted" } else { "kept" });
    failures.extend(error.map(|error| error.message));
    if !failures.is_empty() {
        body["failures"] = json!(failures);
    }
}

async fn delete_worker_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<DeleteWorkerQuery>,
    mcp: ViaMarker,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:delete")?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        if query.purge && query.version.is_some() {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "version and purge cannot be used together",
            ));
        }
        let visible = require_visible_worker(&state, &principal, &name, query.version.as_deref());
        let leftovers = match query.purge {
            // An app whose versions already left may still have the rest.
            true if visible.is_ok()
                || (state.index.worker_version_dirs(&name).is_err()
                    && require_secret_worker_scope(&principal, &name).is_ok()) =>
            {
                Some(purge_leftovers(&state, &headers, &principal, &name).await?)
            }
            _ => None,
        };
        let leftovers = match (&visible, leftovers) {
            (Err(_), Some(left)) if left.data || !left.secrets.is_empty() => {
                let mut body = json!({
                    "name": name, "versions": [], "recycledProcesses": 0, "status": "deleted",
                });
                purge(&state, &headers, &principal, &name, left, &mut body).await;
                return Ok(body);
            }
            (_, leftovers) => leftovers,
        };
        visible?;
        let version = query.version.as_deref();
        // (EDG-221) O default antes da remoção, para a linha de histórico.
        let default_before = state
            .index
            .resolve_public_worker(&name, None)
            .ok()
            .map(|worker| worker.version);
        let errors = state.server.worker_errors();
        let mut removed = false;
        let deleted = delete_worker_and(&state.index, &name, version, None, || {
            errors.forget(&name, version);
            removed = true;
        });
        // Also when something failed after the versions left the index.
        let recycled = match removed {
            true => state.pool.recycle_worker(&name, version).await,
            false => 0,
        };
        let deleted = deleted?;
        // (EDG-221) Uma linha por versão que saiu, depois do sucesso: uma
        // remoção recusada não deixa linha. O default que serve depois é o
        // que restou (nenhum, quando o app inteiro saiu).
        let default_after = state
            .index
            .resolve_public_worker(&deleted.name, None)
            .ok()
            .map(|worker| worker.version);
        for left in &deleted.versions {
            record_deployment(
                &state,
                &principal,
                &headers,
                mcp.0,
                DeployAction::Removed,
                &deleted.name,
                Some(left.clone()),
                default_before.clone(),
                default_after.clone(),
                None,
            )
            .await;
        }
        let mut body = json!({
            "name": deleted.name,
            "versions": deleted.versions,
            "recycledProcesses": recycled,
            "status": "deleted",
        });
        // (EDG-153) The versions are gone; the data are not.
        let folders = state.server.data_folders();
        let left = state
            .index
            .worker_refs()
            .iter()
            .any(|worker| worker.name == name);
        if !left && folders.is_some_and(|data| data.has_data(&name)) {
            body["data"] = json!("kept");
        }
        if let Some(leftovers) = leftovers {
            purge(&state, &headers, &principal, &name, leftovers, &mut body).await;
        }
        Ok(body)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn promote_worker(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerVersionQuery>,
    mcp: ViaMarker,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:promote")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        require_visible_worker(&state, &principal, &name, None)?;
        let eligible = public_versions(&state, &name)?;
        let version = query.version.ok_or_else(|| {
            CoreError::new(
                "PROMOTE_VERSION_REQUIRED",
                format!(
                    "version query parameter is required; eligible public versions: {}",
                    format_versions(&eligible)
                ),
            )
        })?;
        let promoted = persist_default_version(&state.index, &name, &version)?;
        let worker = promoted.info;
        // (EDG-221) Promover para o default corrente não move nada: nenhuma
        // linha. Mudar o default é registrado sempre, inclusive de volta a
        // uma versão mais antiga — o que mudou foi o comportamento servido.
        if promoted.previous_default.as_ref() != Some(&worker.version) {
            record_deployment(
                &state,
                &principal,
                &headers,
                mcp.0,
                DeployAction::Switched,
                &worker.name,
                Some(worker.version.clone()),
                promoted.previous_default.clone(),
                Some(worker.version.clone()),
                None,
            )
            .await;
        }
        // (EDG-12) prewarm the promoted version's min-processes floor in the
        // background; the response never waits for it.
        let prewarm = schedule_min_process_prewarm(&state, &worker.name, &worker.version);
        let retirement = retire_superseded_versions(
            &state,
            &worker.name,
            &worker.version,
            promoted.previous_default.as_deref(),
        );
        let mut body = json!({
            "name": worker.name,
            "version": worker.version,
            "defaultVersion": worker.version,
            "eligibleVersions": eligible,
            "status": "promoted",
            "prewarm": prewarm,
            "retired": retirement.retired,
            "removing": crate::old_versions::remove_after_a_change(
                &state,
                &worker.name,
                promoted.previous_default.as_deref(),
                crate::old_versions::Author::new(&principal, credential_is_session(&headers)),
            ),
        });
        if let Some(code) = retirement.error {
            body["retireError"] = json!(code);
        }
        Ok(body)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-221) A nota do histórico do install: uma linha de quem publicou. No
/// máximo `MAX_NOTE_CHARS` depois de aparada, sem caractere que quebre a
/// linha ou escondam texto ([`crate::deployments::breaks_one_line`]: controles,
/// marcas invisíveis de direção/formato, separadores de linha/parágrafo; os
/// joiners U+200C/U+200D passam) — qualquer outra forma é 400 antes de
/// qualquer escrita. O que se guarda é a nota depois de `redact_message`: um
/// segredo que o EdgeR entregou a um app não entra no histórico em claro.
/// Nota vazia não é nota.
fn validated_install_note(note: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(note) = note.map(str::trim) else {
        return Ok(None);
    };
    if note.is_empty() {
        return Ok(None);
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!("note must be at most {MAX_NOTE_CHARS} characters"),
        ));
    }
    if note.chars().any(breaks_one_line) {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "note must be one line, without control or invisible characters",
        ));
    }
    Ok(Some(crate::known_secrets::redact_message(note)))
}

/// (EDG-221) O único ponto de escrita do histórico: HTTP e MCP chegam ao
/// MESMO handler (o self-dispatch é um Request de verdade), então um ponto
/// vale para os dois canais. Quem fez e por onde saem daqui, do principal
/// autenticado e da credencial do request — o chamador não os passa. Uma
/// sessão da console é conhecida pelo token (`SESSION_PREFIX`): o principal
/// sozinho não diz (o root da console tem o principal do root). A falha do
/// store nunca falha nem desfaz a mudança: um `warn` e a mudança fica.
#[allow(clippy::too_many_arguments)]
async fn record_deployment(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    headers: &HeaderMap,
    mcp: bool,
    action: DeployAction,
    app: &str,
    version: Option<String>,
    previous_default: Option<String>,
    default: Option<String>,
    note: Option<String>,
) {
    let Some(store) = state.server.deployments() else {
        return;
    };
    let session = credential_is_session(headers);
    let actor_kind = actor_of(principal, session);
    let record = DeploymentRecord {
        app: app.to_string(),
        version,
        previous_default,
        default,
        action,
        actor_kind,
        actor_name: principal.name.clone(),
        actor_key_id: (actor_kind == ActorKind::Key).then_some(principal.id as i64),
        via: via_of(session, mcp).to_string(),
        note,
    };
    if let Err(failure) = store.record(record).await {
        tracing::warn!(
            app = %app,
            reason = failure.reason,
            "deployments history: the row was not written"
        );
    }
}

/// Whether the credential of the request is a console session: `authenticate`
/// only accepts a token starting with [`crate::console_auth::SESSION_PREFIX`]
/// as a session, so the prefix IS the truth of the channel for the history
/// (EDG-221) — the root of the console carries the root principal, and the
/// principal alone cannot tell the two apart.
fn credential_is_session(headers: &HeaderMap) -> bool {
    crate::auth::extract_api_key(headers)
        .is_some_and(|credential| credential.starts_with(crate::console_auth::SESSION_PREFIX))
}

/// (EDG-221) A consulta da listagem do histórico: `limit` de 1 a 100
/// (default 20) e `before` com o `next` da página anterior — ids estritamente
/// mais antigos, nunca a linha repetida nem pulada.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentsQuery {
    limit: Option<u32>,
    before: Option<i64>,
}

fn deployments_unavailable() -> CoreError {
    CoreError::new(
        "DEPLOYMENTS_UNAVAILABLE",
        "the deployments store cannot be read right now",
    )
}

/// (EDG-221) For each app that the credential sees, the change that put the
/// version that answers now in its place: when and by whom, for the list of
/// apps in one request. An app without a version that answers, or whose
/// change is from before the history, is not in the answer.
async fn list_live_deployments(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:read")?;
        let apps: std::collections::BTreeSet<String> = state
            .index
            .admin_workers_for_principal(&principal)
            .into_iter()
            .map(|worker| worker.name)
            .collect();
        let defaults = apps
            .into_iter()
            .filter_map(|app| {
                let version = state.index.resolve_default_version(&app)?;
                Some((app, version))
            })
            .collect();
        let mut live = match state.server.deployments() {
            Some(store) => store
                .live(defaults)
                .await
                .map_err(|_| deployments_unavailable())?,
            None => Vec::new(),
        };
        for deployment in &mut live {
            // The version answers now, so it is in the installation.
            deployment.row.installed = true;
        }
        hide_names_from_keys(
            &principal,
            credential_is_session(&headers),
            live.iter_mut().map(|deployment| &mut deployment.row),
        );
        Ok(json!({ "live": live }))
    }
    .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-221) O histórico de mudanças de um app, da mais nova para a mais
/// antiga: quem (pessoa, key ou root, pelo canal certo), quando e o que.
/// Sem o arquivo do store: histórico vazio, não erro. O app que saiu da
/// instalação continua respondendo enquanto houver linha; sem linha nem app
/// é 404. O nome de quem fez é para as pessoas: uma API key só vê o nome da
/// própria key (ver [`crate::deployments::hide_names_from_keys`]).
async fn list_worker_deployments(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<DeploymentsQuery>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:read")?;
        validate_secret_route_worker_name(&name)?;
        require_secret_worker_scope(&principal, &name)?;
        let limit = query.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "limit must be between 1 and 100",
            ));
        }
        let before = match query.before {
            None => None,
            Some(value) if value >= 1 => Some(value),
            Some(_) => {
                return Err(CoreError::new(
                    "VALIDATION_ERROR",
                    "before must be a deployment id",
                ))
            }
        };
        let store = state.server.deployments().cloned();
        // A row more than the page: `next` only names a cursor when an older
        // row really exists, never when the last page is exactly full.
        let rows = match &store {
            Some(store) => store
                .page(&name, limit + 1, before)
                .await
                .map_err(|_| deployments_unavailable())?,
            None => None,
        };
        let has_history = match &store {
            Some(store) => store
                .has_rows(&name)
                .await
                .map_err(|_| deployments_unavailable())?,
            None => false,
        };
        // As versões instaladas agora: o que decide `installed` de cada linha
        // e o que é `unrecorded`.
        let indexed: Vec<String> = state
            .index
            .admin_workers()
            .into_iter()
            .filter(|worker| worker.name == name)
            .map(|worker| worker.version)
            .collect();
        if indexed.is_empty() && !has_history {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("worker not found: {name}"),
            ));
        }
        let recorded = match &store {
            Some(store) => store
                .recorded_versions(&name)
                .await
                .map_err(|_| deployments_unavailable())?,
            None => Vec::new(),
        };
        let mut deployments = rows.unwrap_or_default();
        let has_more = deployments.len() > limit as usize;
        deployments.truncate(limit as usize);
        hide_names_from_keys(
            &principal,
            credential_is_session(&headers),
            &mut deployments,
        );
        for row in &mut deployments {
            row.installed = row
                .version
                .as_deref()
                .is_some_and(|version| indexed.iter().any(|there| there == version));
        }
        // Versões da instalação sem NENHUMA linha: de antes do histórico, ou
        // postas no disco por outra instalação. Da mais nova para a mais
        // antiga, como a própria listagem; o que não é semver vale por baixo.
        let mut unrecorded: Vec<String> = indexed
            .iter()
            .filter(|version| !recorded.iter().any(|there| there == *version))
            .cloned()
            .collect();
        unrecorded.sort_by(|left, right| {
            let key = |version: &String| (semver::Version::parse(version).ok(), version.clone());
            key(right).cmp(&key(left))
        });
        let next = if has_more {
            deployments.last().map(|row| row.id)
        } else {
            None
        };
        Ok(json!({
            "name": name,
            "defaultVersion": state.index.resolve_default_version(&name),
            "deployments": deployments,
            "unrecorded": unrecorded,
            "next": next,
        }))
    }
    .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-38) Cofre de segredos de app: o valor NUNCA sai por estas rotas —
/// a listagem traz só nomes e datas, e a escrita/leitura do valor acontece
/// no spawn do processo do worker que declara o nome no manifest. Sem a
/// chave mestra (`EDGER_SECRETS_KEY_FILE`) o cofre é indisponível: 503
/// `SECRETS_UNAVAILABLE` (não é 404: o estado é da instância, não do
/// segredo).
fn app_secrets_vault(
    state: &OrchestratorState,
) -> Result<std::sync::Arc<crate::app_secrets::AppSecretVault>, CoreError> {
    state.server.app_secrets().cloned().ok_or_else(|| {
        CoreError::new(
            "SECRETS_UNAVAILABLE",
            "the app secrets vault is not configured on this instance (EDGER_SECRETS_KEY_FILE)",
        )
    })
}

/// (EDG-38 emenda 1 / F1) O escopo da chave vale para o `{name}` da rota
/// com o MESMO predicado único das outras rotas por worker — namespace
/// (derivado de `@scope/name`) E escopo de `workers` da chave, via
/// `ManifestIndex::principal_can_access_worker_name`. O worker NÃO precisa
/// estar instalado: o app grava o segredo antes do install que o declara.
/// Fora do escopo: 403 (a rota não vira 404 mentiroso sobre workers que
/// existem mas não são do chamador).
fn require_secret_worker_scope(principal: &ApiKeyPrincipal, name: &str) -> Result<(), CoreError> {
    if principal.is_root
        || crate::manifest_index_stub::ManifestIndex::principal_can_access_worker_name(
            principal, name,
        )
    {
        Ok(())
    } else {
        Err(CoreError::new(
            "FORBIDDEN",
            format!("worker scope does not cover: {name}"),
        ))
    }
}

/// (EDG-38 emenda 1 / F5, emenda 2 / R2) O `{name}` das rotas de segredo
/// passa pela regra de nome de worker do manifest — `name` simples ou
/// `@scope/name` — sem caracteres de controle, no máximo uma `/` (e só no
/// formato `@scope/name`), sem segmento `.`/`..` e sem espaço no começo ou
/// no fim de cada parte. Qualquer outra forma: 400.
fn validate_secret_route_worker_name(name: &str) -> Result<(), CoreError> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "worker name must not be empty or contain control characters",
        ));
    }
    // (R2) cada parte separada por `/`: sem espaço nas bordas e nem `.`
    // nem `..` — um nome de worker não é um caminho.
    for part in name.split('/') {
        if part != part.trim() {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "worker name parts must not have leading or trailing spaces",
            ));
        }
        if part == "." || part == ".." {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "worker name parts must not be `.` or `..`",
            ));
        }
    }
    // (R2) no máximo UM `/`, e só no formato `@scope/name` (scope não vazio
    // a partir do `@`, nome local não vazio e sem `/` — `@acme/a/b` não é
    // um nome de worker válido).
    if let Some((scope, local)) = name.split_once('/') {
        if !scope.starts_with('@')
            || scope.trim_start_matches('@').is_empty()
            || local.is_empty()
            || local.contains('/')
        {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "worker name must be `name` or `@scope/name`",
            ));
        }
    }
    Ok(())
}

/// Evento operacional do cofre (`secret.written` / `secret.deleted`): tem
/// worker, o NOME do segredo e o id da chave que agiu — NUNCA o valor.
fn secret_operational_event(
    kind: &'static str,
    request_id: Option<String>,
    principal: &ApiKeyPrincipal,
    worker: &str,
    secret: &str,
) -> crate::observability::OperationalEventInput {
    crate::observability::OperationalEventInput {
        source: crate::observability::OperationalEventSource::Orchestrator,
        kind: kind.into(),
        level: crate::observability::OperationalEventLevel::Info,
        namespace: None,
        worker: Some(worker.to_string()),
        version: None,
        process_id: None,
        request_id,
        trace_id: None,
        outcome: Some("ok".into()),
        status: None,
        duration_ms: None,
        timeout_ms: None,
        code: None,
        message: Some(format!("{secret} (actor api key id {})", principal.id)),
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    }
}

#[derive(Debug, Default, Deserialize)]
struct AppEnvQuery {
    version: Option<String>,
    /// Start the processes of the version again, with the new variables.
    #[serde(default)]
    recycle: bool,
}

#[derive(Deserialize)]
struct WriteAppEnvPayload {
    value: String,
}

async fn list_app_env(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<AppEnvQuery>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "files:read")?;
        let version = query
            .version
            .as_deref()
            .ok_or_else(|| CoreError::validation("version", "version is required"))?;
        require_visible_worker(&state, &principal, &name, Some(version))?;
        let worker = worker_version(&state, &name, version)?;
        let mut variables = worker.config.env_sources.list();
        // Not given to the app, so not one of its variables.
        variables.retain(|variable| !worker.config.secrets.contains(&variable.name));
        Ok(json!({ "name": name, "version": version, "variables": variables }))
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// What a route does to one variable of a version.
enum EnvChange {
    Write(String),
    Remove,
    /// Forget the choice of the operator: the value of the package, if it has one.
    Restore,
}

/// (EDG-60) The three writes. The running processes keep the variables that they
/// started with; the next ones get the new, and `recycle=true` starts them now.
async fn change_app_env(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    (name, variable): (&str, &str),
    query: &AppEnvQuery,
    change: EnvChange,
) -> Result<Value, CoreError> {
    let version = query
        .version
        .as_deref()
        .ok_or_else(|| CoreError::validation("version", "version is required"))?;
    let (base, info) = resolve_worker_dir(state, principal, name, Some(version))?;
    if info.origin != WorkerOrigin::User {
        return Err(CoreError::new(
            "FORBIDDEN",
            "the variables of a core app cannot be changed; publish a new core overlay version instead",
        ));
    }
    edger_core::env_vars::validate_env_name(variable)?;
    let kind = match &change {
        EnvChange::Write(_) => "env.written",
        EnvChange::Remove => "env.removed",
        EnvChange::Restore => "env.restored",
    };
    {
        let root = base
            .parent()
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
        let _slot = crate::deploy::claim_worker_mutation_slot(root, name, version)?;
        refuse_change_before_release(&state.index, principal, name, version)?;
        // With the slot held: nobody installs over it from here on.
        let mut config = worker_version(state, name, version)?.config;
        if config.secrets.iter().any(|secret| secret == variable) {
            return Err(CoreError::validation(
                "name",
                format!("the app declares {variable} as a secret; write it there"),
            ));
        }
        let mut settings = crate::app_env::read_settings(&base)?;
        config.set_env(settings.clone());
        let has = config.env.contains_key(variable);
        let in_package = config.env_sources.of_the_package().contains_key(variable);
        let known = match change {
            EnvChange::Write(value) => {
                settings.operator.insert(variable.into(), Some(value));
                true
            }
            EnvChange::Remove if in_package => {
                settings.operator.insert(variable.into(), None);
                has
            }
            EnvChange::Remove => settings.operator.remove(variable).is_some() && has,
            EnvChange::Restore => settings.operator.remove(variable).is_some(),
        };
        if !known {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("{name}@{version} has no such change or variable: {variable}"),
            ));
        }
        crate::app_env::write_settings(&base, &settings)?;
        state.index.set_env(name, version, settings)?;
    }
    let mut event = secret_operational_event(
        kind,
        request_id_from_headers(headers),
        principal,
        name,
        variable,
    );
    event.version = Some(version.to_string());
    state.server.operational_events().record(event);
    let mut answer = json!({
        "name": name,
        "version": version,
        "variable": variable,
        "status": kind.trim_start_matches("env."),
    });
    if query.recycle {
        let recycled = state.pool.recycle_worker(name, Some(version)).await;
        answer["recycled"] = json!(recycled);
        answer["prewarm"] = json!(schedule_min_process_prewarm(state, name, version));
    }
    Ok(answer)
}

/// The credential, before the body is read.
async fn authorize_env_change(
    state: &OrchestratorState,
    headers: &HeaderMap,
    method: &str,
    query: &AppEnvQuery,
) -> Result<ApiKeyPrincipal, CoreError> {
    let principal = authenticate(state, headers).await?;
    require_permission(&principal, "files:write")?;
    if query.recycle {
        require_permission(&principal, "workers:toggle")?;
    }
    validate_admin_mutation_security(method, headers, &principal)?;
    Ok(principal)
}

async fn write_app_env(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, variable)): Path<(String, String)>,
    Query(query): Query<AppEnvQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authorize_env_change(&state, &headers, "PUT", &query).await?;
        // The message never repeats the body.
        let payload: WriteAppEnvPayload = serde_json::from_slice(&body).map_err(|_| {
            CoreError::new("VALIDATION_ERROR", "body must be {\"value\": \"<string>\"}")
        })?;
        edger_core::env_vars::validate_env_value(&payload.value)?;
        let change = EnvChange::Write(payload.value);
        change_app_env(
            &state,
            &headers,
            &principal,
            (&name, &variable),
            &query,
            change,
        )
        .await
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn remove_app_env(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, variable)): Path<(String, String)>,
    Query(query): Query<AppEnvQuery>,
) -> Response {
    let result = async {
        let principal = authorize_env_change(&state, &headers, "DELETE", &query).await?;
        let change = EnvChange::Remove;
        change_app_env(
            &state,
            &headers,
            &principal,
            (&name, &variable),
            &query,
            change,
        )
        .await
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn restore_app_env(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, variable)): Path<(String, String)>,
    Query(query): Query<AppEnvQuery>,
) -> Response {
    let result = async {
        let principal = authorize_env_change(&state, &headers, "POST", &query).await?;
        let change = EnvChange::Restore;
        change_app_env(
            &state,
            &headers,
            &principal,
            (&name, &variable),
            &query,
            change,
        )
        .await
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// An app version asks for a version of a secret that is not in the vault.
const SECRET_VERSION_MISSING: &str = "SECRET_VERSION_MISSING";
const SECRET_IN_USE: &str = "SECRET_IN_USE";

/// `NAME (version N)` for each one that `asked` has and the vault does not.
fn missing_secret_versions(
    secrets: &[crate::app_secrets::AppSecretMeta],
    asked: &std::collections::BTreeMap<String, u32>,
) -> Vec<String> {
    let there = |name: &String, version: &u32| {
        let mut named = secrets.iter().filter(|secret| secret.name == *name);
        named.any(|secret| secret.versions.iter().any(|it| it.version == *version))
    };
    asked
        .iter()
        .filter(|(name, version)| !there(name, version))
        .map(|(name, version)| format!("{name} (version {version})"))
        .collect()
}

/// (EDG-66) Such a version would never start.
async fn refuse_missing_secret_versions(
    state: &OrchestratorState,
    worker: &edger_core::WorkerRef,
) -> Result<(), CoreError> {
    let asked = &worker.config.secret_versions;
    if asked.is_empty() {
        return Ok(());
    }
    let name = worker.name.clone();
    let secrets = app_secrets_vault(state)?
        .in_turn(move |vault| vault.list(&name))
        .await?;
    let missing = missing_secret_versions(&secrets, asked);
    if missing.is_empty() {
        return Ok(());
    }
    Err(CoreError::new(
        SECRET_VERSION_MISSING,
        format!(
            "secretVersions asks for what is not in the vault: {}",
            missing.join(", ")
        ),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeAppSecretQuery {
    /// (EDG-67) Give the new value now to the versions that follow the secret.
    #[serde(default)]
    recycle: bool,
}

#[derive(Debug, Deserialize)]
struct RestoreAppSecretQuery {
    version: Option<u32>,
    #[serde(default)]
    recycle: bool,
}

/// (EDG-67) The enabled versions of the app whose processes have the value in use
/// of `secret` start again, one version after the other, each with the drain of a
/// recycle. A version that asks for a number of the secret keeps its value and its
/// processes, and a WASM app reads the value at each execution.
async fn recycle_followers_of_secret(
    state: &OrchestratorState,
    name: &str,
    secret: &str,
) -> Vec<Value> {
    let mut recycled = Vec::new();
    for worker in state.index.worker_refs() {
        let config = &worker.config;
        let declares = config.secrets.iter().chain(&config.workerd_secrets);
        if worker.name != name
            || !config.enabled
            || !worker.kind.uses_process_backend()
            || config.secret_versions.contains_key(secret)
            || !declares.into_iter().any(|declared| declared == secret)
        {
            continue;
        }
        let released = state
            .pool
            .recycle_worker(&worker.name, Some(&worker.version))
            .await;
        let prewarm = schedule_min_process_prewarm(state, &worker.name, &worker.version);
        recycled.push(json!({
            "version": worker.version,
            "recycled": released,
            "prewarm": prewarm,
        }));
    }
    recycled
}

/// The secret already had that version of the external vault: there is no event.
const UNCHANGED: &str = "secret.unchanged";

/// The end of every change of a value: the event, and the processes when asked for.
async fn secret_changed(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    kind: &'static str,
    (name, secret, version): (&str, &str, u32),
    recycle: bool,
) -> Value {
    if kind != UNCHANGED {
        state
            .server
            .operational_events()
            .record(secret_operational_event(
                kind,
                request_id_from_headers(headers),
                principal,
                name,
                &format!("{secret} version {version}"),
            ));
    }
    let mut answer = json!({
        "worker": name,
        "secret": secret,
        "status": kind.trim_start_matches("secret."),
        "version": version,
    });
    if recycle {
        answer["recycled"] = json!(recycle_followers_of_secret(state, name, secret).await);
    }
    answer
}

/// (EDG-67) `POST …/secrets/{secret}/restore?version=N`: the value of an earlier
/// version is in use again, without anybody knowing it.
async fn restore_app_secret(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, secret)): Path<(String, String)>,
    Query(query): Query<RestoreAppSecretQuery>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "secrets:write")?;
        if query.recycle {
            require_permission(&principal, "workers:toggle")?;
        }
        validate_admin_mutation_security("POST", &headers, &principal)?;
        validate_secret_route_worker_name(&name)?;
        require_secret_worker_scope(&principal, &name)?;
        let vault = app_secrets_vault(&state)?;
        validate_app_secret_name(&secret)?;
        let version = query
            .version
            .ok_or_else(|| CoreError::validation("version", "version is required"))?;
        let (worker, key) = (name.clone(), secret.clone());
        let index = state.index.clone();
        let restored = vault
            .in_turn(move |vault| {
                let keep = index.asked_secret_versions(&worker, &key)?;
                vault.restore(&worker, &key, version, &keep.into_keys().collect())
            })
            .await?
            .ok_or_else(|| {
                CoreError::new(
                    "NOT_FOUND",
                    format!("version {version} of the secret {secret} not found"),
                )
            })?;
        let changed = (name.as_str(), secret.as_str(), restored);
        let kind = "secret.restored";
        Ok(secret_changed(&state, &headers, &principal, kind, changed, query.recycle).await)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Deserialize)]
struct WriteAppSecretPayload {
    value: String,
}

// (F3) o valor de um segredo nunca pode vazar por um log/erro que imprima
// o payload: a implementação de `Debug` redige.
impl std::fmt::Debug for WriteAppSecretPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteAppSecretPayload")
            .field("value", &"<redacted>")
            .finish()
    }
}

async fn write_app_secret(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, secret)): Path<(String, String)>,
    Query(query): Query<ChangeAppSecretQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        // (F3) autenticar e autorizar ANTES de ler o corpo: um chamador sem
        // credencial recebe 401 antes de qualquer parse.
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "secrets:write")?;
        if query.recycle {
            require_permission(&principal, "workers:toggle")?;
        }
        validate_admin_mutation_security("PUT", &headers, &principal)?;
        validate_secret_route_worker_name(&name)?;
        require_secret_worker_scope(&principal, &name)?;
        let vault = app_secrets_vault(&state)?;
        // (F3) parse manual com mensagem fixa que NUNCA ecoa o corpo:
        // body malformado, campo ausente ou tipo errado dão o mesmo 400.
        let payload: WriteAppSecretPayload = serde_json::from_slice(&body).map_err(|_| {
            CoreError::new("VALIDATION_ERROR", "body must be {\"value\": \"<string>\"}")
        })?;
        validate_app_secret_name(&secret)?;
        if payload.value.is_empty() {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "secret value must not be empty",
            ));
        }
        if payload.value.len() > crate::app_secrets::MAX_SECRET_VALUE_BYTES {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                format!(
                    "secret value must have at most {} bytes (16 KiB)",
                    crate::app_secrets::MAX_SECRET_VALUE_BYTES
                ),
            ));
        }
        let (worker, key) = (name.clone(), secret.clone());
        let index = state.index.clone();
        let version = vault
            .in_turn(move |vault| {
                // In the turn: an install that asks for a version is in the index
                // before it waits for its own turn to look at the vault, so either
                // this keeps the version or the install finds it missing.
                let keep = index.asked_secret_versions(&worker, &key)?;
                vault.write(&worker, &key, &payload.value, &keep.into_keys().collect())
            })
            .await?;
        // Rotação: o novo valor vale no PRÓXIMO spawn. Os processos que rodam
        // agora só o recebem com `recycle=true` (EDG-67) ou com `POST
        // /api/admin/workers/{name}/recycle?version=<v>` (EDG-16) — a
        // escrita NUNCA recicla sozinha.
        let changed = (name.as_str(), secret.as_str(), version);
        let kind = "secret.written";
        Ok(secret_changed(&state, &headers, &principal, kind, changed, query.recycle).await)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BindAppSecretPayload {
    key: String,
    field: String,
    version: Option<u32>,
}

fn external_vault_error(error: edger_core::SecretProviderError) -> CoreError {
    CoreError::new(error.code(), error.reason())
}

/// Who may change where a secret is, and the two vaults. The credential comes first,
/// as in the write of a value.
async fn external_secret_change(
    state: &OrchestratorState,
    headers: &HeaderMap,
    (method, permission): (&str, &str),
    (name, secret): (&str, &str),
    recycle: bool,
) -> Result<
    (
        ApiKeyPrincipal,
        std::sync::Arc<crate::app_secrets::AppSecretVault>,
        std::sync::Arc<dyn edger_core::SecretProvider>,
    ),
    CoreError,
> {
    let principal = authenticate(state, headers).await?;
    require_permission(&principal, permission)?;
    if recycle {
        require_permission(&principal, "workers:toggle")?;
    }
    validate_admin_mutation_security(method, headers, &principal)?;
    validate_secret_route_worker_name(name)?;
    require_secret_worker_scope(&principal, name)?;
    let vault = app_secrets_vault(state)?;
    validate_app_secret_name(secret)?;
    let provider = vault
        .provider()
        .ok_or_else(|| external_vault_error(edger_core::SecretProviderError::Unavailable))?;
    Ok((principal, vault, provider))
}

/// The reference, which was just read in the external vault, is in use from now on.
async fn put_reference(
    state: &OrchestratorState,
    vault: &std::sync::Arc<crate::app_secrets::AppSecretVault>,
    (name, secret): (&str, &str),
    reference: edger_core::SecretReference,
    instead_of: Option<u32>,
) -> Result<(u32, bool), CoreError> {
    let (worker, key) = (name.to_owned(), secret.to_owned());
    let index = state.index.clone();
    vault
        .in_turn(move |vault| {
            let keep = index.asked_secret_versions(&worker, &key)?;
            let keep = keep.into_keys().collect();
            vault.bind(&worker, &key, &reference, instead_of, &keep)
        })
        .await
}

/// (EDG-69) `PUT …/secrets/{secret}/reference`: the value of the secret is, from now
/// on, the one of a key in the folder of the app in the external vault. Without a
/// version, the newest one of this moment, which then does not change by itself.
async fn bind_app_secret(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, secret)): Path<(String, String)>,
    Query(query): Query<ChangeAppSecretQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        let app = (name.as_str(), secret.as_str());
        let access = ("PUT", "secrets:bind");
        let (principal, vault, provider) =
            external_secret_change(&state, &headers, access, app, query.recycle).await?;
        // The message never repeats the body: it could be a value sent by mistake.
        let payload: BindAppSecretPayload = serde_json::from_slice(&body).map_err(|_| {
            CoreError::new(
                "VALIDATION_ERROR",
                "body must be {\"key\": \"<string>\", \"field\": \"<string>\", \"version\": <number, optional>}",
            )
        })?;
        edger_core::validate_reference_key(&payload.key)?;
        edger_core::validate_reference_field(&payload.field)?;
        let reference = match payload.version {
            Some(version) => {
                let (key, field) = (payload.key, payload.field);
                let reference = edger_core::SecretReference { key, field, version };
                reference.validate()?;
                // Only to know that it is there.
                provider.read(&name, &reference).await.map(|_| reference)
            }
            None => provider.newest(&name, &payload.key, &payload.field).await,
        }
        .map_err(external_vault_error)?;
        let stored = put_reference(&state, &vault, app, reference.clone(), None).await?;
        let (version, is_new) = stored;
        let kind = if is_new { "secret.bound" } else { UNCHANGED };
        let changed = (name.as_str(), secret.as_str(), version);
        let mut answer =
            secret_changed(&state, &headers, &principal, kind, changed, query.recycle).await;
        answer["reference"] = json!(reference);
        Ok::<_, CoreError>(answer)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

const SECRET_NOT_REFERENCE: &str = "SECRET_NOT_REFERENCE";
const SECRET_CHANGED: &str = "SECRET_CHANGED";

/// (EDG-69) `POST …/secrets/{secret}/rotate`: the same key and field, in the version
/// that is now the newest one of the external vault.
async fn rotate_app_secret(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, secret)): Path<(String, String)>,
    Query(query): Query<ChangeAppSecretQuery>,
) -> Response {
    let result = async {
        let app = (name.as_str(), secret.as_str());
        let access = ("POST", "secrets:rotate");
        let (principal, vault, provider) =
            external_secret_change(&state, &headers, access, app, query.recycle).await?;
        let worker = name.clone();
        let secrets = vault.in_turn(move |vault| vault.list(&worker)).await?;
        let in_use = secrets.into_iter().find(|one| one.name == secret);
        let in_use = in_use.ok_or_else(|| {
            CoreError::new("NOT_FOUND", format!("secret not found: {secret}"))
        })?;
        let was = in_use.reference.ok_or_else(|| {
            CoreError::new(
                SECRET_NOT_REFERENCE,
                format!("the value of {secret} is in EdgeR, not in the external vault; write the new value"),
            )
        })?;
        let newest = provider.newest(&name, &was.key, &was.field).await;
        let reference = newest.map_err(external_vault_error)?;
        let instead_of = Some(in_use.version);
        let stored = put_reference(&state, &vault, app, reference.clone(), instead_of).await?;
        let (version, is_new) = stored;
        let kind = if is_new { "secret.rotated" } else { UNCHANGED };
        let changed = (name.as_str(), secret.as_str(), version);
        // Also when nothing changed: the processes may be from before the last change.
        let mut answer =
            secret_changed(&state, &headers, &principal, kind, changed, query.recycle).await;
        answer["reference"] = json!(reference);
        Ok::<_, CoreError>(answer)
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn list_app_secrets(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "secrets:read")?;
        validate_secret_route_worker_name(&name)?;
        require_secret_worker_scope(&principal, &name)?;
        let vault = app_secrets_vault(&state)?;
        let secrets = vault.in_turn(move |vault| vault.list(&name)).await?;
        Ok::<_, CoreError>(json!(secrets))
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn delete_app_secret(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path((name, secret)): Path<(String, String)>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "secrets:write")?;
        validate_admin_mutation_security("DELETE", &headers, &principal)?;
        validate_secret_route_worker_name(&name)?;
        require_secret_worker_scope(&principal, &name)?;
        let vault = app_secrets_vault(&state)?;
        validate_app_secret_name(&secret)?;
        let (worker, key) = (name.clone(), secret.clone());
        let index = state.index.clone();
        let removed = vault
            .in_turn(move |vault| {
                // (EDG-66) Without its version, such a version of the app does not
                // start.
                let asked = index.asked_secret_versions(&worker, &key)?;
                if !asked.is_empty() {
                    let versions: Vec<String> = asked.into_values().flatten().collect();
                    return Err(CoreError::new(
                        SECRET_IN_USE,
                        format!(
                            "secretVersions of {worker} {} asks for this secret; delete that version of the app first",
                            versions.join(", ")
                        ),
                    ));
                }
                vault.delete(&worker, &key)
            })
            .await?;
        if !removed {
            return Err(CoreError::new(
                "NOT_FOUND",
                format!("secret not found: {secret}"),
            ));
        }
        let request_id = request_id_from_headers(&headers);
        state
            .server
            .operational_events()
            .record(secret_operational_event(
                "secret.deleted",
                request_id,
                &principal,
                &name,
                &secret,
            ));
        Ok(json!({ "worker": name, "secret": secret, "status": "deleted" }))
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

// ───────────── EDG-54 (15e): banco SQLD gerenciado por worker ─────────────
//
// Três rotas EXATAS, só root REAL (nunca o `root_principal` do open mode):
//   GET|PUT /api/admin/workers/{name}/database
//   POST    /api/admin/workers/{name}/database/backup
// Nada vem do visitante além de `quotaBytes` (PUT): sem versão, namespace,
// URL, JWT, chave ou query. O dono é montado SÓ de referências instaladas do
// índice (nome integral + namespace RBAC). Ordem: credencial real → gate de
// senha → root → guard de mutação → query → serviço registrado → dono do
// índice → body limitado (lido só aqui) → compatibilidade (PUT) → serviço.
// Toda resposta das três rotas (inclusive 401/403/405/413) é `no-store`.
// A API nunca recicla nem encerra processos: o vínculo vale no próximo spawn.

/// Teto do body do PUT/POST (bytes), lido em streaming e só após a auth.
const SQLD_BODY_LIMIT: usize = 1024;

struct SqldApiError {
    status: StatusCode,
    err: CoreError,
}

impl SqldApiError {
    fn new(status: StatusCode, code: &str, message: &str) -> Self {
        Self {
            status,
            err: CoreError::new(code, message),
        }
    }

    fn invalid(message: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "INVALID_SQLD_REQUEST", message)
    }

    fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "SQLD_UNAVAILABLE",
            "managed database service is unavailable",
        )
    }

    fn conflict() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "SQLD_CONFLICT",
            "managed database conflicts with the current state or configuration",
        )
    }

    fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "managed database not found",
        )
    }
}

impl From<CoreError> for SqldApiError {
    fn from(err: CoreError) -> Self {
        Self {
            status: map_error_status(&err),
            err,
        }
    }
}

/// The answer to a failure of the service. The client gets a static text, and the
/// log says which failure it was: these errors are names, without any value.
fn sqld_failure(
    worker: &str,
    operation: &'static str,
    error: crate::sqld_provision::SqldProvisionError,
) -> SqldApiError {
    let answer = sqld_service_error(error);
    tracing::warn!(
        worker,
        operation,
        reason = ?error,
        code = %answer.err.code,
        "managed database request failed"
    );
    answer
}

/// Mapeamento EXAUSTIVO (sem `_`) dos erros do serviço para status estáticos;
/// nenhum texto do serviço/SQLD nem `Debug` aninhado chega ao cliente.
fn sqld_service_error(error: crate::sqld_provision::SqldProvisionError) -> SqldApiError {
    use crate::sqld_provision::SqldProvisionError as E;
    use crate::sqld_registry::SqldRegistryError as R;
    match error {
        E::Backup(crate::sqld_backup::SqldBackupError::TooLarge) => SqldApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "SQLD_BACKUP_TOO_LARGE",
            "managed database backup exceeds its size limit",
        ),
        E::Backup(
            crate::sqld_backup::SqldBackupError::Timeout
            | crate::sqld_backup::SqldBackupError::AdmissionTimeout,
        ) => SqldApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "SQLD_BACKUP_TIMEOUT",
            "managed database backup deadline exceeded",
        ),
        E::InvalidQuota => SqldApiError::invalid("quotaBytes is not acceptable"),
        E::TokenConflict
        | E::TokenMissing
        | E::QuotaConflict
        | E::BudgetExceeded
        | E::KeyConflict
        | E::MissingRemote
        | E::NotReady
        | E::QuotaMismatch => SqldApiError::conflict(),
        E::NotFound => SqldApiError::not_found(),
        E::KeyNotVisible => SqldApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "SQLD_UNAVAILABLE",
            "the namespace exists on the database server without a key: try again; if it goes on, it may belong to somebody else: read the guide of the managed database before removing it there",
        ),
        E::Unavailable
        | E::InvalidConfig
        | E::InvalidOrigin
        | E::CreateNotVisible
        | E::DataTimeout
        | E::DataTransport
        | E::DataStatus
        | E::DataInvalid
        | E::DataTooLarge
        | E::Busy
        | E::Internal
        | E::Vault
        | E::Admin(_)
        | E::Backup(_) => SqldApiError::unavailable(),
        E::Registry(inner) => match inner {
            R::InvalidQuota => SqldApiError::invalid("quotaBytes is not acceptable"),
            R::QuotaConflict
            | R::BudgetExceeded
            | R::NamespaceCollision
            | R::InvalidTransition
            | R::NotProven
            | R::PublicKeyMismatch
            | R::Conflict => SqldApiError::conflict(),
            R::NotFound => SqldApiError::not_found(),
            R::InvalidWorker
            | R::InvalidRbacNamespace
            | R::InvalidBudget
            | R::BudgetMismatch
            | R::Integrity
            | R::UnsupportedSchema
            | R::ForeignDatabase
            | R::UnsafePath
            | R::WeakPermissions
            | R::UnsafeJournalMode
            | R::Busy
            | R::Storage
            | R::Unsupported
            | R::Signer(_) => SqldApiError::unavailable(),
        },
    }
}

/// `no-store` em TODA resposta das rotas (camada da rota: cobre também o 405).
async fn sqld_no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn sqld_response(headers: &HeaderMap, result: Result<serde_json::Value, SqldApiError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => admin_error(error.status, &error.err, headers),
    }
}

/// Credencial REAL: `authenticate_headers` (nunca o atalho do open mode e
/// nunca o header interno), depois o gate de senha, depois `is_root`.
async fn sqld_require_real_root(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<ApiKeyPrincipal, SqldApiError> {
    let principal = state
        .auth
        .authenticate_headers(headers)
        .await?
        .ok_or_else(|| CoreError::new("UNAUTHORIZED", "missing or invalid API key"))?;
    state.auth.require_password_changed(headers).await?;
    if !principal.is_root {
        return Err(CoreError::new("FORBIDDEN", "admin API requires root credentials").into());
    }
    Ok(principal)
}

struct SqldTarget {
    service: std::sync::Arc<crate::sqld_provision::SqldProvisionService>,
    owner: crate::sqld_provision::SqldOwner,
    versions: Vec<edger_core::WorkerRef>,
}

/// Auth + guards + serviço + dono do índice, SEM tocar no body. Nenhum
/// `ensure`/`backup` acontece aqui.
async fn sqld_target(
    state: &OrchestratorState,
    headers: &HeaderMap,
    method: &str,
    uri: &axum::http::Uri,
    name: &str,
) -> Result<SqldTarget, SqldApiError> {
    let principal = sqld_require_real_root(state, headers).await?;
    validate_admin_mutation_security(method, headers, &principal)?;
    if uri.query().is_some() {
        return Err(SqldApiError::invalid("query parameters are not accepted"));
    }
    let service = state
        .server
        .sqld_service()
        .cloned()
        .ok_or_else(SqldApiError::unavailable)?;
    // Qualquer referência core do nome nega (403), antes do 404.
    if state
        .index
        .admin_workers()
        .iter()
        .any(|info| info.name == name && info.origin != WorkerOrigin::User)
    {
        return Err(CoreError::new("FORBIDDEN", "core workers have no managed database").into());
    }
    let versions: Vec<edger_core::WorkerRef> = state
        .index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.name == name)
        .collect();
    let Some(first) = versions.first() else {
        return Err(CoreError::new("NOT_FOUND", "worker not found").into());
    };
    let owner = crate::sqld_provision::SqldOwner::new(first.name.clone(), first.namespace.clone());
    Ok(SqldTarget {
        service,
        owner,
        versions,
    })
}

/// Lê o body com teto DURO em streaming: o `Content-Length` acima do teto é
/// recusado sem ler nada, e um body sem tamanho (chunked) é abandonado no
/// primeiro byte além do teto.
async fn sqld_read_body(
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<Bytes, SqldApiError> {
    use http_body_util::{BodyExt, LengthLimitError, Limited};
    let too_large = || {
        SqldApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INVALID_SQLD_REQUEST",
            "request body is too large",
        )
    };
    if let Some(value) = headers.get(axum::http::header::CONTENT_LENGTH) {
        let length = value
            .to_str()
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or_else(|| SqldApiError::invalid("invalid content-length"))?;
        if length > SQLD_BODY_LIMIT as u64 {
            return Err(too_large());
        }
    }
    match Limited::new(body, SQLD_BODY_LIMIT).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(error) if error.downcast_ref::<LengthLimitError>().is_some() => Err(too_large()),
        Err(_) => Err(SqldApiError::invalid("request body could not be read")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SqldPutBody {
    quota_bytes: u64,
}

/// Só um OBJETO JSON: o serde aceitaria `[16777216]` (sequência) para uma
/// struct, então o primeiro byte útil precisa ser `{`.
fn sqld_is_json_object(bytes: &[u8]) -> bool {
    bytes.trim_ascii_start().first() == Some(&b'{')
}

fn sqld_state_name(state: crate::sqld_registry::SqldRegistryState) -> &'static str {
    use crate::sqld_registry::SqldRegistryState as S;
    match state {
        S::Intent => "intent",
        S::Proven => "proven",
        S::Ready => "ready",
        S::Conflict => "conflict",
    }
}

fn sqld_database_json(
    metadata: &crate::sqld_provision::SqldProvisionMetadata,
) -> serde_json::Value {
    json!({
        "state": sqld_state_name(metadata.state),
        "sqlNamespace": metadata.sql_namespace,
        "quotaBytes": metadata.quota_bytes,
    })
}

fn sqld_backup_json(artifact: &crate::sqld_backup::BackupArtifact) -> serde_json::Value {
    use crate::sqld_backup::RetentionStatus as T;
    json!({
        "fileName": artifact.file_name,
        "bytes": artifact.bytes,
        "sha256": artifact.sha256,
        "retention": match artifact.retention {
            T::Complete => "complete",
            T::Incomplete => "incomplete",
        },
    })
}

async fn get_worker_database(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    uri: axum::http::Uri,
) -> Response {
    let result = async {
        let target = sqld_target(&state, &headers, "GET", &uri, &name).await?;
        let metadata = target
            .service
            .metadata(&target.owner)
            .await
            .map_err(|error| sqld_failure(&name, "read", error))?;
        Ok(json!({
            "database": metadata.as_ref().map(sqld_database_json),
            "activation": "nextSpawn",
        }))
    }
    .await;
    sqld_response(&headers, result)
}

async fn put_worker_database(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    request: Request<axum::body::Body>,
) -> Response {
    let result = async {
        let (parts, body) = request.into_parts();
        let target = sqld_target(&state, &headers, "PUT", &parts.uri, &name).await?;
        let bytes = sqld_read_body(&headers, body).await?;
        let payload: SqldPutBody = Some(&bytes[..])
            .filter(|bytes| sqld_is_json_object(bytes))
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .ok_or_else(|| SqldApiError::invalid("body must be {\"quotaBytes\": <integer>}"))?;
        if payload.quota_bytes < crate::sqld_registry::MIN_QUOTA_BYTES
            || !payload
                .quota_bytes
                .is_multiple_of(crate::sqld_registry::QUOTA_ALIGN_BYTES)
            || i64::try_from(payload.quota_bytes).is_err()
        {
            return Err(SqldApiError::invalid("quotaBytes is not acceptable"));
        }
        // Compatibilidade de TODAS as versões instaladas do nome ANTES de
        // qualquer ensure (nada é reservado nem criado em caso de conflito).
        // Pura: não reescreve versões nem ignora pinned/staged/disabled.
        let origin = state
            .server
            .sqld_data_origin()
            .ok_or_else(SqldApiError::unavailable)?;
        for version in &target.versions {
            crate::managed_database_config::apply_managed_database_config(version, origin)
                .map_err(|error| {
                    let answer = SqldApiError::conflict();
                    tracing::warn!(
                        worker = name,
                        version = version.version,
                        operation = "provision",
                        reason = ?error,
                        code = %answer.err.code,
                        "managed database request failed"
                    );
                    answer
                })?;
        }
        let outcome = target
            .service
            .ensure_to_the_end(&target.owner, payload.quota_bytes, move |error| {
                sqld_failure(&name, "provision", error)
            })
            .await?;
        Ok(json!({
            "database": sqld_database_json(&outcome.metadata),
            "activation": "nextSpawn",
            "initialBackup": outcome.initial_backup.as_ref().map(sqld_backup_json),
        }))
    }
    .await;
    sqld_response(&headers, result)
}

async fn backup_worker_database(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    request: Request<axum::body::Body>,
) -> Response {
    let result = async {
        let (parts, body) = request.into_parts();
        let target = sqld_target(&state, &headers, "POST", &parts.uri, &name).await?;
        let bytes = sqld_read_body(&headers, body).await?;
        if !bytes.iter().all(u8::is_ascii_whitespace) {
            let empty_object = sqld_is_json_object(&bytes)
                && matches!(
                    serde_json::from_slice::<serde_json::Value>(&bytes),
                    Ok(serde_json::Value::Object(map)) if map.is_empty()
                );
            if !empty_object {
                return Err(SqldApiError::invalid("body must be empty or {}"));
            }
        }
        let artifact = target
            .service
            .backup(&target.owner)
            .await
            .map_err(|error| sqld_failure(&name, "backup", error))?;
        Ok(json!({ "backup": sqld_backup_json(&artifact) }))
    }
    .await;
    sqld_response(&headers, result)
}

struct WorkerdDataTarget {
    folders: crate::workerd_data::DataFolders,
    runtime: std::sync::Arc<edger_isolation::workerd::WorkerdRuntime>,
}

/// Who calls comes first, and then whether this installation runs workerd.
async fn workerd_data_target(
    state: &OrchestratorState,
    headers: &HeaderMap,
    method: &str,
) -> Result<WorkerdDataTarget, SqldApiError> {
    let principal = sqld_require_real_root(state, headers).await?;
    validate_admin_mutation_security(method, headers, &principal)?;
    let folders = state.server.data_folders();
    let (Some(folders), Some(runtime)) = (folders, state.server.workerd()) else {
        return Err(CoreError::new(
            crate::workerd_data::DATA_UNAVAILABLE,
            "this installation does not run apps on workerd",
        )
        .into());
    };
    Ok(WorkerdDataTarget {
        folders: folders.clone(),
        runtime: std::sync::Arc::clone(runtime),
    })
}

/// (EDG-221) Where the version that answers keeps its data, how much the app
/// takes and when its newest copy was made. It reads the whole folder.
async fn get_worker_data(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    uri: axum::http::Uri,
) -> Response {
    let result = async {
        let target = workerd_data_target(&state, &headers, "GET").await?;
        if uri.query().is_some() {
            return Err(SqldApiError::invalid("query parameters are not accepted"));
        }
        let installed = state.index.worker_refs();
        // The data of an app outlive every version of it.
        if !installed.iter().any(|worker| worker.name == name) && !target.folders.has_data(&name) {
            return Err(
                CoreError::new("NOT_FOUND", "there is no app and no data with this name").into(),
            );
        }
        let answers = state.index.resolve_public_worker(&name, None).ok();
        let version = answers.as_ref().map(|worker| worker.version.clone());
        let summary = target
            .folders
            .summary(&target.runtime, &name, answers)
            .await?;
        let stores: Vec<_> = summary
            .stores
            .iter()
            .map(|store| json!({ "kind": store.kind, "name": store.name }))
            .collect();
        Ok(json!({
            "version": version,
            "stores": stores,
            "bytes": summary.bytes,
            "lastCopyAt": summary.last_copy.map(|time| time.as_millisecond()),
        }))
    }
    .await;
    data_response(&headers, result)
}

async fn backup_worker_data(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    request: Request<axum::body::Body>,
) -> Response {
    let result = async {
        let (parts, body) = request.into_parts();
        let target = workerd_data_target(&state, &headers, "POST").await?;
        if parts.uri.query().is_some() {
            return Err(SqldApiError::invalid("query parameters are not accepted"));
        }
        if !sqld_read_body(&headers, body).await?.is_empty() {
            return Err(SqldApiError::invalid("the body has to be empty"));
        }
        let since = std::time::Instant::now();
        let copied = target
            .folders
            .back_up(target.runtime, state.server.leadership(), &name)
            .await;
        record_data_event(
            &state.server.operational_events(),
            COPY_EVENT,
            &name,
            since.elapsed(),
            &copied,
            copy_message,
        );
        let copy = copied?;
        Ok(json!({
            "backup": {
                "name": copy.name,
                "bytes": copy.bytes,
                "durationMs": since.elapsed().as_millis() as u64,
            },
        }))
    }
    .await;
    data_response(&headers, result)
}

/// (EDG-212) What can be restored: the copies, and the data that a restore
/// replaced. Of an app that is not installed too.
async fn list_worker_data_backups(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    uri: axum::http::Uri,
) -> Response {
    let result = async {
        let target = workerd_data_target(&state, &headers, "GET").await?;
        if uri.query().is_some() {
            return Err(SqldApiError::invalid("query parameters are not accepted"));
        }
        let kept = target.folders.kept(&target.runtime, &name).await?;
        let backups: Vec<_> = kept
            .iter()
            .map(|one| json!({ "name": one.name, "bytes": one.bytes, "replaced": one.replaced }))
            .collect();
        Ok(json!({ "backups": backups }))
    }
    .await;
    data_response(&headers, result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreDataBody {
    backup: String,
}

/// (EDG-212) The app waits only while its data are exchanged, and what it had can be
/// restored in the same way.
async fn restore_worker_data(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    request: Request<axum::body::Body>,
) -> Response {
    let result = async {
        let (parts, body) = request.into_parts();
        let target = workerd_data_target(&state, &headers, "POST").await?;
        if parts.uri.query().is_some() {
            return Err(SqldApiError::invalid("query parameters are not accepted"));
        }
        let bytes = sqld_read_body(&headers, body).await?;
        let wanted: RestoreDataBody = Some(&bytes[..])
            .filter(|bytes| sqld_is_json_object(bytes))
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .ok_or_else(|| SqldApiError::invalid("body must be {\"backup\": <name of a copy>}"))?;
        let since = std::time::Instant::now();
        let restored = target
            .folders
            .restore(
                target.runtime,
                state.server.leadership(),
                &name,
                &wanted.backup,
            )
            .await;
        record_data_event(
            &state.server.operational_events(),
            "workerd.data_restored",
            &name,
            since.elapsed(),
            &restored,
            |restored| {
                format!(
                    "{} bytes, app without data for {} ms",
                    restored.bytes,
                    restored.away.as_millis()
                )
            },
        );
        let restored = restored?;
        Ok(json!({
            "restored": wanted.backup,
            "bytes": restored.bytes,
            "durationMs": since.elapsed().as_millis() as u64,
            "stoppedMs": restored.away.as_millis() as u64,
            "replaced": restored.replaced,
        }))
    }
    .await;
    data_response(&headers, result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteDataQuery {
    confirm: String,
}

async fn delete_worker_data(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    request: Request<axum::body::Body>,
) -> Response {
    let result = async {
        let (parts, body) = request.into_parts();
        let target = workerd_data_target(&state, &headers, "DELETE").await?;
        let confirmed = Query::<DeleteDataQuery>::try_from_uri(&parts.uri)
            .is_ok_and(|Query(query)| query.confirm == name);
        if !confirmed {
            return Err(SqldApiError::invalid(
                "confirm has to be the name of the app whose data are deleted",
            ));
        }
        if !sqld_read_body(&headers, body).await?.is_empty() {
            return Err(SqldApiError::invalid("the body has to be empty"));
        }
        let since = std::time::Instant::now();
        let removed = target
            .folders
            .remove(&target.runtime, &state.index, &name)
            .await;
        record_data_event(
            &state.server.operational_events(),
            "workerd.data_deleted",
            &name,
            since.elapsed(),
            &removed,
            |removed| format!("{} bytes", removed.bytes),
        );
        let removed = removed?;
        Ok(json!({
            "name": name,
            "freedBytes": removed.bytes,
            "backups": removed.backups,
        }))
    }
    .await;
    data_response(&headers, result)
}

/// The refusals of the request use the words of the database routes, with the
/// code of any other route.
fn data_response(headers: &HeaderMap, result: Result<serde_json::Value, SqldApiError>) -> Response {
    let result = result.map_err(|mut error| {
        if error.err.code == "INVALID_SQLD_REQUEST" {
            error.err.code = "VALIDATION_ERROR".into();
        }
        error
    });
    let busy = matches!(&result, Err(error) if error.err.code == WORKERD_DATA_BUSY);
    let mut response = sqld_response(headers, result);
    if busy {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            HeaderValue::from_static("5"),
        );
    }
    response
}

async fn invoke_worker_root(
    State(state): State<OrchestratorState>,
    Path(name): Path<String>,
    req: Request<axum::body::Body>,
) -> Response {
    invoke_worker_route(state, name, "/".into(), req).await
}
async fn invoke_worker_path(
    State(state): State<OrchestratorState>,
    Path((name, path)): Path<(String, String)>,
    req: Request<axum::body::Body>,
) -> Response {
    let path = format!("/{}", path.trim_start_matches('/'));
    invoke_worker_route(state, name, path, req).await
}

async fn invoke_worker_route(
    state: OrchestratorState,
    name: String,
    rewritten_path: String,
    req: Request<axum::body::Body>,
) -> Response {
    let headers = req.headers().clone();
    let request_id =
        request_id_from_headers(&headers).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let result = async {
        refuse_navigation(&state, &headers)?;
        let principal = authenticate_invoke(&state, &headers).await?;
        require_permission(&principal, "workers:invoke")?;
        validate_admin_mutation_security(req.method().as_str(), &headers, &principal)?;
        let version = invocation_worker_version(&headers)?;
        require_visible_worker(&state, &principal, &name, version.as_deref())?;
        crate::pipeline::invoke_worker(
            &state,
            req,
            request_id,
            &name,
            version.as_deref(),
            rewritten_path,
            principal,
        )
        .await
    }
    .await;
    match result {
        Ok(mut response) => {
            // A browser sends `Sec-Fetch-*` only to HTTPS and to its own
            // machine. Elsewhere the page opens, but without the origin of the
            // console and without scripts. One more policy only restricts.
            if state.index.apps_url().is_some() {
                response.headers_mut().append(
                    axum::http::header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("sandbox"),
                );
            }
            response
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-118) With an address of their own for the apps, no answer of an app is
/// a page at the address of the console, so a browser may call `invoke` but not
/// open it. Without a credential configured nothing else would refuse it.
fn refuse_navigation(state: &OrchestratorState, headers: &HeaderMap) -> Result<(), CoreError> {
    const PAGES: [&str; 6] = [
        "document",
        "embed",
        "fencedframe",
        "frame",
        "iframe",
        "object",
    ];
    let is = |name: &str, wanted: &[&str]| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| wanted.contains(&value.trim()))
    };
    if state.index.apps_url().is_some()
        && (is("sec-fetch-mode", &["navigate"]) || is("sec-fetch-dest", &PAGES))
    {
        return Err(CoreError::new(
            "FORBIDDEN",
            "invoke cannot be opened as a page; open the app at its own address",
        ));
    }
    Ok(())
}

fn invocation_worker_version(headers: &HeaderMap) -> Result<Option<String>, CoreError> {
    let Some(value) = headers.get(ADMIN_WORKER_VERSION_HEADER) else {
        return Ok(None);
    };
    let version = value
        .to_str()
        .map_err(|_| CoreError::new("BAD_REQUEST", "worker version header is not valid UTF-8"))?
        .trim();
    if version.is_empty() {
        return Err(CoreError::new(
            "BAD_REQUEST",
            "worker version header must not be empty",
        ));
    }
    Ok(Some(version.to_string()))
}

fn require_visible_worker(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
) -> Result<(), CoreError> {
    if state
        .index
        .admin_workers_for_principal(principal)
        .into_iter()
        .any(|worker| {
            worker.name == name && version.is_none_or(|version| worker.version == version)
        })
    {
        Ok(())
    } else {
        let target = version
            .map(|version| format!("{name}@{version}"))
            .unwrap_or_else(|| name.to_string());
        Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {target}"),
        ))
    }
}

fn public_versions(state: &OrchestratorState, name: &str) -> Result<Vec<String>, CoreError> {
    let workers = state
        .index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.name == name)
        .collect::<Vec<_>>();
    if workers.is_empty() {
        return Err(CoreError::new(
            "NOT_FOUND",
            format!("worker not found: {name}"),
        ));
    }
    let mut versions = workers
        .into_iter()
        .filter(|worker| worker.config.visibility == WorkerVisibility::Public)
        .map(|worker| worker.version)
        .collect::<Vec<_>>();
    versions.sort();
    Ok(versions)
}

fn format_versions(versions: &[String]) -> String {
    if versions.is_empty() {
        "(none)".into()
    } else {
        versions.join(", ")
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkerHealthCheckResult {
    worker: String,
    version: String,
    path: String,
    method: String,
    trigger: &'static str,
    healthy: bool,
    status: Option<u16>,
    duration_ms: u64,
    code: Option<String>,
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerErrorsQuery {
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObservabilityEventsQuery {
    before: Option<u64>,
    limit: Option<usize>,
    // `u64`: the query string decoder has no `u128` and refuses the request.
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    namespace: Option<String>,
    worker: Option<String>,
    version: Option<String>,
    process_id: Option<String>,
    source: Option<String>,
    kind: Option<String>,
    level: Option<String>,
    outcome: Option<String>,
    status: Option<u16>,
    request_id: Option<String>,
    trace_id: Option<String>,
    cursor: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObservabilitySeriesQuery {
    namespace: Option<String>,
    worker: Option<String>,
    version: Option<String>,
    window_ms: Option<u64>,
    bucket_ms: Option<u64>,
}

struct EventTailState {
    store: crate::observability::OperationalStore,
    receiver: tokio::sync::broadcast::Receiver<u64>,
    query: crate::observability::OperationalEventQuery,
    cursor: u64,
    pending: VecDeque<crate::observability::OperationalEvent>,
    gap_pending: Option<(Option<u64>, Option<u64>)>,
}

impl From<ObservabilityEventsQuery> for crate::observability::OperationalEventQuery {
    fn from(query: ObservabilityEventsQuery) -> Self {
        Self {
            before: query.before,
            limit: query.limit,
            since_ms: query.since_ms.map(u128::from),
            until_ms: query.until_ms.map(u128::from),
            namespace: query.namespace,
            worker: query.worker,
            version: query.version,
            process_id: query.process_id,
            source: query.source,
            kind: query.kind,
            level: query.level,
            outcome: query.outcome,
            status: query.status,
            request_id: query.request_id,
            trace_id: query.trace_id,
            // Escopo não vem da query string: quem o preenche é o handler,
            // com o principal autenticado.
            scope: None,
        }
    }
}

async fn worker_error_summary(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "workers:read")?;
        Ok(principal)
    }) {
        Ok(principal) => {
            // O resumo é indexado por NOME de worker e traz o último erro de
            // cada um: entregá-lo inteiro daria, de uma vez, o inventário
            // alheio e a mensagem de cada falha. Root vê tudo; key escopada vê
            // o próprio pedaço.
            let mut summary = state.server.worker_errors().summary();
            if !principal.is_root {
                summary.retain(|name, _| principal_can_access_worker(&principal, name));
            }
            Json(json!({ "summary": summary })).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn worker_errors(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerErrorsQuery>,
) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "workers:read")?;
        // O erro recente carrega mensagem e stack do worker. Sem este filtro a
        // rota lia pelo NOME cru, então uma key escopada em `a` recebia `200`
        // com os erros de `b` — o único ponto por onde o escopo por worker
        // vazava, já que as vizinhas resolvem o worker antes de responder.
        require_visible_worker(&state, &principal, &name, None)?;
        Ok(principal)
    }) {
        Ok(_) => {
            let limit = query.limit.unwrap_or(10).min(20);
            let errors = state.server.worker_errors().recent(&name, limit);
            Json(json!({ "worker": name, "errors": errors })).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn observability_events(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<ObservabilityEventsQuery>,
) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "observability:read")?;
        Ok(principal)
    }) {
        Ok(principal) => {
            let mut event_query: crate::observability::OperationalEventQuery = query.into();
            event_query.scope = Some(principal);
            Json(state.server.operational_events().query(event_query)).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedOutputParams {
    worker: String,
    version: Option<String>,
    level: Option<String>,
    search: Option<String>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    before: Option<String>,
    limit: Option<usize>,
}

/// (EDG-43) What an app wrote on its console, from the volume, the newest first.
/// An app that wrote nothing and one that does not exist answer the same.
async fn saved_output(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(params): Query<SavedOutputParams>,
) -> Response {
    use crate::saved_output::{Cursor, SavedApp, SavedOutputPage, SavedOutputQuery};

    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "observability:read")?;
        if !crate::manifest_index_stub::ManifestIndex::principal_can_access_worker_name(
            &principal,
            &params.worker,
        ) {
            return Err(CoreError::new(
                "FORBIDDEN",
                "the credential does not have this app in its scope",
            ));
        }
        let before = match params.before.as_deref() {
            Some(cursor) => Some(Cursor::parse(cursor).ok_or_else(|| {
                CoreError::new("VALIDATION_ERROR", "before is not a cursor of this route")
            })?),
            None => None,
        };
        let events = state.server.operational_events();
        let Some(saved) = events.saved_output() else {
            return Ok(json!({ "enabled": false, "lines": [], "nextCursor": null }));
        };
        let query = SavedOutputQuery {
            version: params.version,
            level: params.level,
            search: params.search.filter(|text| !text.is_empty()),
            since_ms: params.since_ms,
            until_ms: params.until_ms,
            before,
            limit: params.limit,
        };
        let app = SavedApp::new(&params.worker);
        let SavedOutputPage { lines, next_cursor } = saved.page(app, query).await?;
        let settings = saved.settings();
        Ok(json!({
            "enabled": true,
            "keepDays": settings.keep.as_secs() / 86_400,
            "maxBytes": settings.max_bytes_per_app,
            "lines": lines,
            "nextCursor": next_cursor,
        }))
    }
    .await;
    match result {
        Ok(body) => ([(CACHE_CONTROL, "no-store")], Json(body)).into_response(),
        Err(err) => {
            let status = match err.code.as_str() {
                "SAVED_OUTPUT_BUSY" => StatusCode::SERVICE_UNAVAILABLE,
                "SAVED_OUTPUT_UNREADABLE" => StatusCode::INTERNAL_SERVER_ERROR,
                "VALIDATION_ERROR" => StatusCode::BAD_REQUEST,
                _ => map_error_status(&err),
            };
            admin_error(status, &err, &headers)
        }
    }
}

async fn observability_series(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<ObservabilitySeriesQuery>,
) -> Response {
    let principal = match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "observability:read")?;
        Ok(principal)
    }) {
        Ok(principal) => principal,
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    let event_query = crate::observability::OperationalEventQuery {
        namespace: query.namespace,
        worker: query.worker,
        version: query.version,
        scope: Some(principal),
        ..Default::default()
    };
    Json(state.server.operational_events().series(
        event_query,
        query.window_ms.unwrap_or(5 * 60_000),
        query.bucket_ms.unwrap_or(15_000),
    ))
    .into_response()
}

/// (EDG-218) The access statistics of the apps: totals, points, the four top
/// lists and the per-app lines, kept on the volume for `days` days.
/// Permission `observability:read` with the key's worker scope, the same
/// single predicate (`principal_can_access_worker_name`) `list_workers`
/// applies: nothing outside the scope is added up anywhere, and an app out
/// of the scope reads as zeros, never as 404. `range` is `24h` (24 hourly
/// points), `7d` (168 hourly) or `30d` (30 daily); anything else is 400
/// `VALIDATION_ERROR`, as is `version` without `worker`. The module off
/// answers 200 with `enabled: false` and everything zero, without touching
/// a file; a store that cannot be read is 503 `ACCESS_STATS_UNAVAILABLE`.
/// The read runs on its own thread, one at a time, five seconds at most,
/// after asking the writer to flush: the last seconds are in the answer.
#[derive(serde::Deserialize)]
struct AccessStatsQuery {
    range: Option<String>,
    worker: Option<String>,
    namespace: Option<String>,
    version: Option<String>,
}

/// One read at a time over the store.
static ACCESS_READ_TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn observability_access(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<AccessStatsQuery>,
) -> Response {
    let principal = match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "observability:read")?;
        Ok(principal)
    }) {
        Ok(principal) => principal,
        Err(err) => return access_no_store(admin_error(map_error_status(&err), &err, &headers)),
    };
    let range =
        match crate::access_stats::AccessRange::parse(query.range.as_deref().unwrap_or("24h")) {
            Some(range) => range,
            None => {
                let err = CoreError::validation("range", "expected 24h, 7d or 30d");
                return access_no_store(admin_error(StatusCode::BAD_REQUEST, &err, &headers));
            }
        };
    if query.version.is_some() && query.worker.is_none() {
        let err = CoreError::validation("version", "version needs worker");
        return access_no_store(admin_error(StatusCode::BAD_REQUEST, &err, &headers));
    }
    let Some(stats) = state.server.access_stats() else {
        let report = crate::access_stats::AccessReport::disabled(range);
        let report = if query.worker.is_some() {
            report.without_apps()
        } else {
            report
        };
        return access_no_store(Json(report).into_response());
    };
    let q = crate::access_stats::AccessQuery {
        range,
        worker: query.worker,
        namespace: query.namespace,
        version: query.version,
    };
    // The writer's memory is part of the answer: ask for the write first.
    stats.flush(std::time::Duration::from_millis(400));
    let turn = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ACCESS_READ_TURN.acquire(),
    )
    .await
    {
        Ok(Ok(turn)) => turn,
        _ => return access_no_store(access_unavailable(&headers)),
    };
    let path = stats.db_path().to_path_buf();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            crate::access_stats::read_report(&path, &q, &|name| {
                crate::manifest_index_stub::ManifestIndex::principal_can_access_worker_name(
                    &principal, name,
                )
            })
        }),
    )
    .await;
    match read {
        Ok(Ok(Ok(report))) => access_no_store(Json(report).into_response()),
        _ => access_no_store(access_unavailable(&headers)),
    }
}

fn access_unavailable(headers: &HeaderMap) -> Response {
    let err = CoreError::new(
        "ACCESS_STATS_UNAVAILABLE",
        "the access statistics store cannot be read right now",
    );
    admin_error(StatusCode::SERVICE_UNAVAILABLE, &err, headers)
}

fn access_no_store(mut res: Response) -> Response {
    res.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    res
}

/// (EDG-34) The cron jobs the scheduler tracks, for operators who cannot
/// read the logs. Permission `observability:read` (root passes); the list
/// is filtered by the key's worker scope — the same single predicate
/// (`principal_can_access_worker_name`) `list_workers`
/// (`admin_workers_for_principal`) applies per entry (emenda 2), applied
/// to each job's NAME rather than to index presence: a removed worker
/// whose job is still draining stays visible (with `version: null`) for
/// root and for the keys whose scope covers the name, and hidden from the
/// rest. Each item carries the job
/// identity, its `state` (`active`/`draining`), the `version` the
/// unversioned route resolves to AT QUERY TIME (the same `resolve_worker`
/// the tick uses; `null` when it does not resolve) and `nextRunAt` (the
/// wall-clock rendering of the monotonic deadline the task is waiting
/// for, RFC 3339 UTC; `null` while draining),
/// ordered by worker, schedule, path and method. `enabled` is `true` only
/// while the scheduler will actually dispatch — started and with the
/// Bearer root configured — and goes back to `false` when the supervisor
/// ends (emenda 2).
async fn list_cron_jobs(State(state): State<OrchestratorState>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "observability:read")?;
        Ok(principal)
    }) {
        Ok(principal) => {
            // The same worker-scope choke point `list_workers` applies —
            // the SINGLE predicate on (principal, full worker name), the
            // one `admin_workers_for_principal` uses per entry (EDG-34
            // emenda 2). It is applied to the job's NAME, not to index
            // presence: a removed worker whose job is still draining keeps
            // its name in scope and stays visible (with `version: null`),
            // while a key whose scope does not cover the name sees none
            // of its jobs.
            let metrics = state.server.cron_metrics();
            let jobs = metrics.jobs().jobs;
            let principal = principal.clone();
            let jobs = cron_job_entries(
                jobs,
                |name| {
                    crate::manifest_index_stub::ManifestIndex::principal_can_access_worker_name(
                        &principal, name,
                    )
                },
                |name| state.index.resolve_default_version(name),
            );
            Json(json!({
                "enabled": metrics.scheduler_enabled(),
                "jobs": jobs,
            }))
            .into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

/// (EDG-34) The job entries of the `GET /api/admin/cron/jobs` response:
/// the snapshot jobs that pass `scope_ok` (the key's worker scope, the
/// same single predicate `list_workers` applies — applied to the job's
/// NAME, so a removed worker whose job is still draining stays visible)
/// and, for each, its identity, the `version` the unversioned route
/// resolves to AT QUERY TIME through `resolve_version` (`null` when it
/// does not resolve) and `nextRunAt` (the wall-clock rendering of the
/// monotonic deadline the task is waiting for, RFC 3339 UTC).
///
/// (EDG-34 round 4, F1) The version of each worker NAME is resolved at
/// most ONCE per request: the scope filter runs first (a name out of
/// scope is never resolved) and the local memo, discarded with this call,
/// caches the first resolution per name — a manifest with many `cron[]`
/// entries costs O(distinct workers) per request, not O(jobs²).
fn cron_job_entries(
    jobs: Vec<crate::cron::CronJobInfo>,
    scope_ok: impl Fn(&str) -> bool,
    resolve_version: impl Fn(&str) -> Option<String>,
) -> Vec<serde_json::Value> {
    let mut memo: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    jobs.into_iter()
        .filter(|job| scope_ok(&job.worker))
        .map(|job| {
            // One resolution per worker NAME per request (F1): the memo
            // entry is only computed (and the name only cloned) on the
            // first job of the name; every later job of the name reuses it.
            let version = match memo.get(&job.worker) {
                Some(cached) => cached.clone(),
                None => {
                    let version = resolve_version(&job.worker);
                    memo.insert(job.worker.clone(), version.clone());
                    version
                }
            };
            json!({
                "worker": job.worker,
                "schedule": job.schedule,
                "path": job.path,
                "method": job.method,
                "version": version,
                "state": job.state.as_str(),
                "nextRunAt": job.next_run_at.map(|at| format!("{at:.3}Z")),
            })
        })
        .collect()
}

async fn observability_events_stream(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Query(query): Query<ObservabilityEventsQuery>,
) -> Response {
    let principal = match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "observability:read")?;
        Ok(principal)
    }) {
        Ok(principal) => principal,
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    let cursor = query.cursor.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
    });
    let store = state.server.operational_events();
    let receiver = store.subscribe();
    let stream = futures_util::stream::unfold(
        EventTailState {
            store,
            receiver,
            query: {
                // O SSE fica aberto emitindo evento a evento: sem o escopo
                // aqui, a assinatura vaza continuamente o que a listagem
                // paginada já não entrega.
                let mut event_query: crate::observability::OperationalEventQuery = query.into();
                event_query.scope = Some(principal);
                event_query
            },
            cursor: cursor.unwrap_or_default(),
            pending: VecDeque::new(),
            gap_pending: None,
        },
        |mut state| async move {
            loop {
                if let Some((oldest, newest)) = state.gap_pending.take() {
                    let payload = json!({
                        "gap": true,
                        "oldestAvailable": oldest,
                        "newestAvailable": newest,
                    });
                    return Some((
                        Ok::<_, Infallible>(
                            Event::default().event("gap").data(payload.to_string()),
                        ),
                        state,
                    ));
                }
                if let Some(event) = state.pending.pop_front() {
                    state.cursor = event.id;
                    let payload = serde_json::to_string(&event).unwrap_or_else(|_| "{}".into());
                    return Some((
                        Ok::<_, Infallible>(
                            Event::default()
                                .id(event.id.to_string())
                                .event("operational_event")
                                .data(payload),
                        ),
                        state,
                    ));
                }

                let tail = state.store.tail(state.query.clone(), state.cursor);
                if tail.gap {
                    state.gap_pending = Some((tail.oldest_available, tail.newest_available));
                    if let Some(oldest) = tail.oldest_available {
                        state.cursor = oldest.saturating_sub(1);
                    }
                }
                state.pending = tail.events.into();
                if state.gap_pending.is_some() || !state.pending.is_empty() {
                    continue;
                }
                match state.receiver.recv().await {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

async fn enable_worker(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerVersionQuery>,
    mcp: ViaMarker,
) -> Response {
    worker_mutation(state, headers, name, query.version, Turn::On, mcp.0).await
}

async fn disable_worker(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<DisableQuery>,
    mcp: ViaMarker,
) -> Response {
    let turn = match query.all {
        true => Turn::EveryOff,
        false => Turn::Off,
    };
    worker_mutation(state, headers, name, query.version, turn, mcp.0).await
}

async fn recycle_worker_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerVersionQuery>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:toggle")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let version = query
            .version
            .as_deref()
            .ok_or_else(|| CoreError::validation("version", "version is required"))?;
        require_visible_worker(&state, &principal, &name, Some(version))?;
        let worker = state
            .index
            .worker_refs()
            .into_iter()
            .find(|worker| worker.name == name && worker.version == version)
            .ok_or_else(|| {
                CoreError::new("NOT_FOUND", format!("worker {name}@{version} not found"))
            })?;
        let recycled = state.pool.recycle_worker(&name, Some(version)).await;
        let prewarm = if worker.config.enabled {
            schedule_min_process_prewarm(&state, &worker.name, &worker.version)
        } else {
            "not_configured"
        };
        Ok(json!({
            "name": name,
            "version": version,
            "recycled": recycled,
            "prewarm": prewarm,
        }))
    }
    .await;
    match result {
        Ok(response) => Json(response).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn run_health_check(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerVersionQuery>,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:invoke")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        require_visible_worker(&state, &principal, &name, query.version.as_deref())?;
        let version = query
            .version
            .as_deref()
            .ok_or_else(|| CoreError::validation("version", "version is required"))?;
        execute_worker_health_check(&state, &name, version, "manual").await
    }
    .await;
    match result {
        Ok(result) => Json(result).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

async fn execute_worker_health_check(
    state: &OrchestratorState,
    name: &str,
    version: &str,
    trigger: &'static str,
) -> Result<WorkerHealthCheckResult, CoreError> {
    let worker = state
        .index
        .worker_refs()
        .into_iter()
        .find(|worker| worker.name == name && worker.version == version)
        .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker {name}@{version} not found")))?;
    let check = worker.config.health_check.clone().ok_or_else(|| {
        CoreError::new(
            "HEALTH_CHECK_NOT_CONFIGURED",
            format!("worker {name}@{version} has no healthCheck configuration"),
        )
    })?;
    let request_id = format!("health-check-{}", uuid::Uuid::new_v4());
    let request = SerializedRequest {
        method: check.method.clone(),
        uri: check.path.clone(),
        headers: vec![
            ("x-request-id".into(), request_id.clone()),
            ("x-edger-health-check".into(), trigger.into()),
        ],
        body: None,
        request_id: request_id.clone(),
        base_href: Some(format!("/{name}/")),
    };
    let started = std::time::Instant::now();
    let dispatch = tokio::time::timeout(
        Duration::from_millis(check.timeout_ms),
        state
            .pool
            .fetch_worker(&worker, request, Some(worker.kind.clone())),
    )
    .await;
    let duration_ms = started.elapsed().as_millis().max(1) as u64;
    let (healthy, status, code, message) = match dispatch {
        Ok(Ok(response)) if (200..400).contains(&response.status) => (
            true,
            Some(response.status),
            None,
            "Health check completed successfully".into(),
        ),
        Ok(Ok(response)) => (
            false,
            Some(response.status),
            Some("HEALTH_CHECK_STATUS".into()),
            format!("Health check returned status {}", response.status),
        ),
        Ok(Err(error)) => (
            false,
            None,
            Some("HEALTH_CHECK_DISPATCH".into()),
            format!("Health check dispatch failed: {error}"),
        ),
        Err(_) => (
            false,
            None,
            Some("HEALTH_CHECK_TIMEOUT".into()),
            format!("Health check exceeded {}ms", check.timeout_ms),
        ),
    };
    state
        .server
        .operational_events()
        .record(crate::observability::OperationalEventInput {
            source: crate::observability::OperationalEventSource::Runtime,
            kind: "health_check".into(),
            level: if healthy {
                crate::observability::OperationalEventLevel::Info
            } else {
                crate::observability::OperationalEventLevel::Error
            },
            namespace: worker.namespace.clone(),
            worker: Some(worker.name.clone()),
            version: Some(worker.version.clone()),
            process_id: None,
            request_id: Some(request_id),
            trace_id: None,
            outcome: Some(if healthy { "healthy" } else { "failed" }.into()),
            status,
            duration_ms: Some(duration_ms),
            timeout_ms: None,
            code: code.clone(),
            message: Some(message.clone()),
            truncated: None,
            dropped_count: None,
            method: None,
            path: None,
            content_type: None,
        });
    Ok(WorkerHealthCheckResult {
        worker: worker.name,
        version: worker.version,
        path: check.path,
        method: check.method,
        trigger,
        healthy,
        status,
        duration_ms,
        code,
        message,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DisableQuery {
    version: Option<String>,
    /// (EDG-221) Every version in one step: the app stops answering.
    #[serde(default)]
    all: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    On,
    Off,
    EveryOff,
}

async fn worker_mutation(
    state: OrchestratorState,
    headers: HeaderMap,
    name: String,
    version: Option<String>,
    turn: Turn,
    mcp: bool,
) -> Response {
    let enabled = turn == Turn::On;
    // workers:toggle, não root: ligar/desligar versões é decisão de tráfego
    // separada do promote (que escolhe a default).
    let auth = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "workers:toggle")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        require_visible_worker(&state, &principal, &name, version.as_deref())?;
        if turn == Turn::EveryOff && version.is_some() {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "version and all cannot be used together",
            ));
        }
        Ok(principal)
    }
    .await;
    // EDG-21: the toggle is persisted inside the version dir (same slot +
    // durable write pattern as the default-version pointer) before the
    // in-memory flag moves; a failed persist leaves memory unchanged and
    // errors here. MCP `enable_worker`/`disable_worker` reach the same
    // route, so they persist through this path too.
    let principal = match auth {
        Ok(principal) => principal,
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    let toggled = match turn {
        Turn::EveryOff => Toggled::EveryOff,
        Turn::On | Turn::Off => Toggled::One(version.as_deref()),
    };
    match persist_worker_enabled_with_changes(&state.index, &name, toggled, enabled, None) {
        Ok(plan) => {
            let worker = plan.info;
            // (EDG-221) An enable or a disable that changed the version the
            // unversioned route answers leaves ONE `switched` row, by the same
            // helper as the promote. Both defaults come from the operation
            // itself, so a change at the same time never mixes into this row.
            // A store failure is one `warn`, never a refused toggle.
            let default_now = plan.default_after;
            if default_now != plan.default_before {
                let row_version = default_now
                    .clone()
                    .unwrap_or_else(|| worker.version.clone());
                record_deployment(
                    &state,
                    &principal,
                    &headers,
                    mcp,
                    DeployAction::Switched,
                    &worker.name,
                    Some(row_version),
                    plan.default_before,
                    default_now,
                    None,
                )
                .await;
            }
            // Persistence succeeded: release every version this operation
            // disabled, including mutual disables from a cPanel enable.
            let mut disabled_versions: Vec<_> = plan
                .changes
                .into_iter()
                .filter(|change| !change.enabled)
                .map(|change| change.version)
                .collect();
            // Repeating disable also releases a process left by an older
            // runtime, even when the flag was already false.
            if !enabled && !disabled_versions.contains(&worker.version) {
                disabled_versions.push(worker.version.clone());
            }
            if enabled {
                state.pool.renew(&worker.name, Some(&worker.version));
            }
            let mut recycled = 0;
            let mut body = json!({});
            if turn == Turn::EveryOff {
                body["versions"] = json!(disabled_versions);
            }
            for version in disabled_versions {
                recycled += state
                    .pool
                    .recycle_worker(&worker.name, Some(&version))
                    .await;
                // An overlapping enable may have won while another version
                // drained. Restore its floor only if it is currently enabled.
                // The target's prewarm is scheduled once below.
                if version != worker.version {
                    schedule_min_process_prewarm(&state, &worker.name, &version);
                }
            }
            // (EDG-12) enable prewarms the min-processes floor in the
            // background; disable never prewarms (the version is inactive,
            // so the helper reports `not_configured`). The response never
            // waits for the prewarm.
            let prewarm = schedule_min_process_prewarm(&state, &worker.name, &worker.version);
            body["code"] = json!("OK");
            body["message"] = json!(match turn {
                Turn::EveryOff => format!("every version of {} is disabled", worker.name),
                Turn::On | Turn::Off => format!(
                    "worker {}@{} {}",
                    worker.name, worker.version, worker.status
                ),
            });
            body["status"] = json!(worker.status);
            body["prewarm"] = json!(prewarm);
            body["recycled"] = json!(recycled);
            Json(body).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerFilesQuery {
    version: Option<String>,
    path: Option<String>,
}

async fn worker_files(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerFilesQuery>,
) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "files:read")?;
        if bundle_artifact_in_sub_path(query.path.as_deref()) {
            return Err(CoreError::new("NOT_FOUND", "path not found"));
        }
        list_worker_files(
            &state,
            &principal,
            &name,
            query.version.as_deref(),
            query.path.as_deref(),
        )
    }) {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

struct WorkerFileDownload {
    bytes: Vec<u8>,
    content_type: &'static str,
    filename: String,
}

const MAX_DOWNLOAD_ENTRIES: usize = 10_000;

async fn download_worker_files(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerFilesQuery>,
) -> Response {
    match authenticate(&state, &headers).await.and_then(|principal| {
        require_permission(&principal, "files:read")?;
        if bundle_artifact_in_sub_path(query.path.as_deref()) {
            return Err(CoreError::new("NOT_FOUND", "path not found"));
        }
        build_worker_file_download(
            &state,
            &principal,
            &name,
            query.version.as_deref(),
            query.path.as_deref(),
        )
    }) {
        Ok(download) => {
            let mut response_headers = HeaderMap::new();
            response_headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static(download.content_type),
            );
            response_headers.insert(
                CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", download.filename))
                    .expect("download filename is sanitized"),
            );
            (response_headers, download.bytes).into_response()
        }
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

// File upload into any user version (internal or public alike): mutability
// is gated by files:write alone and core workers stay read-only. The changed
// worker is recycled before the response so the next invocation observes the
// new files.
async fn upload_worker_files(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerFilesQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "files:write")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let payload = write_worker_files(
            &state,
            &principal,
            &name,
            query.version.as_deref(),
            query.path.as_deref(),
            &body,
        )?;
        drop(body);
        let version = payload
            .get("version")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker version is missing"))?;
        state.pool.recycle_worker(&name, Some(version)).await;
        Ok(payload)
    }
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => {
            let err = with_bounded_message(err);
            admin_error(map_error_status(&err), &err, &headers)
        }
    }
}

// Canonical on-disk directory for a worker@version the principal can see.
fn resolve_worker_dir(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
) -> Result<(std::path::PathBuf, AdminWorkerInfo), CoreError> {
    let workers = state.index.admin_workers_for_principal(principal);
    let worker = workers
        .iter()
        .find(|worker| worker.name == name && version.is_none_or(|value| worker.version == value))
        .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker {name} not found")))?;
    let base = std::fs::canonicalize(&worker.source).map_err(|err| {
        CoreError::new("NOT_FOUND", format!("worker directory unavailable: {err}"))
    })?;
    Ok((base, worker.clone()))
}

// Canonicalize base + sub_path and confirm the result stays within base. The
// links end here (one that ends inside the version is accepted, EDG-106): the
// reader opens the result, relative to base, without following any (EDG-41).
fn resolve_within(base: &std::path::Path, sub_path: &str) -> Result<std::path::PathBuf, CoreError> {
    let requested = if sub_path.is_empty() {
        base.to_path_buf()
    } else {
        base.join(sub_path)
    };
    let target = std::fs::canonicalize(&requested)
        .map_err(|err| CoreError::new("NOT_FOUND", format!("path not found: {err}")))?;
    if !target.starts_with(base) {
        return Err(CoreError::new(
            "FORBIDDEN",
            "path escapes the worker directory",
        ));
    }
    version_dir::reached(Point::ReadResolved);
    Ok(target)
}

fn too_many_levels() -> String {
    format!(
        "the path has more than {} folders one inside the other",
        version_dir::MAX_LEVELS
    )
}

// A link met after `resolve_within` was swapped in since.
fn read_error(err: DirError, code: &str, context: &str) -> CoreError {
    match err {
        DirError::Link => CoreError::new("FORBIDDEN", "path escapes the worker directory"),
        DirError::Io(err) => CoreError::new(code, format!("{context}: {err}")),
    }
}

// EDG-24: `release` runs outside the Deno sandbox as a subprocess with the
// worker's manifest env — declaring it is a root-only privilege. A non-root
// files upload that writes the version-root `manifest.yaml`/`manifest.yml`
// with a non-empty `release` is refused before any file is written. The
// same manifest parser as the rest of the code applies; a manifest that
// does not parse keeps the current behavior (the upload proceeds and the
// invalid manifest surfaces at the next index load).
//
// EDG-24 review (F2/F4): the refusal is MONOTONIC over every root manifest
// entry (both names, any order, duplicates) — a later manifest without
// `release` must not clear an earlier refusal, because the loader picks
// `manifest.yaml` first regardless of zip entry order. Manifest entries are
// read under a hard byte cap (`MAX_MANIFEST_BYTES`), checked against the
// central-directory metadata BEFORE decompressing and enforced on the read
// itself: a read error or a limit hit refuses the upload — it never
// silently authorizes it.
//
// EDG-24 review (G1): the cap is an AGGREGATE budget for ALL root manifest
// entries summed — the sum of the declared sizes is checked before reading
// ANY entry, then the sum of the bytes actually read. A single per-entry
// cap is not enough: 257 duplicated root `manifest.yaml` entries of ~1 MiB
// each (reachable even as `entry{n}/../manifest.yaml` — `enclosed_name`
// normalizes them back to the root) read ~269 MB.
// EDG-24 review (G2): manifest names are compared case-insensitively (ASCII)
// — on case-insensitive filesystems `MANIFEST.YAML` IS the version-root
// manifest.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// EDG-24 (emenda 3): the extra defense for non-root uploads. A root entry
/// whose FOLDED name is a manifest name but whose original name is not
/// exactly `manifest.yaml`/`manifest.yml` in ASCII (a Unicode alias such as
/// `manife\u{17F}t.yaml`) — refused even without `release`, so a Unicode
/// alias of the manifest is never written by a non-root key.
fn uploaded_zip_has_unicode_manifest_alias(zip_bytes: &[u8]) -> Result<bool, CoreError> {
    let mut archive = crate::deploy::open_zip(zip_bytes)?;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("invalid zip entry: {err}"),
            )
        })?;
        let Some(relative) = entry.enclosed_name() else {
            continue;
        };
        if relative
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
        {
            continue;
        }
        let Some(name) = relative.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_root_manifest_name(name) {
            continue;
        }
        if name != "manifest.yaml" && name != "manifest.yml" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every version-root manifest of an uploaded zip that parses, read under the
/// limits above. A manifest that does not parse is left out.
fn uploaded_root_manifests(zip_bytes: &[u8]) -> Result<Vec<WorkerManifest>, CoreError> {
    let mut archive = crate::deploy::open_zip(zip_bytes)?;
    // G1, pass 1: collect the root manifest candidates (same normalization
    // as `extract_zip`: `enclosed_name` — escaping entries are left for
    // `extract_zip` to reject) and their DECLARED sizes.
    let mut candidates: Vec<(usize, u64)> = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("invalid zip entry: {err}"),
            )
        })?;
        let Some(relative) = entry.enclosed_name() else {
            continue;
        };
        if relative
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
        {
            continue;
        }
        let Some(name) = relative.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_root_manifest_name(name) {
            continue;
        }
        // F4/G1: the central-directory size is metadata the uploader
        // controls; the sum over ALL candidates is checked before reading
        // any entry.
        candidates.push((index, entry.size()));
    }
    let declared_total: u64 = candidates.iter().map(|(_, size)| *size).sum();
    if declared_total > MAX_MANIFEST_BYTES as u64 {
        return Err(CoreError::new("PAYLOAD_TOO_LARGE", "manifest too large"));
    }
    // G1, pass 2: read each candidate under a per-entry cap (bounds a
    // single decompression even when the metadata under-reports it) and
    // enforce the AGGREGATE read budget.
    let mut manifests = Vec::new();
    let mut read_total: u64 = 0;
    for (index, _) in &candidates {
        let entry = archive.by_index(*index).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("invalid zip entry: {err}"),
            )
        })?;
        let mut limited = entry.take(MAX_MANIFEST_BYTES as u64 + 1);
        let mut text = String::new();
        limited.read_to_string(&mut text).map_err(|err| {
            CoreError::new(
                "DEPLOY_INVALID_PACKAGE",
                format!("failed to read manifest entry: {err}"),
            )
        })?;
        read_total = read_total.saturating_add(text.len() as u64);
        if read_total > MAX_MANIFEST_BYTES as u64 {
            return Err(CoreError::new("PAYLOAD_TOO_LARGE", "manifest too large"));
        }
        if let Ok(manifest) =
            serde_saphyr::from_str_with_options::<WorkerManifest>(&text, manifest_yaml_options())
        {
            manifests.push(manifest);
        }
    }
    Ok(manifests)
}

fn files_owner<'a>(
    principal: &'a ApiKeyPrincipal,
    worker: &'a AdminWorkerInfo,
) -> ManifestOwner<'a> {
    ManifestOwner {
        principal,
        origin: worker.origin,
        name: &worker.name,
        version: &worker.version,
        advice: "install a new package instead",
    }
}

fn write_worker_files(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
    sub_path: Option<&str>,
    zip_bytes: &[u8],
) -> Result<serde_json::Value, CoreError> {
    let (base, worker) = resolve_worker_dir(state, principal, name, version)?;
    if worker.origin != WorkerOrigin::User {
        return Err(CoreError::new(
            "FORBIDDEN",
            "core worker files are read-only; publish a new core overlay version instead",
        ));
    }
    // files:write is the only mutability gate: any user version (internal or
    // public) accepts the upload.
    let rel = sub_path.unwrap_or("").trim_matches('/');
    if rel.split('/').any(|segment| segment == "..") {
        return Err(CoreError::new(
            "FORBIDDEN",
            "path escapes the worker directory",
        ));
    }
    // Mesmo slot do install/delete, e ANTES de qualquer mutação (inclusive o
    // create_dir_all de subpasta nova): um upload no meio da transação de um
    // force mutaria o candidato e o rollback desfaria o upload em silêncio.
    // Segura até o fim da escrita + bump.
    let mutation_root = base
        .parent()
        .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
    let _slot =
        crate::deploy::claim_worker_mutation_slot(mutation_root, &worker.name, &worker.version)?;
    refuse_change_before_release(&state.index, principal, &worker.name, &worker.version)?;
    // EDG-39: a subpasta nova do `?path=` só nasce na fase 2 — a parte que
    // já existe é aberta segmento a segmento a partir da versão, o resto é
    // criado (e desfeito num rollback) junto com as entradas do zip.
    // EDG-40: nenhum segmento pode ser link simbólico (403 FORBIDDEN).
    let above = segments(std::path::Path::new(rel)).len();
    if above > version_dir::MAX_LEVELS {
        return Err(CoreError::new("BAD_REQUEST", too_many_levels()));
    }
    let (existing_dir, existing, missing) = split_upload_path(&base, rel)?;
    // EDG-24 review (F1): whether the upload lands on the version root is
    // decided by the destination itself, not by the path spelling: `.` and
    // any other alias of the root (a `..` segment is rejected above and a
    // link segment by the split, EDG-40, so nothing else reaches base) get
    // the root guards. A path with a missing segment is never the root.
    let at_version_root = existing.as_os_str().is_empty() && missing.as_os_str().is_empty();
    if !principal.is_root && at_version_root {
        // EDG-24 (emenda 3): a Unicode alias of the manifest name is
        // refused on its own — even without `release` — so it is never
        // written (on APFS it would BE the version-root manifest).
        if uploaded_zip_has_unicode_manifest_alias(zip_bytes)? {
            return Err(CoreError::new(
                "RELEASE_REQUIRES_ROOT",
                "only root may declare a release command",
            ));
        }
    }
    // Read under the manifest limits before the archive is extracted.
    let manifests = at_version_root
        .then(|| uploaded_root_manifests(zip_bytes))
        .transpose()?;
    // EDG-21/EDG-24: uma extração na raiz da versão (por qualquer grafia)
    // nunca escreve os marcadores reservados (estado de operador/EdgeR) —
    // um upload não pode substituí-los; em subcaminhos o nome é arquivo
    // comum e segue para o destino.
    //
    // EDG-39 fase 1: tudo é extraído e validado num staging irmão da versão
    // (mesmo filesystem, para o rename); uma recusa aqui só apaga o staging.
    let staging = upload_staging_dir(mutation_root)?;
    let (mut entries, _) = extract_zip_entries(
        zip_bytes,
        staging.path(),
        at_version_root,
        Below::Levels(above),
    )?;
    // EDG-24/EDG-103/EDG-109: before any write to the version, whoever sends the
    // upload.
    let manifests = manifests.unwrap_or_default();
    if at_version_root {
        refuse_upload_claims(
            &state.index,
            &files_owner(principal, &worker),
            std::path::Path::new(&worker.source),
            staging.path(),
            &manifests,
        )?;
    }
    // EDG-60: a `.env` in the root of the version becomes variables. The file of
    // EdgeR is one more file of the upload, so it is undone with the others.
    let env = if at_version_root {
        import_uploaded_env(
            state,
            &worker,
            &base,
            staging.path(),
            &manifests,
            &mut entries,
        )?
    } else {
        None
    };
    // Fase 2: as entradas vão para a versão na ordem do zip, com rollback.
    let backup = upload_backup_dir(mutation_root)?;
    // EDG-195: the plan, before the first effect and before the
    // reservation, names the steps and the revision this upload is
    // going to write; the next start undoes it.
    let plan = build_upload_plan(
        &base,
        &existing_dir,
        &existing,
        &missing,
        staging.path(),
        &entries,
    )?;
    // EDG-116: the hosts of the new manifest are owned before it is written,
    // and what the disk holds afterwards decides, undone upload included.
    // Everything that can fail from here goes through `settle_claims`.
    if !manifests.is_empty() {
        state
            .index
            .reserve_disk_claims(&worker.name, &worker.version, &manifests)?;
    }
    let applied = apply_staged_upload(
        &existing_dir,
        &existing,
        &missing,
        staging.path(),
        &entries,
        backup,
        &plan,
    );
    let settle = |state: &OrchestratorState| {
        if !manifests.is_empty() {
            settle_claims(&state.index, &worker.name, &worker.version, &base);
        }
        state
            .index
            .settle_workerd_data(&worker.name, &worker.version);
        if env.is_some() {
            settle_env(&state.index, &worker.name, &worker.version, &base);
        }
    };
    let backup = match applied {
        Ok(backup) => backup,
        Err(error) => {
            settle(state);
            return Err(error);
        }
    };
    // Arquivos mudaram: a revisão CAS avança, senão um autosave force com a
    // revisão antiga passaria por cima da edição sem conflito. The plan
    // goes only after this: a crash before it leaves the old revision and
    // the next start undoes; after it, the new revision says finished.
    let completed = complete_staged_upload(backup, &base, &plan);
    settle(state);
    let revision = completed?;
    let mut payload = list_worker_files(state, principal, name, version, sub_path)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert("revision".into(), serde_json::Value::String(revision));
        if let Some(env) = env {
            object.insert("env".into(), json!(env));
        }
    }
    Ok(payload)
}

/// (EDG-60) The `.env` that the upload has in its root leaves `entries`, and the
/// file of EdgeR with its variables takes its place.
fn import_uploaded_env(
    state: &OrchestratorState,
    worker: &AdminWorkerInfo,
    base: &std::path::Path,
    staging: &std::path::Path,
    manifests: &[edger_core::WorkerManifest],
    entries: &mut Vec<crate::deploy::ExtractedEntry>,
) -> Result<Option<crate::app_env::ImportedEnv>, CoreError> {
    let is_dotenv = |entry: &crate::deploy::ExtractedEntry| {
        !entry.is_dir && entry.relative == std::path::Path::new(".env")
    };
    if !entries.iter().any(is_dotenv) {
        return Ok(None);
    }
    let mut config = worker_version(state, &worker.name, &worker.version)?.config;
    // The names that the new manifest declares count too.
    for manifest in manifests {
        config
            .secrets
            .extend(manifest.secrets.iter().flatten().cloned());
        let env = manifest.env.iter().flatten();
        let env = env.map(|(name, value)| (name.clone(), value.clone()));
        config.env_sources.manifest.extend(env);
    }
    let settings = crate::app_env::read_settings(base)?;
    let env = crate::app_env::import_into(staging, &config, settings)?;
    entries.retain(|entry| !is_dotenv(entry));
    let file = std::path::PathBuf::from(crate::app_env::ENV_FILE);
    // Without a variable to keep there is no file.
    if staging.join(&file).is_file() {
        entries.push(crate::deploy::ExtractedEntry {
            relative: file,
            is_dir: false,
        });
    }
    Ok(env)
}

/// What is on the disk is what the next process gets, an undone upload included.
fn settle_env(index: &crate::ManifestIndex, name: &str, version: &str, base: &std::path::Path) {
    let settled = crate::app_env::read_settings(base)
        .and_then(|settings| index.set_env(name, version, settings));
    if let Err(error) = settled {
        tracing::warn!(worker = %name, version = %version, error = %error, "the variables of the version were not read again");
    }
}

fn worker_version(
    state: &OrchestratorState,
    name: &str,
    version: &str,
) -> Result<edger_core::WorkerRef, CoreError> {
    let mut workers = state.index.worker_refs().into_iter();
    workers
        .find(|worker| worker.name == name && worker.version == version)
        .ok_or_else(|| CoreError::new("NOT_FOUND", format!("worker {name}@{version} not found")))
}

// EDG-39: staging and backup dirs of a files upload. Siblings of the version
// dir (the mutation root), so every move is a same-filesystem rename; the
// prefix keeps the scanner and the state export away from them, and the
// `TempDir` removes them on success and failure. EDG-195: the prefixes
// live in `interrupted_uploads` (one place), and say which holds what.
#[cfg(test)]
const UPLOAD_TEMP_PREFIX: &str = crate::interrupted_uploads::UPLOAD_PREFIX;

fn upload_temp_dir_with(
    prefix: &str,
    mutation_root: &std::path::Path,
) -> Result<tempfile::TempDir, CoreError> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(mutation_root)
        .map_err(|err| upload_io(format!("failed to create staging dir: {err}")))
}

#[cfg(test)]
fn upload_temp_dir(mutation_root: &std::path::Path) -> Result<tempfile::TempDir, CoreError> {
    upload_temp_dir_with(UPLOAD_TEMP_PREFIX, mutation_root)
}

fn upload_staging_dir(mutation_root: &std::path::Path) -> Result<tempfile::TempDir, CoreError> {
    upload_temp_dir_with(crate::interrupted_uploads::UPLOAD_NEW_PREFIX, mutation_root)
}

fn upload_backup_dir(mutation_root: &std::path::Path) -> Result<tempfile::TempDir, CoreError> {
    upload_temp_dir_with(crate::interrupted_uploads::UPLOAD_OLD_PREFIX, mutation_root)
}

fn upload_io(message: String) -> CoreError {
    CoreError::new("DEPLOY_IO", message)
}

// EDG-40: below the version dir (`base`), no operation of the upload goes
// through a symbolic link, in an intermediate or in the final component: on
// the version side everything goes through the descriptors of `version_dir`.
// The staging and backup dirs (private and new) stay path-based.
/// What a route answers for a path that cannot be followed.
trait PathRefusal {
    fn path_error(self) -> CoreError;
    fn entry_error(self, entry: &std::path::Path, context: &str) -> CoreError;
}

impl PathRefusal for DirError {
    // A link met by a segment of `?path=` (403) or by a zip entry (400).
    fn path_error(self) -> CoreError {
        match self {
            DirError::Link => CoreError::new("FORBIDDEN", "path crosses a symbolic link"),
            DirError::Io(err) => {
                CoreError::new("BAD_REQUEST", format!("cannot create path: {err}"))
            }
        }
    }

    fn entry_error(self, entry: &std::path::Path, context: &str) -> CoreError {
        match self {
            DirError::Link => CoreError::new(
                "DEPLOY_PATH_DENIED",
                format!("zip entry crosses a symbolic link: {}", entry.display()),
            ),
            DirError::Io(err) => upload_io(format!("{context}: {err}")),
        }
    }
}

// The version dir itself, canonical (`resolve_worker_dir`): refused if it was
// swapped for a link since.
fn open_upload_base(base: &std::path::Path) -> Result<std::os::fd::OwnedFd, CoreError> {
    version_dir::open_canonical_dir(base)
        .map_err(|err| CoreError::new("NOT_FOUND", format!("worker directory unavailable: {err}")))
}

// Splits the `?path=` of an upload into its existing part — opened segment by
// segment from `base` without following links, so a link in any segment
// (pointing inside or outside the version) is 403 FORBIDDEN — and the missing
// segments, created only in phase 2. Every existing segment must be a
// directory: anything else is the same BAD_REQUEST, with the same system
// error, the old `create_dir_all` answered. Nothing here writes to disk; an
// obstacle that disappears in a race leaves its segment missing, and phase 2
// creates it transactionally. Returns the descriptor of the existing part and
// its path relative to `base`.
fn split_upload_path(
    base: &std::path::Path,
    rel: &str,
) -> Result<(std::os::fd::OwnedFd, std::path::PathBuf, std::path::PathBuf), CoreError> {
    let mut dir = open_upload_base(base)?;
    let mut existing = std::path::PathBuf::new();
    let mut missing = std::path::PathBuf::new();
    let segments = segments(std::path::Path::new(rel));
    for (position, segment) in segments.iter().enumerate() {
        if !missing.as_os_str().is_empty() {
            missing.push(segment);
            continue;
        }
        match entry_kind(&dir, segment).map_err(DirError::path_error)? {
            Some(rustix::fs::FileType::Directory) => {
                dir = open_subdir(&dir, segment, READ_DIR).map_err(DirError::path_error)?;
                existing.push(segment);
                continue;
            }
            None => {}
            Some(_) => {
                let is_last = position + 1 == segments.len();
                if let Some(err) = upload_obstacle_error(&dir, segment, is_last) {
                    return Err(err.path_error());
                }
            }
        }
        missing.push(segment);
    }
    Ok((dir, existing, missing))
}

#[cfg(test)]
thread_local! {
    // Runs once right before the error for an obstacle is selected.
    static UPLOAD_BEFORE_OBSTACLE_ERROR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

// EDG-39 review R3: the error the old `create_dir_all` answered for the
// non-directory found at `name` in `dir`, selected with calls that change
// nothing on disk. Below a file it is `Not a directory`; on the last segment
// of the walk it is `File exists`. EDG-40: a link there is
// `DirError::Link`. `None` when the obstacle is gone or became a
// directory (a race): the caller then creates the level through the record.
fn upload_obstacle_error(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    is_last: bool,
) -> Option<DirError> {
    #[cfg(test)]
    if let Some(hook) = UPLOAD_BEFORE_OBSTACLE_ERROR.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    match entry_kind(dir, name) {
        Err(DirError::Link) => Some(DirError::Link),
        Err(DirError::Io(_)) | Ok(None) | Ok(Some(rustix::fs::FileType::Directory)) => None,
        Ok(Some(_)) if is_last => Some(rustix::io::Errno::EXIST.into()),
        Ok(Some(_)) => Some(rustix::io::Errno::NOTDIR.into()),
    }
}

// EDG-39 review F3/F4: the old `fs::write` refused a target it could not open
// for writing (a read-only file, a directory). Opening it the same way, with
// neither `O_TRUNC` nor `O_CREAT`, returns that same system error before
// anything is published; it changes nothing on disk. EDG-39 review R1: the
// caller has already refused anything but a regular file or a directory
// (`statat` without following, in `apply_upload_file`) and the open is
// non-blocking, so a target swapped for a FIFO in a race fails instead of
// waiting for a reader. EDG-40: the open carries `O_NOFOLLOW`, so a target
// swapped for a link in a race is refused (`ELOOP`) instead of opened; the
// metadata (mode, link count) is read from the file that was opened, which
// must still be a regular file.
fn probe_upload_target(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> Result<std::fs::Metadata, DirError> {
    let flags = rustix::fs::OFlags::WRONLY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::NONBLOCK
        | rustix::fs::OFlags::CLOEXEC;
    let fd = match rustix::fs::openat(dir, name, flags, rustix::fs::Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => return Err(DirError::Link),
        Err(errno) => return Err(errno.into()),
    };
    let metadata = std::fs::File::from(fd).metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("not a regular file").into());
    }
    Ok(metadata)
}

#[cfg(test)]
thread_local! {
    // Makes the backup hard link fail, to exercise the copy fallback.
    static UPLOAD_FAIL_HARD_LINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// `linkat` without `AT_SYMLINK_FOLLOW`: never links through a link.
fn backup_hard_link(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    backup: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(test)]
    if UPLOAD_FAIL_HARD_LINK.with(|fail| fail.get()) {
        return Err(std::io::Error::other("injected hard link failure"));
    }
    rustix::fs::linkat(
        dir,
        name,
        rustix::fs::CWD,
        backup,
        rustix::fs::AtFlags::empty(),
    )
    .map_err(Into::into)
}

// The copy fallback of the backup reads the target through `openat` with
// `O_NOFOLLOW` (and refuses anything but a regular file once open), and keeps
// its mode, so a rollback that renames the copy back restores it.
#[cfg(test)]
fn crash_during_copy(first: bool) {
    if first && UPLOAD_CRASH_DURING_COPY.with(|crash| crash.get()) {
        std::process::abort();
    }
}

#[cfg(not(test))]
fn crash_during_copy(_first: bool) {}

fn backup_copy(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    backup: &std::path::Path,
    mode: u32,
) -> Result<(), DirError> {
    // EDG-195: the copy appears under its planned name only whole: a
    // crash mid-copy leaves a temporary, never a half backup.
    let mut temporary = backup.as_os_str().to_os_string();
    temporary.push(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let temporary = std::path::PathBuf::from(temporary);
    let result = (|| -> Result<(), DirError> {
        let mut source = version_dir::open_file(dir, name)?;
        let mut copy = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut first = true;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            copy.write_all(&buffer[..read])?;
            crash_during_copy(first);
            first = false;
        }
        copy.sync_all()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&temporary, backup)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

// One reversible effect of phase 2, undone in reverse order on failure. Paths
// are relative to the existing part of `?path=` (the descriptor the rollback
// walks from, again without following links).
enum UploadStep {
    CreatedDir(std::path::PathBuf),
    CreatedFile(std::path::PathBuf),
    // An existing file replaced by the staged one, recorded only once the
    // replacement is published. The backup is a hard link of the old file
    // (a copy where linking fails and the file has no other link), so the old
    // file stays visible until one rename publishes the new one, and one
    // rename puts it back.
    Replaced {
        target: std::path::PathBuf,
        backup: std::path::PathBuf,
    },
}

#[cfg(test)]
thread_local! {
    // Number of recorded phase-2 steps after which the next mutation fails.
    static UPLOAD_FAULT_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    // Runs once right after the backup of a replaced file is taken.
    static UPLOAD_AFTER_BACKUP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    // EDG-40: runs once right after a phase-2 walk found an existing
    // directory and before it opens it.
    static UPLOAD_AFTER_DIR_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    // EDG-40: runs once right before a staged file is published.
    static UPLOAD_BEFORE_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn upload_after_backup_point() {
    #[cfg(test)]
    if let Some(hook) = UPLOAD_AFTER_BACKUP.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

fn upload_after_dir_check_point() {
    #[cfg(test)]
    if let Some(hook) = UPLOAD_AFTER_DIR_CHECK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    // EDG-40: runs once right after the final target was checked as a
    // regular file and before the write probe opens it.
    static UPLOAD_BEFORE_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    // EDG-40: runs once right after the write probe and before the backup of
    // the replaced file is taken.
    static UPLOAD_BEFORE_BACKUP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn upload_before_probe_point() {
    #[cfg(test)]
    if let Some(hook) = UPLOAD_BEFORE_PROBE.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

fn upload_before_backup_point() {
    #[cfg(test)]
    if let Some(hook) = UPLOAD_BEFORE_BACKUP.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

fn upload_before_publish_point() {
    #[cfg(test)]
    if UPLOAD_CRASH_BEFORE_PUBLISH.with(|crash| crash.get()) {
        std::process::abort();
    }
    #[cfg(test)]
    if let Some(hook) = UPLOAD_BEFORE_PUBLISH.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    // Abort the process instead of returning, at the same step count:
    // the child of a crash test dies here, the plan stays on disk.
    static UPLOAD_CRASH_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static UPLOAD_CRASH_DURING_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UPLOAD_CRASH_BEFORE_PUBLISH: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static UPLOAD_CRASH_DURING_ROLLBACK: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

fn upload_fault_point(steps: usize) -> Result<(), DirError> {
    #[cfg(test)]
    if UPLOAD_CRASH_AFTER.with(|crash| crash.get()) == Some(steps) {
        std::process::abort();
    }
    #[cfg(test)]
    if UPLOAD_FAULT_AFTER.with(|fault| fault.get()) == Some(steps) {
        return Err(std::io::Error::other("injected upload fault").into());
    }
    let _ = steps;
    Ok(())
}

// EDG-39 phase 2: replays the staged entries onto the version dir, in archive
// order, by rename. On any error every recorded step is undone (backups back,
// created files and dirs removed, deepest first) and the ORIGINAL error is
// returned; a step the rollback cannot undo is a `warn` with relative paths
// only, and the backup dir is then kept so no old contents are lost.
// `existing` is the descriptor of the existing part of `?path=` and
// `existing_rel` its path relative to the version dir (for the log).
//
// EDG-195: the plan is on the disk before the first effect, and leaves it only
// after the last one is undone. What comes back is for `complete_staged_upload`.
fn apply_staged_upload(
    existing: &std::os::fd::OwnedFd,
    existing_rel: &std::path::Path,
    missing: &std::path::Path,
    staging: &std::path::Path,
    entries: &[crate::deploy::ExtractedEntry],
    backup: tempfile::TempDir,
    plan: &crate::interrupted_uploads::UploadPlan,
) -> Result<tempfile::TempDir, CoreError> {
    let backup_path = backup.path().to_path_buf();
    if let Err(error) = crate::interrupted_uploads::write_plan(&backup_path, plan) {
        return Err(upload_io(format!("failed to write upload plan: {error}")));
    }
    let mut steps = Vec::new();
    let result = apply_staged_steps(
        existing,
        missing,
        staging,
        entries,
        &backup_path,
        &mut steps,
    );
    if let Err(error) = result {
        if rollback_upload_steps(existing, existing_rel, &steps) {
            let _ = crate::interrupted_uploads::remove_plan(&backup_path);
        } else {
            let kept = backup.keep();
            tracing::warn!(
                backup = %kept.file_name().unwrap_or_default().to_string_lossy(),
                "files upload rollback incomplete; backup dir kept"
            );
        }
        return Err(error);
    }
    Ok(backup)
}

#[cfg(test)]
thread_local! {
    static UPLOAD_CRASH_AFTER_REVISION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UPLOAD_CRASH_AFTER_PLAN_REMOVAL: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Finishes a staged upload whose steps applied: publishes the
/// revision the plan named, then removes the plan and the backups.
/// A bump that fails while the revision on disk is still the one before
/// undoes the steps with the same code the next start uses, and only
/// then answers the error; a revision already at the new one means the
/// upload finished. An undo that does not finish keeps plan and copies.
fn complete_staged_upload(
    backup: tempfile::TempDir,
    base: &std::path::Path,
    plan: &crate::interrupted_uploads::UploadPlan,
) -> Result<String, CoreError> {
    let backup_path = backup.path().to_path_buf();
    let bump = open_upload_base(base)
        .and_then(|dir| crate::deploy::bump_worker_revision_to(&dir, &plan.after));
    #[cfg(test)]
    if bump.is_ok() && UPLOAD_CRASH_AFTER_REVISION.with(|crash| crash.get()) {
        std::process::abort();
    }
    let revision = match bump {
        Ok(revision) => revision,
        Err(error) => {
            // What cannot be read is neither: then plan and copies stay.
            let current = open_upload_base(base).ok().and_then(|dir| {
                let revision = crate::interrupted_uploads::read_revision(&dir).ok()?;
                Some((dir, revision))
            });
            if let Some((dir, revision)) = current {
                if revision.as_deref() == Some(plan.after.as_str()) {
                    let _ = crate::interrupted_uploads::remove_plan(&backup_path);
                    return Ok(plan.after.clone());
                }
                if revision == plan.before
                    && crate::interrupted_uploads::undo_plan(&dir, &backup_path, plan)
                {
                    let _ = crate::interrupted_uploads::remove_plan(&backup_path);
                    return Err(error);
                }
            }
            let kept = backup.keep();
            tracing::warn!(
                backup = %kept.file_name().unwrap_or_default().to_string_lossy(),
                "files upload revision failed; plan and backups kept"
            );
            return Err(error);
        }
    };
    let _ = crate::interrupted_uploads::remove_plan(&backup_path);
    #[cfg(test)]
    if UPLOAD_CRASH_AFTER_PLAN_REMOVAL.with(|crash| crash.get()) {
        std::process::abort();
    }
    drop(backup);
    Ok(revision)
}

/// The name of the copy of a replaced file, in the plan and on the disk: its
/// number among the replaced files alone. (EDG-196) The number of the step is
/// not the same on both sides, because a volume that ignores case creates one
/// directory for `Foo` and `foo`, and the prediction has two.
fn upload_copy_name(replaced: usize) -> std::ffi::OsString {
    replaced.to_string().into()
}

fn apply_staged_steps(
    existing: &std::os::fd::OwnedFd,
    missing: &std::path::Path,
    staging: &std::path::Path,
    entries: &[crate::deploy::ExtractedEntry],
    backup_dir: &std::path::Path,
    steps: &mut Vec<UploadStep>,
) -> Result<(), CoreError> {
    let dest = ensure_upload_dirs(existing, std::path::Path::new(""), missing, steps)
        .map_err(DirError::path_error)?;
    let firsts = staged_file_firsts(staging, entries)
        .map_err(|err| upload_io(format!("failed to write file: {err}")))?;
    let mut replaced = 0;
    for (entry, first) in entries.iter().zip(firsts) {
        if entry.is_dir {
            ensure_upload_dirs(&dest, missing, &entry.relative, steps)
                .map_err(|err| err.entry_error(&entry.relative, "failed to create dir"))?;
            continue;
        }
        // A repeated file: the staged file already holds the last entry.
        if !first {
            continue;
        }
        let parent = entry.relative.parent().unwrap_or(std::path::Path::new(""));
        let dir = ensure_upload_dirs(&dest, missing, parent, steps)
            .map_err(|err| err.entry_error(&entry.relative, "failed to create dir"))?;
        let Some(name) = entry.relative.file_name() else {
            continue;
        };
        let source = staging.join(&entry.relative);
        apply_upload_file(
            &dir,
            name,
            &source,
            missing.join(&entry.relative),
            &backup_dir.join(upload_copy_name(replaced)),
            steps,
        )
        .map_err(|err| err.entry_error(&entry.relative, "failed to write file"))?;
        if let Some(UploadStep::Replaced { .. }) = steps.last() {
            replaced += 1;
        }
    }
    Ok(())
}

/// The plan of an upload, read from the disk as it is now: the
/// revision before, the revision it will write, and the steps. It
/// runs before the reservation, so a failure here holds no claim.
fn build_upload_plan(
    base: &std::path::Path,
    existing_dir: &std::os::fd::OwnedFd,
    existing: &std::path::Path,
    missing: &std::path::Path,
    staging: &std::path::Path,
    entries: &[crate::deploy::ExtractedEntry],
) -> Result<crate::interrupted_uploads::UploadPlan, CoreError> {
    let folder = base
        .file_name()
        .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no folder"))?
        .to_os_string();
    let before = crate::interrupted_uploads::read_revision(&open_upload_base(base)?)
        .map_err(|err| upload_io(format!("failed to read revision: {err}")))?;
    let after = uuid::Uuid::new_v4().to_string();
    Ok(crate::interrupted_uploads::UploadPlan {
        folder,
        before,
        after,
        staging: staging.file_name().map(std::ffi::OsString::from),
        steps: predict_upload_steps(existing_dir, missing, staging, entries)?
            .into_iter()
            .map(|step| match step {
                crate::interrupted_uploads::PlanStep::CreatedDir(path) => {
                    crate::interrupted_uploads::PlanStep::CreatedDir(existing.join(path))
                }
                crate::interrupted_uploads::PlanStep::CreatedFile(path) => {
                    crate::interrupted_uploads::PlanStep::CreatedFile(existing.join(path))
                }
                crate::interrupted_uploads::PlanStep::Replaced { target, backup } => {
                    crate::interrupted_uploads::PlanStep::Replaced {
                        target: existing.join(target),
                        backup,
                    }
                }
            })
            .collect(),
    })
}

// EDG-195: the steps phase 2 will take, read from the disk as it is
// now, without writing. `apply_staged_steps` walks the same order and
// records a step only when it happens, so a prediction that matches it
// names every effect in advance. The first obstacle (a non-directory
// or a link in the way, a target that is not a regular file) stops the
// prediction: nothing after it happens.
fn predict_upload_steps(
    existing: &std::os::fd::OwnedFd,
    missing: &std::path::Path,
    staging: &std::path::Path,
    entries: &[crate::deploy::ExtractedEntry],
) -> Result<Vec<crate::interrupted_uploads::PlanStep>, CoreError> {
    use crate::interrupted_uploads::PlanStep;
    use std::collections::HashSet;
    let firsts = staged_file_firsts(staging, entries)
        .map_err(|err| upload_io(format!("failed to write file: {err}")))?;
    let mut steps: Vec<PlanStep> = Vec::new();
    let mut replaced = 0;
    let mut created_dirs: HashSet<std::path::PathBuf> = HashSet::new();
    enum Ensure {
        Found(std::os::fd::OwnedFd),
        Virtual,
        Obstacle,
    }
    fn ensure(
        existing: &std::os::fd::OwnedFd,
        path: &std::path::Path,
        steps: &mut Vec<PlanStep>,
        created_dirs: &mut HashSet<std::path::PathBuf>,
    ) -> Ensure {
        let mut dir = match existing.try_clone() {
            Ok(dir) => dir,
            Err(_) => return Ensure::Obstacle,
        };
        let mut current = std::path::PathBuf::new();
        let mut is_virtual = false;
        for segment in segments(path) {
            current.push(segment);
            if is_virtual || created_dirs.contains(&current) {
                is_virtual = true;
                if !created_dirs.contains(&current) {
                    steps.push(PlanStep::CreatedDir(current.clone()));
                    created_dirs.insert(current.clone());
                }
                continue;
            }
            match entry_kind(&dir, segment) {
                Ok(Some(FileType::Directory)) => match open_subdir(&dir, segment, READ_DIR) {
                    Ok(next) => dir = next,
                    Err(_) => return Ensure::Obstacle,
                },
                Ok(None) => {
                    is_virtual = true;
                    steps.push(PlanStep::CreatedDir(current.clone()));
                    created_dirs.insert(current.clone());
                }
                _ => return Ensure::Obstacle,
            }
        }
        if is_virtual {
            Ensure::Virtual
        } else {
            Ensure::Found(dir)
        }
    }
    if matches!(
        ensure(existing, missing, &mut steps, &mut created_dirs),
        Ensure::Obstacle
    ) {
        return Ok(steps);
    }
    for (entry, first) in entries.iter().zip(firsts) {
        if entry.is_dir {
            if matches!(
                ensure(
                    existing,
                    &missing.join(&entry.relative),
                    &mut steps,
                    &mut created_dirs,
                ),
                Ensure::Obstacle
            ) {
                return Ok(steps);
            }
            continue;
        }
        if !first {
            continue;
        }
        let parent = entry.relative.parent().unwrap_or(std::path::Path::new(""));
        let dir = match ensure(
            existing,
            &missing.join(parent),
            &mut steps,
            &mut created_dirs,
        ) {
            Ensure::Found(dir) => dir,
            Ensure::Virtual => {
                steps.push(PlanStep::CreatedFile(missing.join(&entry.relative)));
                continue;
            }
            Ensure::Obstacle => return Ok(steps),
        };
        let Some(name) = entry.relative.file_name() else {
            continue;
        };
        match entry_kind(&dir, name) {
            Ok(Some(FileType::RegularFile)) => {
                steps.push(PlanStep::Replaced {
                    target: missing.join(&entry.relative),
                    backup: upload_copy_name(replaced),
                });
                replaced += 1;
            }
            Ok(None) => steps.push(PlanStep::CreatedFile(missing.join(&entry.relative))),
            _ => return Ok(steps),
        }
    }
    Ok(steps)
}

// `true` for each entry that is the first occurrence of its staged file. A
// repeated name, or (EDG-39 review F2) two names the filesystem treats as one
// file (`Name.txt` and `name.txt` on a case-insensitive volume), share one
// staged file: it is applied once, under the first name (the one on disk) and
// at the first position, and holds the last entry, as the old in-place writes
// left it. Identities are read before any staged file moves.
fn staged_file_firsts(
    staging: &std::path::Path,
    entries: &[crate::deploy::ExtractedEntry],
) -> std::io::Result<Vec<bool>> {
    use std::os::unix::fs::MetadataExt;
    let mut names = std::collections::HashSet::new();
    let mut files = std::collections::HashSet::new();
    let mut firsts = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut first = entry.is_dir || names.insert(entry.relative.clone());
        if first && !entry.is_dir {
            let metadata = std::fs::symlink_metadata(staging.join(&entry.relative))?;
            first = files.insert((metadata.dev(), metadata.ino()));
        }
        firsts.push(first);
    }
    Ok(firsts)
}

// Opens (creating what is missing) every directory of `relative` under
// `root`, one level at a time and without following links, recording each
// created one (`prefix` + its path, relative to the existing part of
// `?path=`) before the next step; returns the descriptor of the last one. A
// non-directory in the way is the old `create_dir_all` error, a link is
// `DirError::Link`.
fn ensure_upload_dirs(
    root: &std::os::fd::OwnedFd,
    prefix: &std::path::Path,
    relative: &std::path::Path,
    steps: &mut Vec<UploadStep>,
) -> Result<std::os::fd::OwnedFd, DirError> {
    let mut dir = root.try_clone()?;
    let mut current = prefix.to_path_buf();
    let segments = segments(relative);
    for (position, segment) in segments.iter().enumerate() {
        current.push(segment);
        match entry_kind(&dir, segment)? {
            Some(rustix::fs::FileType::Directory) => {
                upload_after_dir_check_point();
                dir = open_subdir(&dir, segment, READ_DIR)?;
                continue;
            }
            None => {}
            Some(_) => {
                let is_last = position + 1 == segments.len();
                if let Some(err) = upload_obstacle_error(&dir, segment, is_last) {
                    return Err(err);
                }
            }
        }
        upload_fault_point(steps.len())?;
        rustix::fs::mkdirat(&dir, *segment, rustix::fs::Mode::from_raw_mode(0o777))?;
        steps.push(UploadStep::CreatedDir(current.clone()));
        dir = open_subdir(&dir, segment, READ_DIR)?;
    }
    Ok(dir)
}

// Publishes the staged `source` as `name` in `dir`. `at` is the path the
// step records.
fn apply_upload_file(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    source: &std::path::Path,
    at: std::path::PathBuf,
    backup_path: &std::path::Path,
    steps: &mut Vec<UploadStep>,
) -> Result<(), DirError> {
    upload_fault_point(steps.len())?;
    let stat = match rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => {
            upload_before_publish_point();
            rustix::fs::renameat(rustix::fs::CWD, source, dir, name)?;
            steps.push(UploadStep::CreatedFile(at));
            return Ok(());
        }
        Err(errno) => return Err(errno.into()),
        Ok(stat) => stat,
    };
    match rustix::fs::FileType::from_raw_mode(stat.st_mode) {
        // EDG-40: a final link is refused before any effect.
        rustix::fs::FileType::Symlink => return Err(DirError::Link),
        // Opening a directory for writing always fails (`Is a directory`);
        // the fallback only covers a platform that would let it through.
        rustix::fs::FileType::Directory => {
            return Err(match probe_upload_target(dir, name) {
                Err(err) => err,
                Ok(_) => rustix::io::Errno::ISDIR.into(),
            })
        }
        rustix::fs::FileType::RegularFile => {}
        // A FIFO, socket or device is refused without being opened.
        _ => return Err(std::io::Error::other("not a regular file").into()),
    }
    upload_before_probe_point();
    let metadata = probe_upload_target(dir, name)?;
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o7777
    };
    // EDG-39 review F1: the old file never leaves `target` before the new
    // one replaces it — a rescan that does not take the slot always sees a
    // manifest there.
    // EDG-39 review R2: a copy has another inode, so it can only stand in
    // for a file without other links to keep.
    upload_before_backup_point();
    if let Err(err) = backup_hard_link(dir, name, backup_path) {
        if std::os::unix::fs::MetadataExt::nlink(&metadata) > 1 {
            return Err(err.into());
        }
        backup_copy(dir, name, backup_path, mode)?;
    }
    upload_after_backup_point();
    // fs::write kept the mode of the file it overwrote.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(source, std::fs::Permissions::from_mode(mode))?;
    }
    upload_before_publish_point();
    // A target swapped for a link after the checks: `renameat` replaces the
    // link entry itself, it never writes through it.
    rustix::fs::renameat(rustix::fs::CWD, source, dir, name)?;
    // Recorded only now: a failure above left `target` untouched, so the
    // rollback must not "restore" it (the backup just goes away with its
    // dir).
    steps.push(UploadStep::Replaced {
        target: at,
        backup: backup_path.to_path_buf(),
    });
    Ok(())
}

// Runs `op` on the last segment of `path`, in its parent opened from `root`
// without following links.
fn with_upload_parent(
    root: &std::os::fd::OwnedFd,
    path: &std::path::Path,
    op: impl FnOnce(&std::os::fd::OwnedFd, &std::ffi::OsStr) -> rustix::io::Result<()>,
) -> Result<(), DirError> {
    let parent = path.parent().unwrap_or(std::path::Path::new(""));
    let dir = version_dir::open_beneath(root, parent, READ_DIR)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("empty upload path"))?;
    op(&dir, name).map_err(Into::into)
}

// Undoes the recorded steps in reverse order; `false` when any step could
// not be undone (logged with paths relative to the version dir only).
fn rollback_upload_steps(
    existing: &std::os::fd::OwnedFd,
    existing_rel: &std::path::Path,
    steps: &[UploadStep],
) -> bool {
    let mut clean = true;
    for step in steps.iter().rev() {
        let (path, outcome) = match step {
            UploadStep::CreatedDir(path) => (
                path,
                with_upload_parent(existing, path, |dir, name| {
                    rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::REMOVEDIR)
                }),
            ),
            UploadStep::CreatedFile(path) => (
                path,
                with_upload_parent(existing, path, |dir, name| {
                    rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty())
                }),
            ),
            UploadStep::Replaced { target, backup } => (
                target,
                with_upload_parent(existing, target, |dir, name| {
                    rustix::fs::renameat(rustix::fs::CWD, backup, dir, name)
                }),
            ),
        };
        #[cfg(test)]
        let undone = outcome.is_ok();
        if let Err(err) = outcome {
            clean = false;
            tracing::warn!(
                path = %existing_rel.join(path).display(),
                error = %err.into_io().kind(),
                "files upload rollback step failed"
            );
        }
        #[cfg(test)]
        if undone && UPLOAD_CRASH_DURING_ROLLBACK.with(|crash| crash.get()) {
            std::process::abort();
        }
    }
    clean
}

// Batch delete of files/directories inside a deployed user version. Per-item
// failures come back in the 200 body (partial failure is the contract); the
// CAS revision advances only when at least one item was actually removed.
const MAX_FILE_DELETIONS: usize = 1000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteWorkerFilesBody {
    paths: Vec<String>,
}

/// The path a delete of `rel` acts on: the canonical parent plus the last
/// segment, which is never resolved. It only judges the path (EDG-107 needs the
/// file behind a linked parent); the removal opens the path again.
fn resolve_delete_target(
    base: &std::path::Path,
    rel: &str,
) -> Result<std::path::PathBuf, CoreError> {
    if rel.is_empty() || rel == "." {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "use the version delete to remove the whole version",
        ));
    }
    if rel.split('/').any(|segment| segment == "..") {
        return Err(CoreError::new(
            "FORBIDDEN",
            "path escapes the worker directory",
        ));
    }
    // Parent canônico + último segmento: o alvo NUNCA é canonicalizado, que
    // seguiria o symlink (`root-alias -> .` apontaria para a própria raiz).
    let segments: Vec<&str> = rel
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let name = *segments.last().expect("rel is non-empty and not .");
    let parent_rel = segments[..segments.len() - 1].join("/");
    let parent = std::fs::canonicalize(base.join(parent_rel))
        .map_err(|err| CoreError::new("NOT_FOUND", format!("path not found: {err}")))?;
    if !parent.starts_with(base) {
        return Err(CoreError::new(
            "FORBIDDEN",
            "path escapes the worker directory",
        ));
    }
    // EDG-21/EDG-24: o nome reservado vale pela regra de NOME — pai canônico
    // do alvo + nome de marcador — e roda ANTES do check de existência:
    // numa caixa diferente (`.EDGER-RELEASE`, sem distinção de caixa pela
    // G2) o alvo pode nem existir no filesystem case-sensitive (Linux) e a
    // reserva ainda tem que valer; em APFS/Windows é o próprio marcador.
    if parent == *base && crate::deploy::is_marker_name(name) {
        return Err(CoreError::new("FORBIDDEN", "reserved file"));
    }
    // EDG-24: apagar o de release faria o rescan/boot rodar a command de novo;
    // vale para todos, inclusive root, só na raiz.
    Ok(parent.join(name))
}

/// EDG-41: removes `rel` through the descriptor of its parent, opened from
/// `root` (the version dir, `base`) without following a link in any segment. A
/// link in the last one is removed as a link.
fn delete_within(
    root: &std::os::fd::OwnedFd,
    base: &std::path::Path,
    rel: &str,
) -> Result<(), CoreError> {
    let target = resolve_delete_target(base, rel)?;
    version_dir::reached(Point::DeleteChecked);
    let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let name = std::ffi::OsStr::new(name);
    let unreadable = |err: DirError| match err {
        DirError::Link => CoreError::new("FORBIDDEN", "path crosses a symbolic link"),
        DirError::Io(err) if err.kind() == std::io::ErrorKind::NotFound => {
            CoreError::new("NOT_FOUND", format!("path not found: {err}"))
        }
        DirError::Io(err) => CoreError::new("DEPLOY_INTERNAL", format!("cannot read path: {err}")),
    };
    let dir =
        version_dir::open_beneath(root, std::path::Path::new(parent), version_dir::SEARCH_DIR)
            .map_err(unreadable)?;
    rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|errno| unreadable(errno.into()))?;
    if target.file_name() == Some(std::ffi::OsStr::new(crate::deploy::REVISION_FILE)) {
        return Err(CoreError::new("FORBIDDEN", "reserved file"));
    }
    if target == *base {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "use the version delete to remove the whole version",
        ));
    }
    version_dir::reached(Point::DeleteOpened);
    version_dir::remove_entry(&dir, name)
        .map_err(|err| CoreError::new("DEPLOY_INTERNAL", format!("cannot remove path: {err}")))
}

fn main_file_required(base: &std::path::Path, file: &std::path::Path) -> CoreError {
    let shown = file.strip_prefix(base).unwrap_or(file).display();
    CoreError::new(
        "MAIN_FILE_REQUIRED",
        format!("{shown} starts the app, so it stays: upload another one in its place, or delete the version"),
    )
}

fn delete_worker_file_paths(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
    body: &[u8],
) -> Result<(bool, String, serde_json::Value), CoreError> {
    let requested: DeleteWorkerFilesBody = serde_json::from_slice(body)
        .map_err(|err| CoreError::new("VALIDATION_ERROR", format!("invalid body: {err}")))?;
    if requested.paths.is_empty() || requested.paths.len() > MAX_FILE_DELETIONS {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!("paths must contain 1..={MAX_FILE_DELETIONS} entries"),
        ));
    }
    let (base, worker) = resolve_worker_dir(state, principal, name, version)?;
    if worker.origin != WorkerOrigin::User {
        return Err(CoreError::new(
            "FORBIDDEN",
            "core worker files are read-only; publish a new core overlay version instead",
        ));
    }
    // Mesma exclusão mútua do upload: apagar e force/install de outra
    // transação não podem correr em paralelo sobre a mesma versão.
    let mutation_root = base
        .parent()
        .ok_or_else(|| CoreError::new("DEPLOY_INTERNAL", "worker directory has no parent"))?;
    let _slot =
        crate::deploy::claim_worker_mutation_slot(mutation_root, &worker.name, &worker.version)?;
    refuse_change_before_release(&state.index, principal, &worker.name, &worker.version)?;
    let root = open_upload_base(&base)?;
    let mut deleted = Vec::new();
    let mut errors = Vec::new();
    // EDG-107: decided before the first removal and by the state the whole
    // call leaves, so the order of the paths does not matter. The version root
    // itself is refused by `delete_within`.
    let targets: Vec<_> = requested
        .paths
        .iter()
        .map(|path| {
            resolve_delete_target(&base, path.trim_matches('/'))
                .ok()
                .filter(|target| *target != base)
        })
        .collect();
    let removed: Vec<_> = targets.iter().flatten().cloned().collect();
    let mut claims_error = removal_error(
        &state.index,
        &files_owner(principal, &worker),
        &base,
        std::path::Path::new(&worker.source),
        &removed,
    );
    // EDG-116: as in the upload, owned before the first removal.
    let mut reserved = false;
    if claims_error.is_none() {
        if let Some(manifest) = manifest_after_removal(&base, &removed) {
            claims_error = state
                .index
                .reserve_disk_claims(&worker.name, &worker.version, &[manifest])
                .err();
            reserved = claims_error.is_none();
        }
    }
    let refused: Vec<bool> = targets
        .iter()
        .map(|target| {
            claims_error.is_some()
                && target
                    .as_ref()
                    .is_some_and(|target| holds_identity(&base, target))
        })
        .collect();
    // (EDG-140) Without the file that starts it, the app answers only errors.
    let (name_in_use, version_in_use) = (&worker.name, &worker.version);
    let main_files = main_files(&state.index, name_in_use, version_in_use, &base, &removed);
    let main_file_in = |target: &Option<std::path::PathBuf>| {
        let target = target.as_ref()?;
        main_files.iter().find(|file| removes(target, file))
    };
    for ((path, refused), target) in requested.paths.iter().zip(refused).zip(&targets) {
        let removal = match (&claims_error, main_file_in(target)) {
            (Some(error), _) if refused => Err(error.clone()),
            (_, Some(file)) => Err(main_file_required(&base, file)),
            _ => delete_within(&root, &base, path.trim_matches('/')),
        };
        match removal {
            Ok(()) => deleted.push(path.clone()),
            Err(err) => errors.push(json!({
                "path": path,
                "code": err.code,
                "message": err.message,
            })),
        }
    }
    if reserved {
        settle_claims(&state.index, &worker.name, &worker.version, &base);
    }
    state
        .index
        .settle_workerd_data(&worker.name, &worker.version);
    let deleted_any = !deleted.is_empty();
    let revision = if deleted_any {
        crate::deploy::bump_worker_revision(&root)?
    } else {
        crate::deploy::worker_revision(&base).unwrap_or_default()
    };
    let entries = list_worker_files(state, principal, name, version, None)?
        .get("entries")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok((
        deleted_any,
        worker.version,
        json!({
            "deleted": deleted,
            "errors": errors,
            "revision": revision,
            "entries": entries,
        }),
    ))
}

async fn delete_worker_files(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<WorkerFilesQuery>,
    body: Bytes,
) -> Response {
    let result = async {
        let principal = authenticate(&state, &headers).await?;
        require_permission(&principal, "files:delete")?;
        validate_admin_mutation_security("POST", &headers, &principal)?;
        let (deleted_any, version, payload) =
            delete_worker_file_paths(&state, &principal, &name, query.version.as_deref(), &body)?;
        if deleted_any {
            state.pool.recycle_worker(&name, Some(&version)).await;
        }
        Ok(payload)
    }
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => admin_error(map_error_status(&err), &err, &headers),
    }
}

// EdgeR-owned bundle artifact prefixes (EDG-20). The cache dir name is the
// public constant from edger-isolation; the two legacy per-process tempdir
// prefixes are private there, so the admin surfaces carry them here once.
const LEGACY_BUNDLE_TMP_PREFIX: &str = ".edger-bundle-";
const LEGACY_BRIDGE_TMP_PREFIX: &str = ".edger-bridge-";

/// True when `name` is one of EdgeR's own bundle artifacts (EDG-20) that
/// stays out of the worker file listing and the zip export, at any depth:
/// the per-version bundle cache dir, the legacy per-process bundle tempdirs
/// and the legacy bridge script tempdirs. User dot files (`.env.example`,
/// `.well-known/`, ...) stay visible.
fn is_edger_bundle_artifact(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name == edger_isolation::BUNDLE_CACHE_DIR
        || name.starts_with(LEGACY_BUNDLE_TMP_PREFIX)
        || name.starts_with(LEGACY_BRIDGE_TMP_PREFIX)
}

/// True when ANY segment of the requested sub-path names an EdgeR bundle
/// artifact (EDG-20): the files listing and download answer 404 (as if the
/// path did not exist), at any depth.
fn bundle_artifact_in_sub_path(sub_path: Option<&str>) -> bool {
    sub_path.is_some_and(|path| {
        path.split('/').any(|segment| {
            !segment.is_empty() && is_edger_bundle_artifact(std::ffi::OsStr::new(segment))
        })
    })
}

// Read-only browse of a deployed version's directory. The dir comes from the
// admin index (`source`), scoped to what the principal can see; the requested
// subpath is canonicalized and checked to stay within that dir (no traversal).
fn list_worker_files(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
    sub_path: Option<&str>,
) -> Result<serde_json::Value, CoreError> {
    let (base, worker) = resolve_worker_dir(state, principal, name, version)?;
    let rel = sub_path.unwrap_or("").trim_matches('/');
    let target = resolve_within(&base, rel)?;

    let relative = target.strip_prefix(&base).unwrap_or(&target);
    let dir = version_dir::open_beneath(&open_upload_base(&base)?, relative, READ_DIR)
        .map_err(|err| read_error(err, "BAD_REQUEST", "not a directory"))?;
    let names = version_dir::names(&dir)
        .map_err(|err| CoreError::new("BAD_REQUEST", format!("not a directory: {err}")))?;
    let mut entries = Vec::new();
    for entry in names {
        if is_edger_bundle_artifact(&entry) {
            continue;
        }
        let stat = rustix::fs::statat(&dir, &entry, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok();
        let is_dir = stat
            .as_ref()
            .is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
        let size = stat.map(|stat| stat.st_size as u64).unwrap_or(0);
        entries.push(json!({
            "kind": if is_dir { "dir" } else { "file" },
            "name": entry.to_string_lossy(),
            "size": size,
        }));
    }
    entries.sort_by(|a, b| {
        let a_dir = a["kind"] == "dir";
        let b_dir = b["kind"] == "dir";
        b_dir.cmp(&a_dir).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        })
    });

    Ok(json!({
        "entries": entries,
        "name": name,
        "path": rel,
        "version": worker.version,
    }))
}

fn build_worker_file_download(
    state: &OrchestratorState,
    principal: &ApiKeyPrincipal,
    name: &str,
    version: Option<&str>,
    sub_path: Option<&str>,
) -> Result<WorkerFileDownload, CoreError> {
    let (base, worker) = resolve_worker_dir(state, principal, name, version)?;
    let rel = sub_path.unwrap_or("").trim_matches('/');
    let target = resolve_within(&base, rel)?;
    let root = open_upload_base(&base)?;
    let relative = target.strip_prefix(&base).unwrap_or(&target);
    // The parent and the name in it; the version dir itself is its own `.`.
    let parent = relative.parent().unwrap_or(std::path::Path::new(""));
    let name = relative.file_name().unwrap_or(std::ffi::OsStr::new("."));
    let dir = version_dir::open_beneath(&root, parent, version_dir::SEARCH_DIR)
        .map_err(|err| read_error(err, "NOT_FOUND", "path not found"))?;
    let stat = rustix::fs::statat(&dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| read_error(err.into(), "NOT_FOUND", "path not found"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind == FileType::Symlink {
        return Err(CoreError::new(
            "FORBIDDEN",
            "symlink downloads are not allowed",
        ));
    }
    version_dir::reached(Point::ReadSeen);

    let fallback = format!("{}-{}", worker.name, worker.version);
    let target_name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(&fallback);
    if kind == FileType::RegularFile {
        if stat.st_size as u64 > MAX_DEPLOY_PACKAGE_BYTES as u64 {
            return Err(download_too_large());
        }
        let file = version_dir::open_file(&dir, name)
            .map_err(|err| read_error(err, "BAD_REQUEST", "cannot read file"))?;
        let mut bytes = Vec::new();
        file.take(MAX_DEPLOY_PACKAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| CoreError::new("BAD_REQUEST", format!("cannot read file: {err}")))?;
        if bytes.len() > MAX_DEPLOY_PACKAGE_BYTES {
            return Err(download_too_large());
        }
        return Ok(WorkerFileDownload {
            bytes,
            content_type: "application/octet-stream",
            filename: sanitize_download_filename(target_name),
        });
    }
    if kind != FileType::Directory {
        return Err(CoreError::new(
            "BAD_REQUEST",
            "path is not a file or directory",
        ));
    }

    let directory = version_dir::open_subdir(&dir, name, READ_DIR)
        .map_err(|err| read_error(err, "BAD_REQUEST", "cannot read directory"))?;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip_directory(&mut writer, directory, segments(relative).len())?;
    let archive = writer
        .finish()
        .map_err(|err| CoreError::new("BAD_REQUEST", format!("cannot finish archive: {err}")))?
        .into_inner();
    if archive.len() > MAX_DEPLOY_PACKAGE_BYTES {
        return Err(download_too_large());
    }
    Ok(WorkerFileDownload {
        bytes: archive,
        content_type: "application/zip",
        filename: format!("{}.zip", sanitize_download_filename(target_name)),
    })
}

/// A directory that [`zip_directory`] is in.
struct ZipLevel {
    directory: std::os::fd::OwnedFd,
    // The path of its entries in the archive, up to the name.
    prefix: String,
    entries: std::vec::IntoIter<std::ffi::OsString>,
}

impl ZipLevel {
    fn new(directory: std::os::fd::OwnedFd, prefix: String) -> Result<Self, CoreError> {
        let mut entries = version_dir::names(&directory).map_err(|err| {
            CoreError::new("BAD_REQUEST", format!("cannot read directory: {err}"))
        })?;
        entries.sort();
        Ok(Self {
            directory,
            prefix,
            entries: entries.into_iter(),
        })
    }
}

/// Archives what is in `directory`, which is `above` levels below the root of
/// the version. It keeps one descriptor per level, `MAX_LEVELS` at most.
fn zip_directory<W: Write + Seek>(
    writer: &mut zip::ZipWriter<W>,
    directory: std::os::fd::OwnedFd,
    above: usize,
) -> Result<(), CoreError> {
    let mut total_bytes = 0_u64;
    let mut total_entries = 0_usize;
    let mut levels = vec![ZipLevel::new(directory, String::new())?];
    while let Some(level) = levels.last_mut() {
        let Some(entry) = level.entries.next() else {
            levels.pop();
            continue;
        };
        let directory = &level.directory;
        total_entries += 1;
        if total_entries > MAX_DOWNLOAD_ENTRIES {
            return Err(download_too_large());
        }
        let stat = rustix::fs::statat(directory, &entry, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| CoreError::new("BAD_REQUEST", format!("cannot inspect entry: {err}")))?;
        let file_type = FileType::from_raw_mode(stat.st_mode);
        if file_type == FileType::Symlink || is_edger_bundle_artifact(&entry) {
            continue;
        }
        version_dir::reached(Point::ReadSeen);
        let zip_name = format!("{}{}", level.prefix, entry.to_string_lossy());
        if file_type == FileType::Directory {
            let inner = version_dir::open_subdir(directory, &entry, READ_DIR)
                .map_err(|err| read_error(err, "BAD_REQUEST", "cannot read directory"))?;
            if above + levels.len() > version_dir::MAX_LEVELS {
                return Err(CoreError::new("BAD_REQUEST", too_many_levels()));
            }
            let prefix = format!("{zip_name}/");
            writer
                .add_directory(prefix.as_str(), zip::write::SimpleFileOptions::default())
                .map_err(|err| {
                    CoreError::new("BAD_REQUEST", format!("cannot archive directory: {err}"))
                })?;
            levels.push(ZipLevel::new(inner, prefix)?);
            continue;
        }
        if file_type != FileType::RegularFile {
            continue;
        }
        let length = stat.st_size as u64;
        total_bytes = total_bytes
            .checked_add(length)
            .ok_or_else(download_too_large)?;
        if total_bytes > MAX_DEPLOY_PACKAGE_BYTES as u64 {
            return Err(download_too_large());
        }
        writer
            .start_file(zip_name, zip::write::SimpleFileOptions::default())
            .map_err(|err| CoreError::new("BAD_REQUEST", format!("cannot archive file: {err}")))?;
        let file = version_dir::open_file(directory, &entry)
            .map_err(|err| read_error(err, "BAD_REQUEST", "cannot read file"))?;
        std::io::copy(&mut file.take(length), writer)
            .map_err(|err| CoreError::new("BAD_REQUEST", format!("cannot archive file: {err}")))?;
    }
    Ok(())
}

fn sanitize_download_filename(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "download".into()
    } else {
        sanitized
    }
}

async fn authenticate_invoke(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<ApiKeyPrincipal, CoreError> {
    // Authorization também pode ser a credencial opaca do próprio worker.
    // Só uma sessão real pendente aciona o gate por esse header; a
    // credencial de controle abaixo mantém sua autenticação estrita.
    match state.auth.require_password_changed(headers).await {
        Err(err) if err.code != "UNAUTHORIZED" => return Err(err),
        _ => {}
    }
    if state.auth.is_open() {
        return Ok(root_principal());
    }
    let credential = headers.get(ADMIN_CONTROL_AUTH_HEADER).ok_or_else(|| {
        CoreError::new(
            "UNAUTHORIZED",
            format!("missing {ADMIN_CONTROL_AUTH_HEADER}"),
        )
    })?;
    let mut control_headers = HeaderMap::new();
    control_headers.insert(AUTHORIZATION, credential.clone());
    authenticate(state, &control_headers).await.map_err(|err| {
        if err.code == "UNAUTHORIZED" {
            CoreError::new("UNAUTHORIZED", "invalid control authorization")
        } else {
            err
        }
    })
}

fn download_too_large() -> CoreError {
    CoreError::new(
        "DOWNLOAD_TOO_LARGE",
        format!("download exceeds the {MAX_DEPLOY_PACKAGE_BYTES} byte limit"),
    )
}

pub(crate) async fn authenticate(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<ApiKeyPrincipal, CoreError> {
    let principal = authenticate_unrestricted(state, headers).await?;
    state.auth.require_password_changed(headers).await?;
    Ok(principal)
}

async fn authenticate_unrestricted(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<ApiKeyPrincipal, CoreError> {
    if state.auth.is_open() {
        return Ok(root_principal());
    }

    state
        .auth
        .authenticate_headers(headers)
        .await?
        .ok_or_else(|| CoreError::new("UNAUTHORIZED", "missing or invalid API key"))
}

/// D36: export de estado online. Só root; o ZIP é montado sob o plano de
/// mutações (exporting) e o guard é solto ANTES do stream. O arquivo
/// temporário é dono RAII até o stream assumir (`into_owned` após o open):
/// cancelamento/erro antes disso remove o ZIP; no EOF/abort o body apaga o
/// arquivo (sem o teto de 64 MiB do download de package).
async fn state_export_route(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = require_root(&state, &headers).await {
        return admin_error(map_error_status(&err), &err, &headers);
    }
    let export = match crate::state_export::export_state(
        &state.index,
        state.auth.key_service(),
        state.server.app_secrets(),
        None,
    )
    .await
    {
        Ok(export) => export,
        Err(err) => return admin_error(map_error_status(&err), &err, &headers),
    };
    // Enquanto `export` vive, o ZIP é dono RAII: cancelar aqui (ou com o
    // `File::open` pendendo) ou falhar no open dropa o export e REMOVE o
    // arquivo — sem janela de ZIP órfão.
    let file = match tokio::fs::File::open(&export.path).await {
        Ok(file) => file,
        Err(err) => {
            let error = CoreError::new(
                "STATE_EXPORT_FAILED",
                format!("cannot open exported state file: {err}"),
            );
            return admin_error(map_error_status(&error), &error, &headers);
        }
    };
    // Só depois do open passar a posse passa para o stream: o body apaga o
    // ZIP no EOF/abort (uma única remoção, sem duplicar o owner).
    let (zip_path, filename) = export.into_owned();
    let body = state_export_chunks(StateExportBody {
        file,
        path: zip_path,
    });
    let disposition = format!("attachment; filename=\"{}\"", filename);
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/zip"),
            (CONTENT_DISPOSITION, disposition.as_str()),
            // Backup com hashes de API keys e todos os workers: nunca
            // cacheável (revisão P2).
            (CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(body),
    )
        .into_response()
}

/// Estado do stream do export (D36): assume a posse do ZIP após o
/// `File::open` passar (via `StateExport::into_owned`) e apaga o arquivo no
/// `Drop` — cobre tanto o fim do stream quanto o abandono pelo cliente.
struct StateExportBody {
    file: tokio::fs::File,
    path: std::path::PathBuf,
}

const STATE_EXPORT_CHUNK_BYTES: usize = 64 * 1024;

impl tokio::io::AsyncRead for StateExportBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.file).poll_read(cx, buf)
    }
}

impl Drop for StateExportBody {
    fn drop(&mut self) {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    }
}

/// Lê `reader` em chunks e devolve o erro de LEITURA como item do stream
/// (o último item): a transferência termina como falha detectável — o hyper
/// aborta o chunked sem o chunk final — e nunca como EOF limpo com o ZIP
/// truncado (revisão P1). O arquivo temporário segue no estado do stream e
/// é apagado no `Drop` de `StateExportBody`.
pub(crate) fn state_export_chunks<R>(
    reader: R,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    R: AsyncRead + Unpin + Send + 'static,
{
    futures_util::stream::unfold(Some(reader), move |reader| async move {
        let mut reader = reader?;
        let mut buffer = vec![0u8; STATE_EXPORT_CHUNK_BYTES];
        match reader.read(&mut buffer).await {
            Ok(0) => None,
            Ok(count) => {
                buffer.truncate(count);
                Some((Ok(Bytes::from(buffer)), Some(reader)))
            }
            Err(err) => {
                tracing::error!("state export stream aborted: {err}");
                Some((Err(err), None))
            }
        }
    })
}

async fn require_user_manager(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<(ApiKeyPrincipal, ConsoleActor), CoreError> {
    let principal = authenticate(state, headers).await?;
    if !edger_core::security::console_actor_is_manager(&principal) {
        return Err(CoreError::new("FORBIDDEN", "forbidden"));
    }
    let credential = extract_api_key(headers);
    let is_root_key = credential.as_ref().is_some_and(|token| {
        state
            .auth
            .root_key_for_internal_clients()
            .is_some_and(|root| root == *token)
    });
    let by = principal.clone();
    let actor = console_store(state)?
        .reading(move |console| {
            console.verified_actor(&by, credential.as_deref().filter(|_| !is_root_key))
        })
        .await
        .map_err(crate::console_auth::unreadable)?;
    Ok((principal, actor))
}

async fn require_root(
    state: &OrchestratorState,
    headers: &HeaderMap,
) -> Result<ApiKeyPrincipal, CoreError> {
    require_root_principal(authenticate(state, headers).await?)
}

fn require_root_principal(principal: ApiKeyPrincipal) -> Result<ApiKeyPrincipal, CoreError> {
    if principal.is_root {
        Ok(principal)
    } else {
        Err(CoreError::new(
            "FORBIDDEN",
            "admin API requires root credentials",
        ))
    }
}

pub(crate) fn require_permission(
    principal: &ApiKeyPrincipal,
    permission: &str,
) -> Result<(), CoreError> {
    if principal_has_permission(principal, permission) {
        Ok(())
    } else {
        Err(CoreError::new(
            "FORBIDDEN",
            format!("permission required: {permission}"),
        ))
    }
}

pub(crate) fn map_error_status(err: &CoreError) -> StatusCode {
    match err.code.as_str() {
        "BAD_REQUEST"
        | "PARSE_ERROR"
        | "VALIDATION_ERROR"
        | "DEPLOY_INVALID_PACKAGE"
        | "DEPLOY_STAGED_REQUIRES_PUBLIC"
        | "DEPLOY_PATH_DENIED"
        | "DEPLOY_VISIBILITY_IMMUTABLE"
        | "INVALID_SQLD_REQUEST"
        | "CORE_NAME_RESERVED"
        | "MANIFEST_IDENTITY_CHANGED"
        | "PROMOTE_VERSION_REQUIRED"
        | "PROMOTE_INVALID_VERSION"
        | "PROMOTE_STAGED_MARKER_PRESENT"
        | "PROMOTE_INTERNAL_VERSION" => StatusCode::BAD_REQUEST,
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "NOT_FOUND" | "SECRET_REFERENCE_MISSING" => StatusCode::NOT_FOUND,
        "CSRF_DENIED"
        | "PASSWORD_CHANGE_REQUIRED"
        | "FORBIDDEN"
        | "KEY_GRANT_DENIED"
        | "USER_IMMUTABLE"
        | "HOST_RESERVED"
        | "HOST_NOT_ALLOWED"
        | "CORE_REQUIRES_ROOT"
        | "RELEASE_REQUIRES_ROOT"
        | "SERVICE_WORKER_SCOPE" => StatusCode::FORBIDDEN,
        "STATE_EXPORT_IN_PROGRESS"
        | WORKERD_DATA_OTHER_VERSION
        | crate::workerd_data::DATA_IN_USE
        | crate::workerd_data::BACKUP_DAMAGED
        | crate::workerd_data::DATA_OPERATION_IN_PROGRESS => StatusCode::CONFLICT,
        crate::workerd_data::BACKUP_NO_SPACE => StatusCode::INSUFFICIENT_STORAGE,
        "CONSOLE_STORE_UNAVAILABLE"
        | "KEYS_STORE_UNAVAILABLE"
        | "SECRETS_UNAVAILABLE"
        | "DEPLOYMENTS_UNAVAILABLE"
        | "SECRET_PROVIDER_UNAVAILABLE"
        | "SQLD_UNAVAILABLE"
        | "ACCESS_STATS_UNAVAILABLE"
        | "STORE_ERROR"
        | "STATE_BUSY"
        | "LOCK_ERROR"
        | WORKERD_DATA_BUSY
        | WORKERD_MIGRATION_FAILED
        | crate::workerd_data::DATA_UNAVAILABLE
        | "CONSOLE_BUSY" => StatusCode::SERVICE_UNAVAILABLE,
        "RATE_LIMITED" => StatusCode::TOO_MANY_REQUESTS,
        "DOWNLOAD_TOO_LARGE" | "PAYLOAD_TOO_LARGE" => StatusCode::PAYLOAD_TOO_LARGE,
        "USERNAME_TAKEN"
        | "COLLISION"
        | "DEPLOY_REVISION_REQUIRED"
        | "DEPLOY_IN_PROGRESS"
        | "DEPLOY_REVISION_UNKNOWN"
        | "DEPLOY_REVISION_STALE"
        | "DEPLOY_FORCE_TARGET_REQUIRED"
        | "CORE_BUNDLED_IMMUTABLE"
        | "CORE_DEFAULT_REQUIRED"
        | "CORE_WORKER_IMMUTABLE"
        | "DEPLOY_TARGET_EXISTS"
        | "DEPLOY_PUBLIC_VERSION_IMMUTABLE"
        | "DEPLOY_HEALTH_CHECK_FAILED"
        | "HEALTH_CHECK_NOT_CONFIGURED"
        | "KEY_REVOKED"
        | "KEY_EXPIRED"
        | "KEY_NOT_REVOKED"
        | "SQLD_CONFLICT"
        | SECRET_IN_USE
        | SECRET_VERSION_MISSING
        | SECRET_NOT_REFERENCE
        | SECRET_CHANGED
        | "SECRETS_LIMIT" => StatusCode::CONFLICT,
        "SERVICE_WORKER_NOT_MODIFIED" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn admin_error(status: StatusCode, err: &CoreError, headers: &HeaderMap) -> Response {
    let request_id = request_id_from_headers(headers);
    log_operational_error("admin_api", request_id.as_deref(), status, err);
    let mut response = (
        status,
        Json(AdminErrorResponse {
            code: err.code.clone(),
            // (EDG-64) A known secret in a release or worker error never
            // reaches the answer; status and code are unchanged.
            message: crate::known_secrets::redact_message(&err.message),
        }),
    )
        .into_response();
    crate::pipeline::set_retry_after(&mut response, err);
    response
}

#[cfg(test)]
mod state_export_stream_tests {
    use super::{state_export_chunks, StateExportBody, STATE_EXPORT_CHUNK_BYTES};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    /// Leitor que entrega exatamente N bytes (em várias leituras) e falha
    /// na leitura seguinte — simula falha de I/O no meio do stream.
    struct FailAfterRead {
        data: Vec<u8>,
        pos: usize,
    }

    impl AsyncRead for FailAfterRead {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.pos >= self.data.len() {
                return Poll::Ready(Err(std::io::Error::other("injected read failure")));
            }
            let remaining = self.data.len() - self.pos;
            let count = remaining.min(buf.remaining());
            buf.put_slice(&self.data[self.pos..self.pos + count]);
            self.pos += count;
            Poll::Ready(Ok(()))
        }
    }

    /// Revisão P1: a falha de leitura aparece como item `Err` do stream (e o
    /// stream termina ali) — nunca como EOF limpo com os N bytes entregues.
    #[tokio::test]
    async fn read_error_surfaces_as_stream_error_not_eof() {
        let total = STATE_EXPORT_CHUNK_BYTES + 5;
        let reader = FailAfterRead {
            data: vec![7u8; total],
            pos: 0,
        };
        let items: Vec<Result<axum::body::Bytes, std::io::Error>> =
            futures_util::StreamExt::collect(state_export_chunks(reader)).await;

        // N bytes (em 2 chunks de 64 KiB + 5) e, depois, um Err — não um fim
        // limpo.
        assert_eq!(items.len(), 3, "itens: {items:?}");
        let (Ok(first), Ok(rest)) = (&items[0], &items[1]) else {
            panic!("os dois primeiros itens deveriam ser chunks Ok: {items:?}");
        };
        assert_eq!(first.len(), STATE_EXPORT_CHUNK_BYTES);
        assert!(first.iter().all(|&byte| byte == 7));
        assert_eq!(rest.len(), 5);
        assert!(rest.iter().all(|&byte| byte == 7));
        match &items[2] {
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::Other),
            Ok(_) => panic!("o stream terminou limpo depois da falha: {items:?}"),
        }
    }

    /// Revisão P2 (ciclo de vida): o body assume a posse do ZIP e o `Drop`
    /// apaga o arquivo — cobre EOF, erro e abandono do cliente (o mesmo
    /// caminho de drop).
    #[tokio::test]
    async fn body_drop_removes_zip() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("edger-state-test.zip");
        std::fs::write(&zip_path, b"zip-fake").unwrap();

        let file = tokio::fs::File::open(&zip_path).await.unwrap();
        let body = StateExportBody {
            file,
            path: zip_path.clone(),
        };
        // Drop direto: simula EOF/abort antes de o consumidor ler.
        drop(body);

        // O `Drop` agenda a remoção na pool de blocking: espera o arquivo
        // sumir (o `TempDir` ainda existe, só o ZIP precisa ir).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while zip_path.exists() {
            assert!(
                deadline > std::time::Instant::now(),
                "o body não removeu o ZIP"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!zip_path.exists());
    }
}

#[cfg(test)]
mod api_key_auth_tests {
    use super::{authenticate, map_error_status};
    use crate::api_keys::ApiKeyService;
    use crate::auth::ControlAuth;
    use crate::manifest_index_stub::ManifestIndex;
    use crate::pipeline::OrchestratorState;
    use crate::server::ServerState;
    use edger_isolation::MockIsolate;
    use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct TestFactory;

    impl IsolateFactory for TestFactory {
        fn create_isolate(
            &self,
            _worker_ref: &edger_core::WorkerRef,
        ) -> Box<dyn edger_core::Isolate> {
            Box::new(MockIsolate::new())
        }
    }

    #[tokio::test]
    async fn locked_api_key_store_waits_then_returns_service_unavailable_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shared-auth.db");
        let keys = Arc::new(ApiKeyService::open(&db).unwrap());
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(TestFactory));
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        let state = OrchestratorState {
            server,
            pool,
            index: ManifestIndex::new(),
            auth: ControlAuth::with_static_key("test-root").with_key_service(keys),
        };
        let lock = rusqlite::Connection::open(&db).unwrap();
        lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-api-key",
            axum::http::HeaderValue::from_static("egk_lock-probe"),
        );
        assert_eq!(
            super::extract_api_key(&headers).as_deref(),
            Some("egk_lock-probe")
        );
        assert!(!state.auth.is_open());
        assert!(state.auth.key_service().is_some());
        assert_ne!(
            state.auth.root_key_for_internal_clients().as_deref(),
            Some("egk_lock-probe")
        );

        let started = Instant::now();
        let error = authenticate(&state, &headers).await.unwrap_err();
        assert_eq!(error.code, "CONSOLE_STORE_UNAVAILABLE");
        assert_eq!(
            map_error_status(&error),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(started.elapsed() >= Duration::from_secs(4));
        lock.execute_batch("ROLLBACK").unwrap();
    }
}

#[cfg(test)]
mod upload_release_gate_tests {
    use super::is_root_manifest_name;
    use super::uploaded_zip_has_unicode_manifest_alias;
    use crate::manifest_index_stub::declares_release;
    use std::io::Write;

    fn uploaded_manifest_declares_release(bytes: &[u8]) -> Result<bool, edger_core::CoreError> {
        Ok(super::uploaded_root_manifests(bytes)?
            .iter()
            .any(declares_release))
    }

    fn zip(files: &[(&str, &str)]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default();
            for (name, contents) in files {
                writer.start_file(*name, options).unwrap();
                writer.write_all(contents.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn root_manifest_yaml_with_release_is_detected() {
        let bytes = zip(&[
            (
                "manifest.yaml",
                "name: app\nversion: \"1.0.0\"\nrelease: \"migrate\"\n",
            ),
            ("index.ts", "Deno.serve(() => new Response('ok'))"),
        ]);
        assert!(uploaded_manifest_declares_release(&bytes).unwrap());
    }

    #[test]
    fn root_manifest_yml_with_release_is_detected() {
        let bytes = zip(&[("manifest.yml", "name: app\nrelease: migrate")]);
        assert!(uploaded_manifest_declares_release(&bytes).unwrap());
    }

    #[test]
    fn empty_or_blank_release_is_not_declared() {
        for manifest in [
            "name: app\nrelease: \"\"\n",
            "name: app\nrelease: \"   \"\n",
            "name: app\n",
        ] {
            let bytes = zip(&[("manifest.yaml", manifest)]);
            assert!(
                !uploaded_manifest_declares_release(&bytes).unwrap(),
                "manifest {manifest:?} must not count as a release declaration"
            );
        }
    }

    #[tokio::test]
    async fn admin_error_redacts_a_known_secret_keeping_status_and_code() {
        let canary = "admin-canary-7c41-ee";
        crate::known_secrets::register_known_secret(canary);
        let err = edger_core::CoreError::new(
            "RELEASE_FAILED",
            format!("release command exited with 1: echo {canary} done"),
        );
        let response = super::admin_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            &err,
            &axum::http::HeaderMap::new(),
        );
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains(canary), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(text.contains("RELEASE_FAILED"), "{text}");
        assert!(text.contains("echo") && text.contains("done"), "{text}");
    }

    #[test]
    fn nested_manifest_with_release_is_not_the_version_root_manifest() {
        let bytes = zip(&[
            ("sub/manifest.yaml", "name: app\nrelease: migrate\n"),
            ("manifest.yaml", "name: app\n"),
        ]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
    }

    #[test]
    fn a_manifest_that_does_not_parse_keeps_the_current_behavior() {
        // invalid YAML for WorkerManifest: the check must not fail the upload
        let bytes = zip(&[("manifest.yaml", "version: [unclosed\nrelease: migrate\n")]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
        // a release field that is not a string does not parse either
        let bytes = zip(&[("manifest.yaml", "name: app\nrelease:\n  a: b\n")]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
    }

    #[test]
    fn non_manifest_entries_are_ignored() {
        let bytes = zip(&[("notes.txt", "release: migrate\n"), ("index.ts", "x")]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
    }

    /// Monta um zip com um `manifest.yaml` único e o tamanho não comprimido
    /// do diretório central patched para `claimed_size` (F4: o uploader
    /// controla esse metadado; a recusa tem que olhar o metadado antes de
    /// descomprimir qualquer coisa).
    fn zip_with_patched_size(content: &str, claimed_size: u32) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer
                .start_file("manifest.yaml", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        let mut bytes = cursor.into_inner();
        let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[central + 24..central + 28].copy_from_slice(&claimed_size.to_le_bytes());
        bytes
    }

    // F4: metadado de manifesto acima do limite é recusado ANTES da leitura,
    // com PAYLOAD_TOO_LARGE (413).
    #[test]
    fn manifest_metadata_over_cap_is_refused_before_read() {
        let bytes = zip_with_patched_size("name: app\n", 2 * 1024 * 1024);
        let err = uploaded_manifest_declares_release(&bytes).unwrap_err();
        assert_eq!(err.code, "PAYLOAD_TOO_LARGE");
        assert_eq!(err.message, "manifest too large");
        assert_eq!(
            super::map_error_status(&err),
            axum::http::StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    // F4: com metadado subdeclarado dentro do limite, conteúdo que passa do
    // cap é recusado no meio da leitura — um erro de leitura/limite nunca
    // autoriza o upload a prosseguir. Desde o zip 9.0.1 (zip-rs/zip2#1022)
    // a própria leitura falha ao passar do tamanho declarado, então a
    // recusa chega como pacote inválido antes do teto duro do EdgeR, que
    // fica como defesa em profundidade.
    #[test]
    fn manifest_read_over_cap_is_refused_even_within_metadata_cap() {
        let content = "x".repeat(super::MAX_MANIFEST_BYTES + 1);
        let bytes = zip_with_patched_size(&content, super::MAX_MANIFEST_BYTES as u32);
        let err = uploaded_manifest_declares_release(&bytes).unwrap_err();
        assert_eq!(err.code, "DEPLOY_INVALID_PACKAGE");
        assert!(
            err.message.starts_with("failed to read manifest entry:"),
            "{}",
            err.message
        );
    }

    // F4: o limite é `>` — um manifesto com exatamente o cap é lido e
    // enviado ao parser (aqui ele não faz parse e segue o comportamento
    // atual), não é recusado como grande demais.
    #[test]
    fn manifest_exactly_at_cap_is_not_refused_as_too_large() {
        let content = "x".repeat(super::MAX_MANIFEST_BYTES);
        let bytes = zip(&[("manifest.yaml", &content)]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
    }

    /// Monta um zip com várias entradas (nomes duplicados permitidos),
    /// patchando o tamanho não comprimido de CADA diretório central para
    /// o `claimed_size` respectivo (G1/F4: o uploader controla esse
    /// metadado; o orçamento agregado tem que somar os tamanhos declarados
    /// antes de ler qualquer uma).
    fn zip_with_patched_sizes(entries: &[(&str, &str, u32)]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            for (name, content, _) in entries {
                writer
                    .start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(content.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        let mut bytes = cursor.into_inner();
        let mut central = 0usize;
        for (_, _, claimed) in entries {
            // procura a PARTIR do registro atual: cada PK\x01\x02 é um
            // registro de diretório central, em ordem de entrada.
            let offset = bytes[central..]
                .windows(4)
                .position(|w| w == b"PK\x01\x02")
                .expect("central directory record");
            central += offset;
            bytes[central + 24..central + 28].copy_from_slice(&claimed.to_le_bytes());
            central += 4;
        }
        bytes
    }

    // G1: manifestos de raiz duplicados cujo TOTAL declarado passa do
    // orçamento são recusados ANTES de ler qualquer um — o limite por
    // entrada sozinho não basta (257 entradas de ~1 MiB leriam ~269 MB).
    // Os nomes `m{n}/../manifest.yaml` são únicos no zip (o writer rejeita
    // duplicatas exatas) e `enclosed_name` os normaliza de volta para o
    // `manifest.yaml` da raiz — o mesmo truque que um pacote malicioso usa.
    #[test]
    fn aggregate_declared_manifest_budget_is_refused_before_reading() {
        let kib = 1024u32;
        let bytes = zip_with_patched_sizes(&[
            ("m0/../manifest.yaml", "name: app\n", 400 * kib),
            ("m1/../manifest.yaml", "name: app\n", 400 * kib),
            ("m2/../manifest.yaml", "name: app\n", 400 * kib),
        ]);
        let err = uploaded_manifest_declares_release(&bytes).unwrap_err();
        assert_eq!(err.code, "PAYLOAD_TOO_LARGE");
        assert_eq!(err.message, "manifest too large");
        assert_eq!(
            super::map_error_status(&err),
            axum::http::StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    // G1: o orçamento agregado vale também para os bytes REALMENTE lidos —
    // metadado subdeclarado dentro do orçamento não autoriza a leitura
    // somada estourar o teto. Desde o zip 9.0.1 (zip-rs/zip2#1022) a
    // leitura do primeiro candidato já falha ao passar do 1 byte declarado,
    // então a recusa chega como pacote inválido antes do orçamento somado.
    #[test]
    fn aggregate_read_manifest_budget_is_refused_when_metadata_lies() {
        let half_plus_one = super::MAX_MANIFEST_BYTES / 2 + 1;
        let content = "x".repeat(half_plus_one);
        let bytes = zip_with_patched_sizes(&[
            ("manifest.yaml", &content, 1),
            ("manifest.yml", &content, 1),
        ]);
        let err = uploaded_manifest_declares_release(&bytes).unwrap_err();
        assert_eq!(err.code, "DEPLOY_INVALID_PACKAGE");
        assert!(
            err.message.starts_with("failed to read manifest entry:"),
            "{}",
            err.message
        );
    }

    // G1: o orçamento é `>` — candidatos cujo total declarado e lido é
    // exatamente o cap seguem para o parser (aqui sem release).
    #[test]
    fn aggregate_manifest_total_at_cap_is_not_refused() {
        let bytes = zip_with_patched_sizes(&[
            ("manifest.yaml", "name: app\n", 512 * 1024),
            ("manifest.yml", "name: app\n", 512 * 1024),
        ]);
        assert!(!uploaded_manifest_declares_release(&bytes).unwrap());
    }

    // G2: nomes de manifesto sem distinção de caixa — `MANIFEST.YAML` e
    // `Manifest.yml` são o manifesto da raiz em filesystem case-insensitive
    // e a recusa tem que cobri-los em todos.
    #[test]
    fn manifest_name_case_variants_are_candidates() {
        let upper = zip(&[(
            "MANIFEST.YAML",
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        )]);
        assert!(uploaded_manifest_declares_release(&upper).unwrap());
        let mixed = zip(&[(
            "Manifest.yml",
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        )]);
        assert!(uploaded_manifest_declares_release(&mixed).unwrap());
    }

    // Emenda 3: o alias Unicode do nome de manifesto é detectado pela
    // defesa extra (não root) — e um nome ASCII exato não é alias.
    #[test]
    fn unicode_manifest_alias_is_detected_by_the_extra_defense() {
        let alias = zip(&[(
            "manife\u{17F}t.yaml",
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        )]);
        assert!(uploaded_zip_has_unicode_manifest_alias(&alias).unwrap());
        let ascii = zip(&[(
            "manifest.yaml",
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        )]);
        assert!(!uploaded_zip_has_unicode_manifest_alias(&ascii).unwrap());
        // o alias também é candidato da detecção de release
        let alias_release = zip(&[(
            "manife\u{17F}t.yaml",
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nrelease: \"true\"\n",
        )]);
        assert!(uploaded_manifest_declares_release(&alias_release).unwrap());
        assert!(is_root_manifest_name("manife\u{17F}t.yaml"));
        assert!(!is_root_manifest_name("notes.yaml"));
    }
}

#[cfg(test)]
mod cron_jobs_list_tests {
    use super::cron_job_entries;
    use crate::cron::{CronJobInfo, CronJobState};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn job(worker: &str, path: &str) -> CronJobInfo {
        CronJobInfo {
            worker: worker.into(),
            schedule: "@every 1h".into(),
            path: path.into(),
            method: "GET".into(),
            state: CronJobState::Active,
            next_run_at: None,
        }
    }

    /// (EDG-34 round 4, F1) The listing resolves the version of each
    /// worker name at most ONCE per request: with 2_000 jobs of one
    /// worker (the F1 shape) the resolver is called once for the name —
    /// never once per job — and every entry gets the version.
    #[test]
    fn cron_job_entries_resolve_each_worker_name_once_per_request() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let resolve = move |name: &str| {
            counter.fetch_add(1, Ordering::SeqCst);
            (name != "gone").then(|| "1.0.0".to_owned())
        };
        let jobs: Vec<CronJobInfo> = (0..2000).map(|i| job("many", &format!("/p{i}"))).collect();
        let entries = cron_job_entries(jobs, |name| name == "many", resolve);
        assert_eq!(entries.len(), 2000);
        assert!(entries.iter().all(|e| e["version"] == "1.0.0"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one resolution per NAME per request, not per job"
        );
    }

    /// (EDG-34 round 4, F1) The scope filter runs BEFORE the resolution:
    /// a name out of scope is never resolved at all; and a name in scope
    /// that does not resolve renders `version: null` from the CACHED
    /// value (the `None` is memoized like the versions).
    #[test]
    fn cron_job_entries_skip_resolution_for_names_out_of_scope() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let resolve = move |name: &str| {
            counter.fetch_add(1, Ordering::SeqCst);
            (name != "gone").then(|| "1.0.0".to_owned())
        };
        let jobs = vec![
            job("in", "/a"),
            job("in", "/b"),
            job("gone", "/a"),
            job("gone", "/b"),
        ];
        let entries = cron_job_entries(jobs, |name| name == "in", resolve);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e["worker"] == "in"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the out-of-scope name is never resolved"
        );

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let entries = cron_job_entries(
            vec![job("gone", "/a"), job("gone", "/b")],
            |_| true,
            move |name: &str| {
                counter.fetch_add(1, Ordering::SeqCst);
                (name != "gone").then(|| "1.0.0".to_owned())
            },
        );
        assert!(entries.iter().all(|e| e["version"].is_null()));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the `None` is cached too");
    }
}

#[cfg(test)]
mod upload_rollback_tests {
    use super::{
        apply_staged_upload, complete_staged_upload, open_upload_base, predict_upload_steps,
        split_upload_path, upload_staging_dir, upload_temp_dir, UPLOAD_AFTER_BACKUP,
        UPLOAD_AFTER_DIR_CHECK, UPLOAD_BEFORE_BACKUP, UPLOAD_BEFORE_OBSTACLE_ERROR,
        UPLOAD_BEFORE_PROBE, UPLOAD_BEFORE_PUBLISH, UPLOAD_CRASH_AFTER,
        UPLOAD_CRASH_AFTER_PLAN_REMOVAL, UPLOAD_CRASH_AFTER_REVISION, UPLOAD_CRASH_BEFORE_PUBLISH,
        UPLOAD_CRASH_DURING_COPY, UPLOAD_CRASH_DURING_ROLLBACK, UPLOAD_FAIL_HARD_LINK,
        UPLOAD_FAULT_AFTER, UPLOAD_TEMP_PREFIX,
    };
    use crate::deploy::ExtractedEntry;
    use crate::interrupted_uploads::{clean_interrupted_uploads, PlanStep, UploadPlan};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    // Relative path -> type and contents. A link records its target and a
    // special file (FIFO) only its type: neither is followed nor opened.
    fn tree(root: &Path) -> BTreeMap<PathBuf, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                let file_type = fs::symlink_metadata(&path).unwrap().file_type();
                if file_type.is_symlink() {
                    let target = fs::read_link(&path).unwrap();
                    out.insert(relative, format!("link:{}", target.display()));
                } else if file_type.is_dir() {
                    out.insert(relative, "dir".into());
                    walk(root, &path, out);
                } else if file_type.is_file() {
                    let contents = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                    out.insert(relative, format!("file:{contents}"));
                } else {
                    out.insert(relative, "special".into());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    // The descriptor phase 2 starts from, as `split_upload_path` opens it.
    fn version_dir(base: &Path) -> std::os::fd::OwnedFd {
        open_upload_base(base).unwrap()
    }

    // A plan for the unified `apply_staged_upload`, predicted from the
    // disk as the test leaves it, with no revision on most fixtures.
    fn test_plan(base: &Path, staging: &Path, entries: &[ExtractedEntry]) -> UploadPlan {
        UploadPlan {
            folder: base.file_name().unwrap().to_os_string(),
            before: crate::interrupted_uploads::read_revision(&version_dir(base))
                .ok()
                .flatten(),
            after: "test-after".into(),
            staging: None,
            steps: predict_upload_steps(&version_dir(base), Path::new(""), staging, entries)
                .unwrap_or_default(),
        }
    }

    fn file(relative: &str) -> ExtractedEntry {
        ExtractedEntry {
            relative: PathBuf::from(relative),
            is_dir: false,
        }
    }

    // Mutation captured: skipping `rollback_upload_steps` leaves `new/`,
    // `new/inner.txt` and the new `over.txt` behind and this test goes red.
    #[test]
    fn a_fault_mid_apply_restores_backups_and_removes_what_was_created() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(base.join("kept")).unwrap();
        fs::write(base.join("kept/old.txt"), b"old").unwrap();
        fs::write(base.join("over.txt"), b"before").unwrap();
        let before = tree(&base);

        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir_all(staging.path().join("new")).unwrap();
        fs::write(staging.path().join("new/inner.txt"), b"inner").unwrap();
        fs::write(staging.path().join("over.txt"), b"after").unwrap();
        fs::write(staging.path().join("z.txt"), b"z").unwrap();
        let entries = [file("new/inner.txt"), file("over.txt"), file("z.txt")];
        let backup = tempfile::Builder::new()
            .prefix(UPLOAD_TEMP_PREFIX)
            .tempdir_in(parent.path())
            .unwrap();
        let backup_path = backup.path().to_path_buf();

        // Steps: created `new/`, created `new/inner.txt`, replaced
        // `over.txt` -> the fault hits before `z.txt`.
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(Some(3)));
        let plan = test_plan(&base, staging.path(), &entries);
        let result = apply_staged_upload(
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &entries,
            backup,
            &plan,
        );
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(None));

        let error = result.expect_err("the injected fault must surface");
        assert_eq!(error.code, "DEPLOY_IO");
        assert!(error.message.contains("injected upload fault"), "{error:?}");
        assert_eq!(tree(&base), before);
        assert_eq!(fs::read(base.join("over.txt")).unwrap(), b"before");
        assert!(!base.join("new").exists());
        // A clean rollback lets the backup TempDir go.
        assert!(!backup_path.exists());
    }

    // EDG-39 review F1: a rescan (which does not take the slot) running right
    // after the backup of a `manifest.yaml` overwrite still sees the manifest,
    // so the version keeps its identity in the index.
    // Mutation captured: going back to `rename(target, backup)` hides the
    // manifest from that rescan, which swaps `review-app@1.0.0` for the
    // inferred `review-app@latest`, and this test goes red.
    #[test]
    fn a_rescan_right_after_the_backup_keeps_the_version_identity() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("review-app");
        fs::create_dir_all(&base).unwrap();
        let manifest = "name: review-app\nversion: '1.0.0'\nentrypoint: index.ts\nkind: fetch\n";
        fs::write(base.join("manifest.yaml"), manifest).unwrap();
        fs::write(
            base.join("index.ts"),
            "Deno.serve(() => new Response('ok'));",
        )
        .unwrap();
        let index =
            crate::manifest_loader::load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
        let identity = |index: &crate::ManifestIndex| {
            index
                .admin_workers()
                .into_iter()
                .map(|worker| format!("{}@{}", worker.name, worker.version))
                .collect::<Vec<_>>()
        };
        assert_eq!(identity(&index), ["review-app@1.0.0"]);
        let _slot =
            crate::deploy::claim_worker_mutation_slot(root.path(), "review-app", "1.0.0").unwrap();
        let scanned = index.clone();
        let report = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = report.clone();
        UPLOAD_AFTER_BACKUP.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                *seen.borrow_mut() = Some(crate::deploy::rescan_workers(&scanned, false).unwrap());
            }))
        });
        let staging = upload_temp_dir(root.path()).unwrap();
        fs::write(staging.path().join("manifest.yaml"), manifest).unwrap();
        let backup = upload_temp_dir(root.path()).unwrap();
        let plan = test_plan(&base, staging.path(), &[file("manifest.yaml")]);
        let result = apply_staged_upload(
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &[file("manifest.yaml")],
            backup,
            &plan,
        );
        UPLOAD_AFTER_BACKUP.with(|hook| hook.borrow_mut().take());
        result.unwrap();

        let report = report
            .borrow_mut()
            .take()
            .expect("the rescan ran mid-apply");
        assert!(report.removed.is_empty(), "removed: {:?}", report.removed);
        assert!(report.added.is_empty(), "added: {:?}", report.added);
        assert_eq!(identity(&index), ["review-app@1.0.0"]);
        assert!(base.join("manifest.yaml").is_file());
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().ino()
    }

    // EDG-39 review R1: a FIFO target (or, EDG-40, a link to one) is refused
    // at once, without being opened — the old open for writing waited for a
    // reader.
    // Mutation captured: dropping the type check makes the probe block on the
    // FIFO and the `recv_timeout` below fails the test instead of hanging.
    #[cfg(unix)]
    #[test]
    fn a_fifo_target_is_refused_without_blocking() {
        for name in ["pipe", "pipe-link"] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            let status = std::process::Command::new("mkfifo")
                .arg(base.join("pipe"))
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            std::os::unix::fs::symlink("pipe", base.join("pipe-link")).unwrap();
            let before = tree(&base);
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
            fs::write(staging.path().join(name), b"new").unwrap();

            let (sender, receiver) = std::sync::mpsc::channel();
            let (thread_base, staging_path) = (base.clone(), staging.path().to_path_buf());
            let backup = tempfile::tempdir_in(parent.path()).unwrap();
            let entries = [file("fresh.txt"), file(name)];
            std::thread::spawn(move || {
                let plan = test_plan(&thread_base, &staging_path, &entries);
                let result = apply_staged_upload(
                    &version_dir(&thread_base),
                    Path::new(""),
                    Path::new(""),
                    &staging_path,
                    &entries,
                    backup,
                    &plan,
                );
                let _ = sender.send(result);
            });
            let result = receiver
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{name}: the upload blocked on the FIFO"));
            let error = result.expect_err(name);
            // EDG-40: the link itself is refused before its FIFO is reached.
            let (code, message) = match name {
                "pipe" => ("DEPLOY_IO", "failed to write file: not a regular file"),
                _ => (
                    "DEPLOY_PATH_DENIED",
                    "zip entry crosses a symbolic link: pipe-link",
                ),
            };
            assert_eq!(error.code, code, "{name}");
            assert_eq!(error.message, message, "{name}");
            assert_eq!(tree(&base), before, "{name}");
        }
    }

    // EDG-39 review R2: a failure between the backup and the publication
    // leaves the target untouched — same inode, contents, mode and links —
    // with the hard-link backup (two links) and with the copy (one link).
    // Mutation captured: recording `Replaced` before the publication makes
    // the rollback put the backup over the untouched target; with the copy
    // that is another inode and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_failure_before_publication_leaves_the_target_untouched() {
        for force_copy in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("a"), b"old").unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(base.join("a"), fs::Permissions::from_mode(0o751)).unwrap();
            }
            if !force_copy {
                fs::hard_link(base.join("a"), base.join("b")).unwrap();
            }
            let inode_before = inode(&base.join("a"));
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::write(staging.path().join("a"), b"new").unwrap();
            let staged = staging.path().join("a");
            // The publication rename fails: its source is gone.
            UPLOAD_AFTER_BACKUP.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || fs::remove_file(staged).unwrap()))
            });
            UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(force_copy));
            let backup = tempfile::tempdir_in(parent.path()).unwrap();
            let backup_path = backup.path().to_path_buf();
            let plan = test_plan(&base, staging.path(), &[file("a")]);
            let result = apply_staged_upload(
                &version_dir(&base),
                Path::new(""),
                Path::new(""),
                staging.path(),
                &[file("a")],
                backup,
                &plan,
            );
            UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(false));
            UPLOAD_AFTER_BACKUP.with(|hook| hook.borrow_mut().take());

            let error = result.expect_err("the publication rename fails");
            assert_eq!(error.code, "DEPLOY_IO");
            assert_eq!(fs::read(base.join("a")).unwrap(), b"old");
            assert_eq!(inode(&base.join("a")), inode_before, "copy={force_copy}");
            assert_eq!(mode(&base.join("a")), 0o751);
            assert!(!backup_path.exists(), "a clean rollback drops the backup");
            if !force_copy {
                fs::write(base.join("b"), b"consumer update").unwrap();
                assert_eq!(fs::read(base.join("a")).unwrap(), b"consumer update");
            }
        }
    }

    // EDG-39 review R2: with two links and the hard link failing, a copy
    // could not keep `b` tied to `a` through a rollback: the entry is refused
    // cleanly with the hard-link error and both links stay tied.
    // Mutation captured: falling back to the copy regardless of `nlink`
    // turns this refusal into a success and the test goes red.
    #[cfg(unix)]
    #[test]
    fn a_failed_hard_link_on_a_multiply_linked_file_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("a"), b"old").unwrap();
        fs::hard_link(base.join("a"), base.join("b")).unwrap();
        let before = tree(&base);
        let inode_before = inode(&base.join("a"));
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
        fs::write(staging.path().join("a"), b"new").unwrap();
        let backup = tempfile::tempdir_in(parent.path()).unwrap();

        UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(true));
        let plan = test_plan(&base, staging.path(), &[file("fresh.txt"), file("a")]);
        let result = apply_staged_upload(
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &[file("fresh.txt"), file("a")],
            backup,
            &plan,
        );
        UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(false));

        let error = result.expect_err("a copy cannot keep the links");
        assert_eq!(error.code, "DEPLOY_IO");
        assert_eq!(
            error.message,
            "failed to write file: injected hard link failure"
        );
        assert_eq!(tree(&base), before);
        assert_eq!(inode(&base.join("a")), inode_before);
        fs::write(base.join("b"), b"consumer update").unwrap();
        assert_eq!(fs::read(base.join("a")).unwrap(), b"consumer update");
    }

    // EDG-39 review R2: a single-link file backed up by copy and rolled back
    // after its publication gets its bytes and mode back; with the hard link
    // (two links) the rollback also restores the inode, so `b` stays tied.
    #[cfg(unix)]
    #[test]
    fn a_rollback_after_publication_restores_bytes_mode_and_links() {
        for force_copy in [true, false] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("a"), b"old").unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(base.join("a"), fs::Permissions::from_mode(0o751)).unwrap();
            }
            if !force_copy {
                fs::hard_link(base.join("a"), base.join("b")).unwrap();
            }
            let inode_before = inode(&base.join("a"));
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::write(staging.path().join("a"), b"new").unwrap();
            fs::write(staging.path().join("z"), b"z").unwrap();
            let backup = tempfile::tempdir_in(parent.path()).unwrap();

            // Step 1 is the published `a`; the fault hits before `z`.
            UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(force_copy));
            UPLOAD_FAULT_AFTER.with(|fault| fault.set(Some(1)));
            let plan = test_plan(&base, staging.path(), &[file("a"), file("z")]);
            let result = apply_staged_upload(
                &version_dir(&base),
                Path::new(""),
                Path::new(""),
                staging.path(),
                &[file("a"), file("z")],
                backup,
                &plan,
            );
            UPLOAD_FAULT_AFTER.with(|fault| fault.set(None));
            UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(false));

            assert!(result.is_err());
            assert_eq!(
                fs::read(base.join("a")).unwrap(),
                b"old",
                "copy={force_copy}"
            );
            assert_eq!(mode(&base.join("a")), 0o751, "copy={force_copy}");
            assert!(!base.join("z").exists());
            if !force_copy {
                assert_eq!(inode(&base.join("a")), inode_before);
                assert_eq!(inode(&base.join("b")), inode_before);
            }
        }
    }

    // EDG-39 review R3: an obstacle in `?path=` that disappears right before
    // its error is selected never makes the upload create anything outside
    // the record: the path check writes nothing, the segment is created in
    // phase 2 (and undone by a rollback), or the upload succeeds.
    // Mutation captured: selecting the error with `create_dir_all` (the old
    // helper) creates `taken/nested` during the check and this test goes red.
    #[test]
    fn a_path_obstacle_removed_in_a_race_leaves_no_unrecorded_dir() {
        for fault in [Some(1), None] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("taken"), b"obstacle").unwrap();
            let base = fs::canonicalize(&base).unwrap();
            let obstacle = base.join("taken");
            UPLOAD_BEFORE_OBSTACLE_ERROR.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || fs::remove_file(obstacle).unwrap()))
            });
            let split = split_upload_path(&base, "taken/nested");
            UPLOAD_BEFORE_OBSTACLE_ERROR.with(|hook| hook.borrow_mut().take());
            let (existing_dir, existing, missing) = split.unwrap();
            assert_eq!(existing, Path::new(""));
            assert_eq!(missing, Path::new("taken/nested"));
            assert!(!base.join("taken").exists(), "the path check wrote nothing");

            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
            let backup = tempfile::tempdir_in(parent.path()).unwrap();
            UPLOAD_FAULT_AFTER.with(|cell| cell.set(fault));
            let plan = test_plan(&base, staging.path(), &[file("fresh.txt")]);
            let result = apply_staged_upload(
                &existing_dir,
                &existing,
                &missing,
                staging.path(),
                &[file("fresh.txt")],
                backup,
                &plan,
            );
            UPLOAD_FAULT_AFTER.with(|cell| cell.set(None));
            match fault {
                Some(_) => {
                    assert!(result.is_err());
                    assert_eq!(tree(&base), BTreeMap::new());
                }
                None => {
                    result.unwrap();
                    assert_eq!(
                        fs::read(base.join("taken/nested/fresh.txt")).unwrap(),
                        b"fresh"
                    );
                }
            }
        }
    }

    // EDG-39 review R3, phase 2: an entry whose parent is a file that
    // disappears right before its error is selected is created level by
    // level through the record (a later fault removes it again).
    #[test]
    fn an_entry_obstacle_removed_in_a_race_is_created_through_the_record() {
        for fault in [Some(1), None] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("x"), b"obstacle").unwrap();
            let obstacle = base.join("x");
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::create_dir_all(staging.path().join("x")).unwrap();
            fs::write(staging.path().join("x/y.txt"), b"y").unwrap();
            let backup = tempfile::tempdir_in(parent.path()).unwrap();
            UPLOAD_BEFORE_OBSTACLE_ERROR.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || fs::remove_file(obstacle).unwrap()))
            });
            UPLOAD_FAULT_AFTER.with(|cell| cell.set(fault));
            let plan = test_plan(&base, staging.path(), &[file("x/y.txt")]);
            let result = apply_staged_upload(
                &version_dir(&base),
                Path::new(""),
                Path::new(""),
                staging.path(),
                &[file("x/y.txt")],
                backup,
                &plan,
            );
            UPLOAD_FAULT_AFTER.with(|cell| cell.set(None));
            UPLOAD_BEFORE_OBSTACLE_ERROR.with(|hook| hook.borrow_mut().take());
            match fault {
                Some(_) => {
                    assert!(result.is_err());
                    assert_eq!(tree(&base), BTreeMap::new());
                }
                None => {
                    result.unwrap();
                    assert_eq!(fs::read(base.join("x/y.txt")).unwrap(), b"y");
                }
            }
        }
    }

    // Control: without the fault the same plan applies in full.
    #[test]
    fn without_a_fault_the_staged_entries_apply() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("over.txt"), b"before").unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir_all(staging.path().join("new")).unwrap();
        fs::write(staging.path().join("new/inner.txt"), b"inner").unwrap();
        fs::write(staging.path().join("over.txt"), b"after").unwrap();
        let entries = [file("new/inner.txt"), file("over.txt")];
        let backup = tempfile::tempdir_in(parent.path()).unwrap();

        let plan = test_plan(&base, staging.path(), &entries);
        apply_staged_upload(
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &entries,
            backup,
            &plan,
        )
        .unwrap();
        assert_eq!(fs::read(base.join("over.txt")).unwrap(), b"after");
        assert_eq!(fs::read(base.join("new/inner.txt")).unwrap(), b"inner");
    }

    // EDG-40: an intermediate directory swapped for a link to an outside dir
    // in a race never makes the upload write outside. Swapped after the walk
    // checked it and before it opened it, the `O_NOFOLLOW` open fails
    // (`ELOOP`): 400 DEPLOY_PATH_DENIED and the earlier entry is rolled back.
    // Swapped after it was opened and right before the publication, the
    // `renameat` is relative to the descriptor already held, so the file is
    // published inside the original directory (now `sub-orig`).
    // Mutation captured: opening the directory without `O_NOFOLLOW` follows
    // the swapped link, publishes `x.txt` in `outside` and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_link_in_a_race_never_writes_outside() {
        for (after_open, replace) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("after_open={after_open} replace={replace}");
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            let outside = parent.path().join("outside");
            fs::create_dir_all(base.join("sub")).unwrap();
            fs::create_dir_all(&outside).unwrap();
            fs::write(base.join("kept.txt"), b"kept").unwrap();
            if replace {
                fs::write(base.join("sub/x.txt"), b"old").unwrap();
            }
            let original_sub = tree(&base.join("sub"));
            let staging = tempfile::tempdir_in(parent.path()).unwrap();
            fs::create_dir_all(staging.path().join("sub")).unwrap();
            fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
            fs::write(staging.path().join("sub/x.txt"), b"new").unwrap();
            let backup = tempfile::tempdir_in(parent.path()).unwrap();

            let (hook_base, hook_outside) = (base.clone(), outside.clone());
            let swap: Box<dyn FnOnce()> = Box::new(move || {
                fs::rename(hook_base.join("sub"), hook_base.join("sub-orig")).unwrap();
                std::os::unix::fs::symlink(&hook_outside, hook_base.join("sub")).unwrap();
            });
            if after_open {
                UPLOAD_BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(swap));
            } else {
                UPLOAD_AFTER_DIR_CHECK.with(|hook| *hook.borrow_mut() = Some(swap));
            }
            // The publication hook fires on the first publication: `sub/x.txt`
            // goes first there; the check hook needs `fresh.txt` applied
            // before, to show its rollback.
            let entries = if after_open {
                [file("sub/x.txt"), file("fresh.txt")]
            } else {
                [file("fresh.txt"), file("sub/x.txt")]
            };
            let plan = test_plan(&base, staging.path(), &entries);
            let result = apply_staged_upload(
                &version_dir(&base),
                Path::new(""),
                Path::new(""),
                staging.path(),
                &entries,
                backup,
                &plan,
            );
            let hook_ran = UPLOAD_BEFORE_PUBLISH
                .with(|hook| hook.borrow_mut().take())
                .is_none()
                && UPLOAD_AFTER_DIR_CHECK
                    .with(|hook| hook.borrow_mut().take())
                    .is_none();
            assert!(hook_ran, "{case}: the swap ran");

            assert_eq!(tree(&outside), BTreeMap::new(), "{case}: nothing outside");
            assert_eq!(
                fs::read_link(base.join("sub")).unwrap(),
                outside,
                "{case}: the link itself is untouched"
            );
            if after_open {
                result.unwrap_or_else(|err| panic!("{case}: {err:?}"));
                assert_eq!(fs::read(base.join("sub-orig/x.txt")).unwrap(), b"new");
                assert_eq!(fs::read(base.join("fresh.txt")).unwrap(), b"fresh");
            } else {
                let error = result.expect_err(&case);
                assert_eq!(error.code, "DEPLOY_PATH_DENIED", "{case}");
                assert_eq!(
                    error.message, "zip entry crosses a symbolic link: sub/x.txt",
                    "{case}"
                );
                assert_eq!(tree(&base.join("sub-orig")), original_sub, "{case}");
                assert!(!base.join("fresh.txt").exists(), "{case}: rolled back");
                assert_eq!(fs::read(base.join("kept.txt")).unwrap(), b"kept");
            }
        }
    }

    // EDG-40: a version dir swapped for a link since `resolve_worker_dir`
    // canonicalized it is refused by the `O_NOFOLLOW` open of the base, and
    // nothing is written through it.
    // Mutation captured: opening the base without `O_NOFOLLOW` accepts the
    // link and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_version_dir_swapped_for_a_link_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let real = parent.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = parent.path().join("app");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let error = split_upload_path(&alias, "").expect_err("the base is a link");
        assert_eq!(error.code, "NOT_FOUND");
        assert!(
            error.message.starts_with("worker directory unavailable: "),
            "{error:?}"
        );
        assert_eq!(tree(&real), BTreeMap::new());
        assert!(fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    // Plants `<base>/<name>` as a link to `<outside>/<name>` from a hook.
    #[cfg(unix)]
    fn swap_for_outside_link(base: &Path, outside: &Path, name: &str) -> Box<dyn FnOnce()> {
        let (target, link) = (outside.join(name), base.join(name));
        Box::new(move || {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
        })
    }

    // A version `app` with `a` = "old" and an outside dir with `a` =
    // "outside", plus a staging dir holding `fresh.txt`, `a` and `z`.
    #[cfg(unix)]
    struct SwapFixture {
        parent: tempfile::TempDir,
        base: PathBuf,
        outside: PathBuf,
        staging: tempfile::TempDir,
    }

    #[cfg(unix)]
    fn swap_fixture() -> SwapFixture {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        let outside = parent.path().join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(base.join("a"), b"old").unwrap();
        fs::write(outside.join("a"), b"outside").unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
        fs::write(staging.path().join("a"), b"new").unwrap();
        fs::write(staging.path().join("z"), b"z").unwrap();
        SwapFixture {
            parent,
            base,
            outside,
            staging,
        }
    }

    #[cfg(unix)]
    fn assert_link_kept(fixture: &SwapFixture, case: &str) {
        assert_eq!(
            fs::read_link(fixture.base.join("a")).unwrap(),
            fixture.outside.join("a"),
            "{case}: the link entry is back in place"
        );
        assert_eq!(
            fs::read(fixture.outside.join("a")).unwrap(),
            b"outside",
            "{case}: the outside bytes are untouched"
        );
        assert_eq!(
            std::os::unix::fs::MetadataExt::nlink(
                &fs::metadata(fixture.outside.join("a")).unwrap()
            ),
            1,
            "{case}: no link to the outside file was taken"
        );
        assert!(
            !fixture.base.join("fresh.txt").exists(),
            "{case}: rolled back"
        );
    }

    // EDG-40: the final target checked as a regular file and swapped for a
    // link to an outside file right before the write probe: the probe's
    // `O_NOFOLLOW` open refuses it (400 DEPLOY_PATH_DENIED), the earlier entry
    // is rolled back and the outside file keeps its bytes.
    // Mutation captured: probing without `O_NOFOLLOW` opens the outside file,
    // the upload succeeds and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_target_swapped_for_a_link_before_the_probe_is_refused() {
        let fixture = swap_fixture();
        let swap = swap_for_outside_link(&fixture.base, &fixture.outside, "a");
        UPLOAD_BEFORE_PROBE.with(|hook| *hook.borrow_mut() = Some(swap));
        let backup = tempfile::tempdir_in(fixture.parent.path()).unwrap();
        let plan = test_plan(
            &fixture.base,
            fixture.staging.path(),
            &[file("fresh.txt"), file("a")],
        );
        let result = apply_staged_upload(
            &version_dir(&fixture.base),
            Path::new(""),
            Path::new(""),
            fixture.staging.path(),
            &[file("fresh.txt"), file("a")],
            backup,
            &plan,
        );
        let ran = UPLOAD_BEFORE_PROBE
            .with(|hook| hook.borrow_mut().take())
            .is_none();
        assert!(ran, "the swap ran");

        let error = result.expect_err("a link target is refused");
        assert_eq!(error.code, "DEPLOY_PATH_DENIED");
        assert_eq!(error.message, "zip entry crosses a symbolic link: a");
        assert_link_kept(&fixture, "probe");
    }

    // EDG-40: with the hard link failing, the copy fallback of the backup
    // reads the target with `O_NOFOLLOW`: a target swapped for a link to an
    // outside file right before the backup is refused, nothing of the
    // outside file is copied, and the rollback is clean (no backup kept).
    // Mutation captured: opening the copy source without `O_NOFOLLOW` copies
    // the outside file, the upload succeeds and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_target_swapped_for_a_link_before_the_copy_backup_is_refused() {
        let fixture = swap_fixture();
        let swap = swap_for_outside_link(&fixture.base, &fixture.outside, "a");
        UPLOAD_BEFORE_BACKUP.with(|hook| *hook.borrow_mut() = Some(swap));
        UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(true));
        let backup = tempfile::tempdir_in(fixture.parent.path()).unwrap();
        let backup_path = backup.path().to_path_buf();
        let plan = test_plan(
            &fixture.base,
            fixture.staging.path(),
            &[file("fresh.txt"), file("a")],
        );
        let result = apply_staged_upload(
            &version_dir(&fixture.base),
            Path::new(""),
            Path::new(""),
            fixture.staging.path(),
            &[file("fresh.txt"), file("a")],
            backup,
            &plan,
        );
        UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(false));
        let ran = UPLOAD_BEFORE_BACKUP
            .with(|hook| hook.borrow_mut().take())
            .is_none();
        assert!(ran, "the swap ran");

        let error = result.expect_err("a link target is refused");
        assert_eq!(error.code, "DEPLOY_PATH_DENIED");
        assert_eq!(error.message, "zip entry crosses a symbolic link: a");
        assert_link_kept(&fixture, "copy");
        assert!(!backup_path.exists(), "a clean rollback drops the backup");
    }

    // EDG-40: the backup hard link is taken with `linkat` WITHOUT
    // `AT_SYMLINK_FOLLOW`: a target swapped for a link to an outside file
    // right before the backup is backed up as that link entry itself (the
    // backup holds the link, never a second name of the outside file), and
    // a later fault puts the link entry back. The outside file keeps its
    // bytes and its single name.
    // Mutation captured: `linkat` with `AT_SYMLINK_FOLLOW` backs up the
    // outside file (a regular file with two names), the rollback renames it
    // over `a` and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_target_swapped_for_a_link_before_the_hard_link_backup_backs_up_the_link() {
        let fixture = swap_fixture();
        let swap = swap_for_outside_link(&fixture.base, &fixture.outside, "a");
        UPLOAD_BEFORE_BACKUP.with(|hook| *hook.borrow_mut() = Some(swap));
        let backup = tempfile::tempdir_in(fixture.parent.path()).unwrap();
        let backup_entry = backup.path().join("0");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let record = seen.clone();
        UPLOAD_AFTER_BACKUP.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                *record.borrow_mut() = Some(fs::read_link(&backup_entry).ok());
            }))
        });
        // Step 1 is the published `a`; the fault hits before `z`.
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(Some(1)));
        let plan = test_plan(
            &fixture.base,
            fixture.staging.path(),
            &[file("a"), file("z")],
        );
        let result = apply_staged_upload(
            &version_dir(&fixture.base),
            Path::new(""),
            Path::new(""),
            fixture.staging.path(),
            &[file("a"), file("z")],
            backup,
            &plan,
        );
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(None));
        UPLOAD_AFTER_BACKUP.with(|hook| hook.borrow_mut().take());
        let ran = UPLOAD_BEFORE_BACKUP
            .with(|hook| hook.borrow_mut().take())
            .is_none();
        assert!(ran, "the swap ran");

        let error = result.expect_err("the injected fault must surface");
        assert!(error.message.contains("injected upload fault"), "{error:?}");
        assert_eq!(
            seen.borrow_mut().take().expect("the backup was taken"),
            Some(fixture.outside.join("a")),
            "the backup holds the link entry itself"
        );
        assert_link_kept(&fixture, "hard link");
        assert!(!fixture.base.join("z").exists());
    }

    // EDG-40: the rollback walks back to each step without following links.
    // `sub/a` is replaced, then `sub` is moved to `sub-orig` inside the
    // version and swapped for a link to an outside dir, and the next entry
    // fails: the rollback refuses to cross that link, so the outside `a`
    // never receives the old bytes; the step stays undone (`sub-orig/a`
    // keeps the new bytes), both `warn` lines are emitted and the backup dir
    // is kept with the old bytes, as decision 4 says.
    // Mutation captured: walking the rollback without `O_NOFOLLOW` renames
    // the backup over the outside `a` and this test goes red.
    #[cfg(unix)]
    #[test]
    fn a_rollback_never_follows_a_directory_swapped_for_a_link() {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Capture(log.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);

        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        let outside = parent.path().join("outside");
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(base.join("sub/a"), b"old").unwrap();
        fs::write(outside.join("a"), b"outside").unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir_all(staging.path().join("sub")).unwrap();
        fs::write(staging.path().join("sub/a"), b"new").unwrap();
        fs::write(staging.path().join("b"), b"b").unwrap();
        let backup = tempfile::tempdir_in(parent.path()).unwrap();
        let backup_path = backup.path().to_path_buf();

        let (hook_base, hook_outside) = (base.clone(), outside.clone());
        UPLOAD_BEFORE_PUBLISH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::rename(hook_base.join("sub"), hook_base.join("sub-orig")).unwrap();
                std::os::unix::fs::symlink(&hook_outside, hook_base.join("sub")).unwrap();
            }))
        });
        // Step 1 is the published `sub/a`; the fault hits before `b`.
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(Some(1)));
        let plan = test_plan(&base, staging.path(), &[file("sub/a"), file("b")]);
        let result = apply_staged_upload(
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &[file("sub/a"), file("b")],
            backup,
            &plan,
        );
        UPLOAD_FAULT_AFTER.with(|fault| fault.set(None));
        let ran = UPLOAD_BEFORE_PUBLISH
            .with(|hook| hook.borrow_mut().take())
            .is_none();
        assert!(ran, "the swap ran");

        let error = result.expect_err("the injected fault must surface");
        assert!(error.message.contains("injected upload fault"), "{error:?}");
        assert_eq!(fs::read(outside.join("a")).unwrap(), b"outside");
        assert_eq!(
            tree(&outside),
            BTreeMap::from([(PathBuf::from("a"), "file:outside".to_string())])
        );
        assert_eq!(fs::read(base.join("sub-orig/a")).unwrap(), b"new");
        assert_eq!(fs::read(backup_path.join("0")).unwrap(), b"old");
        let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        assert!(text.contains("files upload rollback step failed"), "{text}");
        assert!(text.contains("path=sub/a"), "{text}");
        assert!(
            text.contains("files upload rollback incomplete; backup dir kept"),
            "{text}"
        );
    }

    // EDG-195 (D2): the plan is read before the reservation, so a
    // revision marker that is a link fails the plan and holds no
    // claim; the version is untouched.
    #[test]
    fn build_upload_plan_refuses_a_revision_link_before_any_effect() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        let outside = parent.path().join("outside");
        fs::write(&outside, "rev-outside").unwrap();
        std::os::unix::fs::symlink(&outside, base.join(".edger-revision")).unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
        let error = super::build_upload_plan(
            &base,
            &version_dir(&base),
            Path::new(""),
            Path::new(""),
            staging.path(),
            &[file("fresh.txt")],
        )
        .expect_err("a revision link must fail the plan");
        assert_eq!(error.code, "DEPLOY_IO");
        assert!(!base.join("fresh.txt").exists());
    }

    // EDG-195: the prediction names the steps phase 2 will take, with
    // the backup name of each replacement.
    #[test]
    fn predict_names_created_replaced_and_backup_names() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(base.join("kept")).unwrap();
        fs::write(base.join("over.txt"), b"before").unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir_all(staging.path().join("new")).unwrap();
        fs::write(staging.path().join("new/inner.txt"), b"inner").unwrap();
        fs::write(staging.path().join("over.txt"), b"after").unwrap();
        let entries = [file("new/inner.txt"), file("over.txt")];
        let steps =
            predict_upload_steps(&version_dir(&base), Path::new(""), staging.path(), &entries)
                .unwrap();
        assert_eq!(
            steps,
            vec![
                PlanStep::CreatedDir(PathBuf::from("new")),
                PlanStep::CreatedFile(PathBuf::from("new/inner.txt")),
                PlanStep::Replaced {
                    target: PathBuf::from("over.txt"),
                    backup: "0".into(),
                },
            ]
        );
    }

    // EDG-195 (D5): a parent that is a file, or a link, stops the
    // prediction: nothing after the obstacle is predicted.
    #[test]
    fn predict_stops_at_the_first_obstacle() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("taken"), b"a file, not a dir").unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        fs::create_dir_all(staging.path().join("taken")).unwrap();
        fs::write(staging.path().join("taken/inner.txt"), b"inner").unwrap();
        fs::write(staging.path().join("after.txt"), b"after").unwrap();
        let steps = predict_upload_steps(
            &version_dir(&base),
            Path::new(""),
            staging.path(),
            &[file("taken/inner.txt"), file("after.txt")],
        )
        .unwrap();
        assert!(steps.is_empty(), "{steps:?}");
        let outside = parent.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("linked")).unwrap();
        fs::create_dir_all(staging.path().join("linked")).unwrap();
        fs::write(staging.path().join("linked/inner.txt"), b"inner").unwrap();
        let steps = predict_upload_steps(
            &version_dir(&base),
            Path::new(""),
            staging.path(),
            &[file("linked/inner.txt"), file("after.txt")],
        )
        .unwrap();
        assert!(steps.is_empty(), "{steps:?}");
    }

    // EDG-195: a `?path=` whose folders are missing predicts their
    // creation, and a deep path and a thousand files predict whole.
    #[test]
    fn predict_covers_missing_path_deep_and_thousand_files() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        let staging = tempfile::tempdir_in(parent.path()).unwrap();
        let mut entries = Vec::new();
        for index in 0..1000 {
            let name = format!("file-{index}.txt");
            fs::write(staging.path().join(&name), b"x").unwrap();
            entries.push(file(&name));
        }
        let steps = predict_upload_steps(
            &version_dir(&base),
            Path::new("inner"),
            staging.path(),
            &entries,
        )
        .unwrap();
        assert_eq!(steps.len(), 1001);
        assert_eq!(steps[0], PlanStep::CreatedDir(PathBuf::from("inner")));
        let deep = parent.path().join("deep-app");
        fs::create_dir_all(&deep).unwrap();
        let deep_staging = tempfile::tempdir_in(parent.path()).unwrap();
        let mut relative = PathBuf::new();
        for level in 0..20 {
            relative.push(format!("d{level}"));
        }
        relative.push("leaf.txt");
        fs::create_dir_all(deep_staging.path().join(&relative).parent().unwrap()).unwrap();
        fs::write(deep_staging.path().join(&relative), b"x").unwrap();
        let steps = predict_upload_steps(
            &version_dir(&deep),
            Path::new(""),
            deep_staging.path(),
            &[file(&relative.to_string_lossy())],
        )
        .unwrap();
        assert_eq!(steps.len(), 21);
    }

    // EDG-195: the child builds the same fixture, goes through the
    // production `apply_staged_upload` / `complete_staged_upload` and
    // dies; the parent's next-start cleanup restores the tree.
    // Spawned by `a_crash_mid_upload_is_undone_by_the_next_start`.
    #[test]
    fn crash_child() {
        let Some(dir) = std::env::var_os("EDGER_UPLOAD_CRASH_DIR") else {
            return;
        };
        let mode = std::env::var("EDGER_UPLOAD_CRASH_MODE").unwrap();
        let parent = PathBuf::from(dir);
        let base = parent.join("app");
        let sub = std::env::var_os("EDGER_UPLOAD_CRASH_SUB").is_some();
        if sub {
            fs::create_dir_all(base.join("sub")).unwrap();
            fs::write(base.join(".edger-revision"), "rev-before\n").unwrap();
            let staging = upload_staging_dir(&parent).unwrap();
            fs::write(staging.path().join("fresh.txt"), b"fresh").unwrap();
            let entries = [file("fresh.txt")];
            let plan = UploadPlan {
                folder: "app".into(),
                before: Some("rev-before".into()),
                after: "rev-after".into(),
                staging: staging.path().file_name().map(std::ffi::OsString::from),
                steps: predict_upload_steps(
                    &version_dir(&base.join("sub")),
                    Path::new("inner"),
                    staging.path(),
                    &entries,
                )
                .unwrap()
                .into_iter()
                .map(|step| match step {
                    PlanStep::CreatedDir(path) => PlanStep::CreatedDir(Path::new("sub").join(path)),
                    PlanStep::CreatedFile(path) => {
                        PlanStep::CreatedFile(Path::new("sub").join(path))
                    }
                    PlanStep::Replaced { target, backup } => PlanStep::Replaced {
                        target: Path::new("sub").join(target),
                        backup,
                    },
                })
                .collect(),
            };
            let backup = tempfile::Builder::new()
                .prefix(".edger-upload-old-")
                .tempdir_in(&parent)
                .unwrap();
            let crash: usize = mode.strip_prefix("step:").unwrap().parse().unwrap();
            UPLOAD_CRASH_AFTER.with(|point| point.set(Some(crash)));
            let _ = apply_staged_upload(
                &version_dir(&base.join("sub")),
                Path::new("sub"),
                Path::new("inner"),
                staging.path(),
                &entries,
                backup,
                &plan,
            );
            panic!("the crash point did not fire");
        }
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("over.txt"), b"before").unwrap();
        fs::write(base.join("manifest.yaml"), b"old manifest").unwrap();
        fs::write(base.join("big.txt"), vec![b'x'; 200 * 1024]).unwrap();
        fs::write(base.join(".edger-revision"), "rev-before\n").unwrap();
        let staging = upload_staging_dir(&parent).unwrap();
        fs::create_dir_all(staging.path().join("new")).unwrap();
        fs::write(staging.path().join("new/inner.txt"), b"inner").unwrap();
        fs::write(staging.path().join("over.txt"), b"after").unwrap();
        fs::write(staging.path().join("manifest.yaml"), b"new manifest").unwrap();
        fs::write(staging.path().join("big.txt"), vec![b'y'; 200 * 1024]).unwrap();
        fs::write(staging.path().join("z.txt"), b"z").unwrap();
        let entries = [
            file("manifest.yaml"),
            file("new/inner.txt"),
            file("over.txt"),
            file("z.txt"),
        ];
        let plan = UploadPlan {
            folder: "app".into(),
            before: Some("rev-before".into()),
            after: "rev-after".into(),
            staging: staging.path().file_name().map(std::ffi::OsString::from),
            steps: predict_upload_steps(
                &version_dir(&base),
                Path::new(""),
                staging.path(),
                &entries,
            )
            .unwrap(),
        };
        let backup = tempfile::Builder::new()
            .prefix(".edger-upload-old-")
            .tempdir_in(&parent)
            .unwrap();
        if std::env::var_os("EDGER_UPLOAD_CRASH_NO_LINK").is_some() {
            UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(true));
        }
        match mode.as_str() {
            mode if mode.starts_with("step:") => {
                UPLOAD_CRASH_AFTER.with(|point| {
                    point.set(Some(mode.strip_prefix("step:").unwrap().parse().unwrap()))
                });
                let _ = apply_staged_upload(
                    &version_dir(&base),
                    Path::new(""),
                    Path::new(""),
                    staging.path(),
                    &entries,
                    backup,
                    &plan,
                );
            }
            "copy" => {
                UPLOAD_FAIL_HARD_LINK.with(|fail| fail.set(true));
                UPLOAD_CRASH_DURING_COPY.with(|crash| crash.set(true));
                let copy_entries = [file("big.txt")];
                let copy_plan = UploadPlan {
                    folder: "app".into(),
                    before: Some("rev-before".into()),
                    after: "rev-after".into(),
                    staging: staging.path().file_name().map(std::ffi::OsString::from),
                    steps: predict_upload_steps(
                        &version_dir(&base),
                        Path::new(""),
                        staging.path(),
                        &copy_entries,
                    )
                    .unwrap(),
                };
                let _ = apply_staged_upload(
                    &version_dir(&base),
                    Path::new(""),
                    Path::new(""),
                    staging.path(),
                    &copy_entries,
                    backup,
                    &copy_plan,
                );
            }
            "publish" => {
                UPLOAD_CRASH_BEFORE_PUBLISH.with(|crash| crash.set(true));
                let publish_entries = [file("over.txt")];
                let publish_plan = UploadPlan {
                    folder: "app".into(),
                    before: Some("rev-before".into()),
                    after: "rev-after".into(),
                    staging: staging.path().file_name().map(std::ffi::OsString::from),
                    steps: predict_upload_steps(
                        &version_dir(&base),
                        Path::new(""),
                        staging.path(),
                        &publish_entries,
                    )
                    .unwrap(),
                };
                let _ = apply_staged_upload(
                    &version_dir(&base),
                    Path::new(""),
                    Path::new(""),
                    staging.path(),
                    &publish_entries,
                    backup,
                    &publish_plan,
                );
            }
            "rollback" => {
                UPLOAD_FAULT_AFTER.with(|fault| fault.set(Some(1)));
                UPLOAD_CRASH_DURING_ROLLBACK.with(|crash| crash.set(true));
                let _ = apply_staged_upload(
                    &version_dir(&base),
                    Path::new(""),
                    Path::new(""),
                    staging.path(),
                    &entries,
                    backup,
                    &plan,
                );
            }
            "after-revision" | "after-plan-removal" => {
                let backup = apply_staged_upload(
                    &version_dir(&base),
                    Path::new(""),
                    Path::new(""),
                    staging.path(),
                    &entries,
                    backup,
                    &plan,
                )
                .unwrap();
                if mode == "after-revision" {
                    UPLOAD_CRASH_AFTER_REVISION.with(|crash| crash.set(true));
                } else {
                    UPLOAD_CRASH_AFTER_PLAN_REMOVAL.with(|crash| crash.set(true));
                }
                let _ = complete_staged_upload(backup, &base, &plan);
            }
            _ => panic!("unknown crash mode {mode}"),
        }
        panic!("the crash point did not fire");
    }

    #[test]
    fn a_crash_mid_upload_is_undone_by_the_next_start() {
        use std::os::unix::process::ExitStatusExt;
        fn run_child(
            parent: &Path,
            mode: &str,
            no_link: bool,
            sub: bool,
        ) -> std::process::ExitStatus {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg("admin_api::upload_rollback_tests::crash_child")
                .arg("--nocapture")
                .env("EDGER_UPLOAD_CRASH_DIR", parent)
                .env("EDGER_UPLOAD_CRASH_MODE", mode);
            if no_link {
                command.env("EDGER_UPLOAD_CRASH_NO_LINK", "1");
            }
            if sub {
                command.env("EDGER_UPLOAD_CRASH_SUB", "1");
            }
            command.status().unwrap()
        }
        fn no_leftovers(parent: &Path) {
            let left: Vec<_> = fs::read_dir(parent)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with(".edger-upload-"))
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }
        fn expect_old(parent: &Path) {
            let base = parent.join("app");
            assert_eq!(fs::read(base.join("over.txt")).unwrap(), b"before");
            assert_eq!(
                fs::read(base.join("manifest.yaml")).unwrap(),
                b"old manifest"
            );
            assert!(!base.join("new").exists());
            assert!(!base.join("z.txt").exists());
            no_leftovers(parent);
        }
        fn expect_new(parent: &Path) {
            let base = parent.join("app");
            assert_eq!(fs::read(base.join("over.txt")).unwrap(), b"after");
            assert_eq!(
                fs::read(base.join("manifest.yaml")).unwrap(),
                b"new manifest"
            );
            assert_eq!(fs::read(base.join("new/inner.txt")).unwrap(), b"inner");
            assert_eq!(fs::read(base.join("z.txt")).unwrap(), b"z");
            no_leftovers(parent);
        }
        for no_link in [false, true] {
            for crash in [0usize, 1, 2, 3, 4] {
                let parent = tempfile::tempdir().unwrap();
                let mode = format!("step:{crash}");
                let status = run_child(parent.path(), &mode, no_link, false);
                assert_eq!(status.signal(), Some(6), "mode {mode}");
                clean_interrupted_uploads(&[parent.path().to_path_buf()]);
                expect_old(parent.path());
            }
        }
        for mode in ["copy", "publish", "rollback"] {
            let parent = tempfile::tempdir().unwrap();
            let status = run_child(parent.path(), mode, false, false);
            assert_eq!(status.signal(), Some(6), "mode {mode}");
            clean_interrupted_uploads(&[parent.path().to_path_buf()]);
            expect_old(parent.path());
            if mode == "copy" {
                assert_eq!(
                    fs::read(parent.path().join("app/big.txt")).unwrap(),
                    vec![b'x'; 200 * 1024],
                    "mode copy: the whole old file, not a half copy"
                );
            }
        }
        for mode in ["after-revision", "after-plan-removal"] {
            let parent = tempfile::tempdir().unwrap();
            let status = run_child(parent.path(), mode, false, false);
            assert_eq!(status.signal(), Some(6), "mode {mode}");
            clean_interrupted_uploads(&[parent.path().to_path_buf()]);
            expect_new(parent.path());
        }
        let parent = tempfile::tempdir().unwrap();
        let status = run_child(parent.path(), "step:1", false, true);
        assert_eq!(status.signal(), Some(6), "sub step");
        clean_interrupted_uploads(&[parent.path().to_path_buf()]);
        assert!(!parent.path().join("app/sub/inner").exists());
        no_leftovers(parent.path());
    }

    // EDG-196: the names differ only in case, so on a volume that ignores it
    // the upload creates one directory where the plan has two. The process dies
    // before the revision, and the next start gives the whole old version back.
    // To run it on such a volume: `TMPDIR` in a directory with `chattr +F`, on
    // a tmpfs mounted with `casefold`.
    #[test]
    fn folders_that_differ_in_case_do_not_lose_the_copies() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().join("app");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join(".edger-revision"), "rev-before\n").unwrap();
        let staging = upload_staging_dir(parent.path()).unwrap();
        for name in ["y.txt", "z.txt"] {
            fs::write(base.join(name), format!("old {name}")).unwrap();
            fs::write(staging.path().join(name), "new").unwrap();
        }
        for name in ["Foo/a.txt", "foo/b.txt"] {
            let path = staging.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "new").unwrap();
        }
        let entries = ["Foo/a.txt", "foo/b.txt", "y.txt", "z.txt"].map(file);
        let (open, root) = (version_dir(&base), Path::new(""));
        let plan =
            super::build_upload_plan(&base, &open, root, root, staging.path(), &entries).unwrap();
        let backup = super::upload_backup_dir(parent.path()).unwrap();
        let backup =
            apply_staged_upload(&open, root, root, staging.path(), &entries, backup, &plan)
                .unwrap();
        assert_eq!(fs::read(base.join("z.txt")).unwrap(), b"new");
        let _ = (backup.keep(), staging.keep());

        clean_interrupted_uploads(&[parent.path().to_path_buf()]);
        for name in ["y.txt", "z.txt"] {
            let now = fs::read_to_string(base.join(name)).unwrap();
            assert_eq!(now, format!("old {name}"));
        }
        assert!(!base.join("Foo").exists() && !base.join("foo").exists());
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    // EDG-195 (D3): a bump that fails with the revision still at the
    // one before undoes the steps, then answers the error.
    /// The files are in and their revision cannot be written: the answer is an
    /// error, so the old files are back. With a revision that cannot be read,
    /// nobody knows which files are the right ones, and the plan stays.
    #[test]
    fn a_failed_revision_bump_undoes_the_upload() {
        use crate::version_dir::{testing::at, Point};
        for unreadable in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().join("app");
            fs::create_dir_all(&base).unwrap();
            fs::write(base.join("over.txt"), b"before").unwrap();
            fs::write(base.join(".edger-revision"), "rev-before\n").unwrap();
            let staging = upload_staging_dir(parent.path()).unwrap();
            fs::write(staging.path().join("over.txt"), b"after").unwrap();
            fs::write(staging.path().join("new.txt"), b"new").unwrap();
            let entries = [file("over.txt"), file("new.txt")];
            let open = version_dir(&base);
            let root = Path::new("");
            let plan = super::build_upload_plan(&base, &open, root, root, staging.path(), &entries)
                .unwrap();
            assert_eq!(plan.before.as_deref(), Some("rev-before"));
            let backup = super::upload_backup_dir(parent.path()).unwrap();
            let old = backup.path().to_path_buf();
            let backup =
                apply_staged_upload(&open, root, root, staging.path(), &entries, backup, &plan)
                    .unwrap();
            assert_eq!(fs::read(base.join("over.txt")).unwrap(), b"after");
            let within = base.clone();
            at(Point::MarkerStaged, move || {
                for entry in fs::read_dir(&within).unwrap() {
                    let path = entry.unwrap().path();
                    if path.extension().is_some_and(|it| it == "tmp") {
                        fs::remove_file(path).unwrap();
                    }
                }
                if unreadable {
                    fs::write(within.join(".edger-revision"), [0xff, 0xfe]).unwrap();
                }
            });
            let error = complete_staged_upload(backup, &base, &plan).expect_err("bump must fail");
            assert!(error.message.contains("revision"), "{error:?}");
            let over = fs::read(base.join("over.txt")).unwrap();
            assert_eq!(over, if unreadable { &b"after"[..] } else { b"before" });
            assert_eq!(base.join("new.txt").exists(), unreadable);
            assert_eq!(old.join("plan").exists(), unreadable);
        }
    }
}

#[cfg(test)]
mod version_retention_tests {
    use super::*;
    use crate::manifest_index_stub::ManifestIndex;

    struct StubFactory;

    impl edger_worker::IsolateFactory for StubFactory {
        fn create_isolate(&self, _worker: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
            Box::new(edger_isolation::MockIsolate::new())
        }
    }

    fn state(root: &std::path::Path, versions: &[&str]) -> OrchestratorState {
        for version in versions {
            let dir = root.join(format!("hello@{version}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("manifest.yaml"),
                format!("name: hello\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n"),
            )
            .unwrap();
            std::fs::write(
                dir.join("index.ts"),
                "Deno.serve(() => new Response('ok'));",
            )
            .unwrap();
        }
        let pool = edger_worker::WorkerPool::with_factory(
            edger_worker::PoolConfig::default(),
            std::sync::Arc::new(StubFactory),
        );
        let server = crate::ServerState::new_unready();
        server.mark_ready(pool.clone());
        OrchestratorState {
            server,
            pool,
            index: crate::load_manifests_from_dirs(&[root.to_path_buf()]).unwrap(),
            auth: crate::ControlAuth::with_static_key("test-root"),
        }
    }

    /// The route handler itself: it takes the state by value, so the
    /// per-instance hook of the index reaches the retention pass.
    async fn promote(state: OrchestratorState, version: &str) -> serde_json::Value {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-root".parse().unwrap());
        let response = promote_worker(
            State(state),
            headers,
            Path("hello".into()),
            Query(WorkerVersionQuery {
                version: Some(version.into()),
            }),
            // Direct call, outside the router: no MCP self-dispatch marker.
            crate::deployments::ViaMarker(false),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn enabled(index: &ManifestIndex) -> Vec<String> {
        let mut versions: Vec<String> = index
            .worker_refs()
            .into_iter()
            .filter(|worker| worker.config.enabled)
            .map(|worker| worker.version)
            .collect();
        versions.sort();
        versions
    }

    fn reload(root: &std::path::Path) -> ManifestIndex {
        crate::load_manifests_from_dirs(&[root.to_path_buf()]).unwrap()
    }

    const VERSIONS: [&str; 4] = ["1.0.0", "2.0.0", "3.0.0", "4.0.0"];

    // [E5] Promote 3.0.0 (previous 4.0.0) and, before its retention holds the
    // slots, a full promote of 1.0.0 lands: 1.0.0 is exactly a version the
    // first operation would turn off.
    #[tokio::test]
    async fn a_promote_that_wins_before_the_slots_keeps_its_default() {
        let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), &VERSIONS);
        let index = state.index.clone();
        state
            .index
            .set_retirement_before_claim_for_test(Box::new(|index: &ManifestIndex| {
                persist_default_version(index, "hello", "1.0.0").unwrap();
            }));
        let json = promote(state, "3.0.0").await;
        assert_eq!(json["retired"], json!([]));
        assert!(json.get("retireError").is_none(), "{json}");
        assert_eq!(enabled(&index), VERSIONS);
        assert_eq!(index.default_version("hello").as_deref(), Some("1.0.0"));
        let reloaded = reload(root.path());
        assert_eq!(reloaded.default_version("hello").as_deref(), Some("1.0.0"));
        assert_eq!(enabled(&reloaded), VERSIONS);
    }

    // [E5] [E6] The default moves after the markers were written, by a path
    // that took no slot (a new version indexed meanwhile, a rescan): the
    // re-plan under the write lock refuses and the markers go back.
    #[tokio::test]
    async fn a_default_that_moves_after_the_markers_rolls_them_back() {
        let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), &VERSIONS);
        let index = state.index.clone();
        let marker = root.path().join("hello@1.0.0/.edger-enabled");
        let probe = marker.clone();
        state
            .index
            .set_persist_worker_enabled_before_apply_for_test(Some(Box::new(
                move |index: &ManifestIndex| {
                    assert!(probe.exists(), "the markers are on disk at this point");
                    index.promote_worker("hello", "1.0.0").unwrap();
                },
            )));
        let json = promote(state, "3.0.0").await;
        assert_eq!(json["retired"], json!([]));
        assert_eq!(json["retireError"], "DEPLOY_IN_PROGRESS");
        assert_eq!(enabled(&index), VERSIONS);
        assert!(!marker.exists());
        assert!(!root.path().join("hello@2.0.0/.edger-enabled").exists());
    }

    // [shared] Another operation holds the slot of ONE version, not even one
    // that would be turned off: the retention gives up whole and says so.
    #[tokio::test]
    async fn a_busy_version_fails_the_retention_and_not_the_promote() {
        let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        for busy in ["1.0.0", "4.0.0"] {
            let root = tempfile::tempdir().unwrap();
            let state = state(root.path(), &VERSIONS);
            let index = state.index.clone();
            let slot =
                crate::deploy::claim_worker_mutation_slot(root.path(), "hello", busy).unwrap();
            let json = promote(state, "3.0.0").await;
            drop(slot);
            assert_eq!(json["status"], "promoted");
            assert_eq!(json["retired"], json!([]));
            assert_eq!(json["retireError"], "DEPLOY_IN_PROGRESS", "{busy}");
            assert_eq!(enabled(&index), VERSIONS);
            assert_eq!(index.default_version("hello").as_deref(), Some("3.0.0"));
        }
    }

    // [E5] The slots of every version are held while the markers and memory
    // move, and none of them survives the pass. An operation that is not the
    // default disputes no slot at all.
    #[tokio::test]
    async fn every_slot_is_held_during_the_pass_and_released_after_it() {
        let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let state = state(root.path(), &VERSIONS);
        let index = state.index.clone();
        let base = root.path().to_path_buf();
        state
            .index
            .set_persist_worker_enabled_before_apply_for_test(Some(Box::new(
                move |_: &ManifestIndex| {
                    for version in VERSIONS {
                        let error =
                            crate::deploy::claim_worker_mutation_slot(&base, "hello", version)
                                .unwrap_err();
                        assert_eq!(error.code, "DEPLOY_IN_PROGRESS", "{version}");
                    }
                },
            )));
        let json = promote(state, "3.0.0").await;
        assert_eq!(json["retired"], json!(["1.0.0", "2.0.0"]));
        let slots: Vec<_> = VERSIONS
            .iter()
            .map(|version| {
                crate::deploy::claim_worker_mutation_slot(root.path(), "hello", version).unwrap()
            })
            .collect();
        let retired = persist_version_retirement(&index, "hello", "4.0.0", Some("3.0.0")).unwrap();
        assert!(retired.is_empty());
        drop(slots);
    }
}
