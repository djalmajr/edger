//! Request pipeline — route resolution and pool dispatch.

use std::collections::HashSet;
use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{MatchedPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::{Json, Router};
use edger_core::{
    effective_max_body_size_bytes_usize, ApiKeyPrincipal, CoreError, ExecutionKind, LogPathMode,
    SerializedRequest, SerializedResponse, WorkerRef, WorkerResponse, INTERNAL_REQUEST_HEADER,
};
use edger_isolation::is_fullstack_host_route;
use edger_isolation::workerd::{
    WORKERD_DATA_BUSY, WORKERD_DATA_OTHER_VERSION, WORKERD_IO, WORKERD_MIGRATION_FAILED,
};
use edger_worker::{CompletedResponse, Visit, WorkerError, WorkerPool};
use serde_json::json;
use tower_http::compression::predicate::Predicate;
use tower_http::trace::TraceLayer;

use crate::admin_api;
use crate::apps_origin::HostSurface;
use crate::auth::ControlAuth;
use crate::compression::{
    compression_layer_with_config, compression_request_scope, count_compression_input,
    mark_app_response, mark_worker_without_encoding, weaken_worker_etag,
};
use crate::isolated_origin::FileRequest;
use crate::js_engine::JsEngine;
use crate::leadership::LeadershipRole;
use crate::manifest_index_stub::{admitted_on_public_origin, is_core_app, ManifestIndex};
use crate::metrics::{
    cron_metrics_prometheus, metrics_stats_response, pool_metrics_prometheus,
    tenant_routing_metrics_prometheus,
};
use crate::observability::{OperationalEventInput, OperationalEventLevel, OperationalEventSource};
use crate::operational_log::log_operational_error;
use crate::request_host::settle_host;
use crate::router::{
    absent_app, name_absence, resolve_host_route_with_internal, resolve_route_with_internal,
    resolve_route_with_internal_excluding, ReservedPath, ResolvedRoute,
};
use crate::routing_policy::{
    cohort_for_cookie_header, cohort_set_cookie, RoutingPolicy, TenantAccess,
};
use crate::server::{
    request_id_from_headers, request_id_middleware, request_metrics_middleware, ServerState,
};
use crate::sse_broker::{SseScope, SseSubscribeError, SseSubscription};
use crate::sse_directive::{
    is_sse_header_name, parse_publish, parse_subscribe, strip_sse_headers,
    SSE_SUBSCRIBE_MAX_BODY_BYTES,
};
use crate::websocket::{Opening, WEBSOCKET_CAPACITY};
use crate::wire::{axum_to_serialized_with_limit, serialized_to_axum};

/// Shared orchestrator state for health probes and worker dispatch.
#[derive(Clone)]
pub struct OrchestratorState {
    pub server: ServerState,
    pub pool: WorkerPool,
    pub index: ManifestIndex,

    pub auth: ControlAuth,
}

pub(crate) const ADMIN_WORKER_VERSION_HEADER: &str = "x-edger-worker-version";
pub(crate) const ADMIN_CONTROL_AUTH_HEADER: &str = "x-edger-control-authorization";

/// Build the full axum application (health + readiness + pipeline fallback).
pub fn build_pipeline(state: OrchestratorState) -> Router {
    let index = state.index.clone();
    state.pool.set_enabled_predicate(move |worker| {
        index.is_worker_enabled(&worker.name, &worker.version)
    });
    let metrics_state = state.server.clone();
    // What takes a credential of the control plane. (EDG-63) The limit of a key
    // is outside these routes, and not in `admin_api::router`, which MCP calls
    // again for each tool.
    let control = Router::new()
        .route("/metrics", get(metrics_handler))
        .route("/metrics/stats", get(metrics_stats_handler))
        // MCP por HTTP: o corpo carrega zipBase64 de deploy (64 MiB de ZIP
        // viram ~86 MiB de base64 + envelope JSON).
        .route(
            "/api/mcp",
            axum::routing::post(crate::mcp_http::handle)
                .layer(axum::extract::DefaultBodyLimit::max(96 * 1024 * 1024)),
        )
        .merge(admin_api::router(state.clone()))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::key_rate_limit::limit_key_use,
        ));
    let inner = Router::new()
        .route("/", get(root_redirect))
        .route("/health", get(health_handler))
        .route("/healthz", get(health_handler))
        .route("/livez", get(live_handler))
        .route("/ready", get(ready_handler))
        .route("/readyz", get(ready_handler))
        .merge(control)
        .fallback(any(pipeline_handler))
        // Domínio com dono é inteiro do app (D6): aplicada depois do fallback
        // para que, num Host com dono, toda a requisição vá para o worker
        // dono antes das rotas fixas do control plane. As layers de métricas,
        // request-id e tracing continuam envolvendo a requisição.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            host_middleware,
        ));
    // EDG-2/EDG-3/EDG-6: the compression stack is mounted only while
    // `EDGER_COMPRESSION` is on — `off` means no layer at all: no
    // `content-encoding`, no 406, no `Vary` added by the layer. The stack
    // wraps the owned-host dispatch (covering the fallback and owned
    // domains) and sits inside `request_metrics_middleware`. Outermost →
    // innermost: the scope middleware (406 scoped to apps + byte
    // accounting), the ETag middleware (immediately outside the compression
    // layer, as before — a strict no-op without it), the compression layer
    // at the configured quality/floor, and the pre-compression byte counter
    // inside the layer.
    let config = state.server.compression_config();
    let router = if config.enabled {
        inner
            .layer(axum::middleware::from_fn(count_compression_input))
            .layer(compression_layer_with_config(&config))
            .layer(axum::middleware::from_fn(weaken_worker_etag))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                compression_request_scope,
            ))
    } else {
        inner
    };
    // (EDG-218) The access count sits OUTSIDE the compression stack: the
    // bytes it records are the bytes of the answer as they leave. The module
    // off means the middleware passes the request through untouched.
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        crate::access_stats::count_access_visits,
    ));
    // RFC 9110 §15.4.5: a 304 carries no representation data. Mounted as the
    // OUTERMOST layer — outside every other middleware, where the axum
    // `RouteFuture` post-processing (`set_content_length`) has already run —
    // it strips any `content-length` from a 304 (GET or HEAD, apps and
    // control plane) and leaves the body unknown-sized so no later stamp can
    // re-record an exact-0 size. Unconditional: not a compression feature.
    router
        .layer(axum::middleware::from_fn_with_state(
            metrics_state,
            request_metrics_middleware,
        ))
        .layer(axum::middleware::from_fn(request_id_middleware))
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(
            crate::compression::strip_304_content_length,
        ))
        .with_state(state)
}

/// The runtime's own control panel is the front door: `/` redirects to the
/// cPanel worker at its canonical mount (`/cpanel/`). Keeping it a plain 302
/// (instead of serving the SPA at `/`) means the cPanel has one canonical URL
/// with a stable base path — swappable/client-routed frontends stay correct —
/// while app workers keep the bare `/<worker>` namespace and unknown paths 404.
/// The Location is RELATIVE on purpose: the browser resolves it against the
/// PUBLIC URL, so behind a stripping proxy `/apps/` becomes `/apps/cpanel/`
/// instead of escaping the prefix (an absolute `/cpanel/` landed on whatever
/// owned that path on the shared host).
async fn root_redirect() -> impl IntoResponse {
    axum::response::Redirect::temporary("cpanel/")
}

async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn live_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "live" })))
}

async fn ready_handler(State(state): State<OrchestratorState>) -> impl IntoResponse {
    if state.server.is_ready() {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready" })),
        )
    }
}

// D7: /metrics e /metrics/stats expõem nome e versão de cada app instalado,
// então exigem credencial com observability:read (ou a root). No modo
// aberto (sem root key) o `authenticate` já devolve a root e nada muda.
async fn metrics_handler(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response<Body> {
    if let Err(err) = admin_api::authenticate(&state, &headers)
        .await
        .and_then(|principal| admin_api::require_permission(&principal, "observability:read"))
    {
        return admin_api::admin_error(admin_api::map_error_status(&err), &err, &headers);
    }
    let mut body = pool_metrics_prometheus(&state.pool.get_metrics());
    body.push_str(&crate::metrics::leadership_metrics_prometheus(
        &state.server.leadership(),
    ));
    body.push_str(&state.server.spare_metrics_prometheus());
    body.push_str(&crate::metrics::log_metrics_prometheus());
    body.push_str(&crate::metrics::saved_output_metrics_prometheus(
        &state.server.operational_events(),
    ));
    body.push_str(&cron_metrics_prometheus(&state.server.cron_metrics()));
    body.push_str(&crate::metrics::http_metrics_prometheus(
        &state.server.http_metrics(),
    ));
    body.push_str(&crate::metrics::compression_metrics_prometheus(
        &state.server.compression_metrics(),
    ));
    body.push_str(&tenant_routing_metrics_prometheus(
        &state.server.tenant_routing_metrics(),
    ));
    if let Some(keys) = state.auth.key_service() {
        body.push_str(&keys.rate_limiter().metrics_prometheus());
    }
    if let Some(stats) = state.server.stream_detach_stats() {
        body.push_str(&crate::metrics::stream_detach_metrics_prometheus(&stats));
    }
    if let Some(egress) = state.server.egress_metrics_prometheus() {
        body.push_str(&egress);
    }
    if let Some(data) = state.server.data_metrics_prometheus() {
        body.push_str(&data);
    }
    if let Some(sse) = state.server.sse_metrics_prometheus() {
        body.push_str(&sse);
    }
    if let Some(forwarded) = state.server.forward_metrics_prometheus() {
        body.push_str(&forwarded);
    }
    body.push_str(&crate::metrics::websocket_metrics_prometheus(
        &state.server.web_sockets().counts(),
    ));
    if let Some(access) = state.server.access_stats() {
        body.push_str(&access.metrics_prometheus());
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

async fn metrics_stats_handler(
    State(state): State<OrchestratorState>,
    headers: HeaderMap,
) -> Response<Body> {
    if let Err(err) = admin_api::authenticate(&state, &headers)
        .await
        .and_then(|principal| admin_api::require_permission(&principal, "observability:read"))
    {
        return admin_api::admin_error(admin_api::map_error_status(&err), &err, &headers);
    }
    (
        StatusCode::OK,
        Json(metrics_stats_response(
            &state.pool.get_metrics(),
            &state.pool.worker_stats(),
        )),
    )
        .into_response()
}

/// A autoridade da requisição para fins de roteamento (D20), já lida e aceita
/// por `settle_host`, que também traz para o `Host` a do `:authority` do HTTP/2
/// e a da forma absoluta do URI.
fn request_authority(req: &Request<Body>) -> Option<String> {
    req.headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// What the host of a request decides before any route. (EDG-118) A host that
/// cannot be read is refused. Num Host com dono, o domínio é inteiro do app
/// (D6): a requisição vai direto para o pipeline do worker dono, sem passar
/// pelas rotas fixas do control plane. Hosts sem dono seguem o app normal (rotas
/// fixas + fallback), menos o endereço dos apps (EDG-118), que não tem control
/// plane.
async fn host_middleware(
    State(state): State<OrchestratorState>,
    mut req: Request<Body>,
    next: axum::middleware::Next,
) -> Response<Body> {
    if let Err(refused) = settle_host(&mut req) {
        state.server.invalid_hosts().record(&refused);
        return json_error(
            StatusCode::BAD_REQUEST,
            "INVALID_HOST",
            "the Host of the request is repeated or is not a host name or an IP address with an optional port",
        );
    }
    let host = request_authority(&req);
    let surface = state.index.host_surface(host.as_deref());
    if surface == HostSurface::Console && crate::service_worker::asks_for_removal(&req) {
        return crate::service_worker::removal_script();
    }
    if !surface.serves_control_plane()
        || host
            .as_deref()
            .is_some_and(|host| state.index.host_owner(host).is_some())
    {
        pipeline_handler(State(state), req).await
    } else {
        next.run(req).await
    }
}

/// Every response this handler produces — worker responses and pipeline
/// errors alike — is marked with the `AppResponse` extension: it is the only
/// data the EDG-2 compression predicate uses to decide a response belongs to
/// an app and may be compressed.
async fn pipeline_handler(
    State(state): State<OrchestratorState>,
    req: Request<Body>,
) -> Response<Body> {
    let request_id =
        request_id_from_headers(req.headers()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    match handle_request(&state, req, request_id.clone()).await {
        Ok(mut res) => {
            mark_app_response(&mut res);
            // The worker produced this body WITHOUT a content-encoding:
            // record it, so the ETag-weakening middleware knows a later
            // compression transforms the representation and must downgrade
            // a strong ETag. Responses already carrying a content-encoding
            // keep their validator intact.
            if !res.headers().contains_key(header::CONTENT_ENCODING) {
                mark_worker_without_encoding(&mut res);
            }
            res
        }
        Err(err) => {
            let status = map_error_status(&err);
            log_operational_error("pipeline", Some(&request_id), status, &err);
            let mut res = error_response(status, &err);
            mark_app_response(&mut res);
            res
        }
    }
}

/// One request from its arrival to the delivery to a process (EDG-121). When
/// the pool answers `Recycled`, no process received the request: it is built
/// again as it arrived and goes through the whole resolution, so it gets what a
/// request that arrives now would get.
struct PendingRequest {
    head: axum::http::request::Parts,
    visit: Visit,
    /// Start of the first dispatch: the telemetry counts the whole wait.
    started: Option<std::time::Instant>,
    /// App whose rate limit already counted this request.
    rate_counted: Option<String>,
    /// The retry of `fetch_with_retry` happens once per request.
    transport_retried: bool,
    /// (EDG-153) The last version that could not open the data of its app.
    refused_version: Option<String>,
    /// (EDG-234) This request already went to the leader once.
    forwarded: bool,
}

impl PendingRequest {
    /// Call it before resolving the app (see `WorkerPool::visit`).
    fn new(state: &OrchestratorState, req: Request<Body>) -> (Self, Body) {
        let (head, body) = req.into_parts();
        let pending = Self {
            head,
            visit: state.pool.visit(),
            started: None,
            rate_counted: None,
            transport_retried: false,
            refused_version: None,
            forwarded: false,
        };
        (pending, body)
    }

    fn request(&self, body: Body) -> Request<Body> {
        Request::from_parts(self.head.clone(), body)
    }
}

enum DispatchError {
    /// Nothing received the request, and this is its body: resolve it again.
    Recycled(bytes::Bytes),
    Core(CoreError),
}

impl From<CoreError> for DispatchError {
    fn from(err: CoreError) -> Self {
        Self::Core(err)
    }
}

async fn handle_request(
    state: &OrchestratorState,
    req: Request<Body>,
    request_id: String,
) -> Result<Response<Body>, CoreError> {
    let (mut pending, mut body) = PendingRequest::new(state, req);
    loop {
        let req = pending.request(body);
        match route_request(state, req, request_id.clone(), &mut pending).await {
            Ok(response) => return Ok(response),
            Err(DispatchError::Core(err)) => return Err(err),
            Err(DispatchError::Recycled(bytes)) => body = Body::from(bytes),
        }
    }
}

async fn route_request(
    state: &OrchestratorState,
    req: Request<Body>,
    request_id: String,
    pending: &mut PendingRequest,
) -> Result<Response<Body>, DispatchError> {
    let path = req.uri().path().to_string();
    tracing::debug!(request_id = %request_id, path = %path, method = %req.method(), "http request pipeline");
    let host = request_authority(&req);
    let surface = state.index.host_surface(host.as_deref());
    // (EDG-118) A path that the router matched is of the control plane, one
    // added later too. Only `/` is also of the apps.
    if !surface.serves_control_plane()
        && path != "/"
        && req.extensions().get::<MatchedPath>().is_some()
    {
        return Err(absent_app(&path).into());
    }
    let allow_internal = if header_is_true(req.headers(), INTERNAL_REQUEST_HEADER) {
        state
            .auth
            .authenticate_headers(req.headers())
            .await?
            .is_some_and(|principal| principal.is_root)
    } else {
        false
    };
    if let Some(route) =
        resolve_host_route_with_internal(&path, host.as_deref(), &state.index, allow_internal)?
            .filter(|_| surface.serves_control_plane())
    {
        return dispatch_resolved_route(
            state,
            req,
            request_id,
            &path,
            route,
            allow_internal,
            host.as_deref(),
            surface,
            pending,
        )
        .await;
    }

    let route = resolve_route_with_internal(&path, None, &state.index, allow_internal, surface)?;

    dispatch_resolved_route(
        state,
        req,
        request_id,
        &path,
        route,
        allow_internal,
        None,
        surface,
        pending,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_resolved_route(
    state: &OrchestratorState,
    req: Request<Body>,
    request_id: String,
    path: &str,
    route: ResolvedRoute,
    allow_internal: bool,
    route_host: Option<&str>,
    surface: HostSurface,
    pending: &mut PendingRequest,
) -> Result<Response<Body>, DispatchError> {
    // Data plane is OPEN (Epic 17): the edger does not authenticate worker
    // requests. The worker receives the raw request (Authorization intact)
    // and owns its own auth. Only the control plane (`/api/admin/*`) is
    // gated.
    //
    // EDG-31 (emenda 3): equivalence by construction. When a plugin alias
    // refuses the request on this origin, the SAME original path is
    // re-resolved through the router EXCLUDING the refused base, and the
    // new route takes this same flow — weighted selection, route guard and
    // tenant gate included. The answer is exactly what the router would
    // answer without that base: the next matching base, the nominal route,
    // the homepage or its absence, the router's own errors. Each loop
    // iteration excludes one more base and the plugin bases are finite, so
    // it terminates. `req` is moved only into the final `dispatch_worker`,
    // after every re-resolution: the body is never consumed before a new
    // attempt. `route_host` is consumed on the first iteration: a refusal
    // only happens on an owner-less public origin, so a re-resolved route
    // never carries the vhost marker.
    let mut excluded_bases: HashSet<String> = HashSet::new();
    let mut route_host = route_host;
    let mut route = route;
    loop {
        match route {
            ResolvedRoute::Reserved { kind } => return Ok(handle_reserved(kind)?),
            ResolvedRoute::PluginBase {
                plugin,
                worker,
                remainder,
            } => {
                let base = plugin.base.clone();
                let input = CohortInput {
                    version_pinned: false,
                    required_host: None,
                    required_plugin_base: Some(base.clone()),
                    authority: request_authority(&req),
                    cookie_header: cookie_header_from(&req),
                };
                let prepared = prepare_worker(state, worker, allow_internal, input).await;
                match prepared {
                    Err(PrepareWorkerError::AliasRefusal) => {
                        // The alias did not admit the request on this
                        // origin: resolve the same original path again,
                        // excluding the refused base, and let the new route
                        // take the normal flow.
                        excluded_bases.insert(base);
                        route = resolve_route_with_internal_excluding(
                            path,
                            None,
                            &state.index,
                            allow_internal,
                            &excluded_bases,
                            surface,
                        )?;
                        continue;
                    }
                    Err(PrepareWorkerError::Core(err)) => return Err(err.into()),
                    Ok((worker, trusted_tenant, cohort_cookie)) => {
                        let kind_hint = worker.kind.clone();
                        return dispatch_worker(
                            state,
                            req,
                            DispatchParams {
                                request_id,
                                worker,
                                rewritten_path: normalize_rewritten_path(&remainder),
                                kind_hint: Some(kind_hint),
                                principal: None,
                                base_path: Some(base),
                                trusted_tenant,
                                cohort_cookie,
                                owned_host: None,
                                allow_sse: true,
                                allow_internal,
                            },
                            pending,
                        )
                        .await;
                    }
                }
            }
            // (EDG-220) The app with `base: /` answers the path as it
            // arrived. Its refusal of this origin is the error of its
            // absence, which the route carries (EDG-31 F2).
            ResolvedRoute::HomepageFallback {
                worker,
                rewritten_path,
                absence,
            } => {
                let input = CohortInput {
                    version_pinned: false,
                    required_host: None,
                    required_plugin_base: None,
                    authority: request_authority(&req),
                    cookie_header: cookie_header_from(&req),
                };
                let prepared = prepare_worker(state, worker.clone(), allow_internal, input)
                    .await
                    .map_err(|err| match err {
                        // EDG-31 (F2): the homepage keeps answering exactly
                        // what an unconfigured homepage would answer.
                        PrepareWorkerError::AliasRefusal => *absence,
                        PrepareWorkerError::Core(err) => err,
                    })?;
                let (worker, trusted_tenant, cohort_cookie) = prepared;
                return dispatch_worker(
                    state,
                    req,
                    DispatchParams {
                        request_id,
                        worker,
                        rewritten_path,
                        kind_hint: None,
                        principal: None,
                        base_path: None,
                        trusted_tenant,
                        cohort_cookie,
                        owned_host: None,
                        allow_sse: true,
                        allow_internal,
                    },
                    pending,
                )
                .await;
            }
            ResolvedRoute::Worker {
                worker,
                rewritten_path,
                kind_hint,
                version_pinned,
            } => {
                let owned_host = route_host.take().map(str::to_string);
                let input = CohortInput {
                    version_pinned,
                    required_host: owned_host.clone(),
                    required_plugin_base: None,
                    authority: request_authority(&req),
                    cookie_header: cookie_header_from(&req),
                };
                let prepared =
                    match prepare_worker(state, worker.clone(), allow_internal, input).await {
                        Ok(prepared) => prepared,
                        Err(PrepareWorkerError::AliasRefusal) => {
                            // EDG-31 (F2): the nominal route keeps answering
                            // exactly what an unknown worker of the requested
                            // name would answer. (EDG-220) When an app of the
                            // root answers this origin, the refusal follows the
                            // absence there: the router decides, and the refusal
                            // dispatches, so it is not a `map_err`.
                            route = name_absence(
                                &state.index,
                                surface,
                                allow_internal,
                                path,
                                &worker.name,
                                route_absence_error(&worker.name),
                            )?;
                            continue;
                        }
                        Err(PrepareWorkerError::Core(err)) => return Err(err.into()),
                    };
                let (worker, trusted_tenant, cohort_cookie) = prepared;
                return dispatch_worker(
                    state,
                    req,
                    DispatchParams {
                        request_id,
                        worker,
                        rewritten_path,
                        kind_hint: Some(kind_hint),
                        principal: None,
                        base_path: None,
                        trusted_tenant,
                        cohort_cookie,
                        // Vhost dispatch (D6): the request arrived on the
                        // worker's own host, so the wire URI carries the
                        // real origin (EDG-33).
                        owned_host,
                        allow_sse: true,
                        allow_internal,
                    },
                    pending,
                )
                .await;
            }
        }
    }
}

struct CohortInput {
    version_pinned: bool,
    required_host: Option<String>,
    required_plugin_base: Option<String>,
    authority: Option<String>,
    cookie_header: Option<String>,
}

/// EDG-31 (F2): the error the ABSENCE of a name route would answer on this
/// origin — a hidden app's refusal must not reveal more than the absence
/// does (the app's real name, or a 503 where the absence answers 404):
/// `worker not found: <requested name>` (the resolved worker's name is
/// exactly the requested name on that route). (EDG-220) With an app of the
/// root the refusal does not stop here: the pipeline hands the route to
/// `name_absence`, which carries this same error with the fallback, so a
/// root app that this origin does not admit answers exactly what its
/// absence answers. The homepage fallback carries its own absence (the
/// unconfigured-homepage error, EDG-31 F2) from the router.
///
/// A plugin base never imitates the absence (EDG-31, emenda 3): its
/// refusal is the typed `PrepareWorkerError::AliasRefusal`, and the
/// pipeline re-resolves the ORIGINAL path through the router excluding the
/// base — the answer is whatever the router itself answers without that
/// base (the next matching base, the nominal route, the homepage or its
/// absence, the `HOMEPAGE` signal handled by the router, `PARSE_ERROR`…).
fn route_absence_error(worker_name: &str) -> CoreError {
    CoreError::new("NOT_FOUND", format!("worker not found: {worker_name}"))
}

/// EDG-31 (emenda 3): `prepare_worker`'s error split. `AliasRefusal` is
/// the REFUSAL of a plugin alias — not a client-facing error: the
/// `PluginBase` arm of `dispatch_resolved_route` re-resolves the ORIGINAL
/// path through the router excluding the refused base and dispatches
/// whatever the router answers without it, through the same flow (weighted
/// selection, route guard and tenant gate of the new route). The `Worker`
/// and `Homepage` arms convert the refusal back into the absence-shaped
/// error they always answered (`route_absence_error`), so their responses
/// do not change. `Core` carries every other preparation error (tenant
/// gate, policy, version resolution…): unchanged and client-facing. Never
/// a `CoreError` with an internal code: the refusal signal cannot leak to
/// the client.
#[derive(Debug)]
enum PrepareWorkerError {
    /// The route guard refused the final version on this owner-less public
    /// origin (not admitted there), or the weighted selection failed on a
    /// hidden app — the two cases where the alias does not admit the
    /// request on the origin.
    AliasRefusal,
    /// Every other preparation error, unchanged and client-facing.
    Core(CoreError),
}

impl From<CoreError> for PrepareWorkerError {
    fn from(err: CoreError) -> Self {
        Self::Core(err)
    }
}

/// One `RoutingPolicy` snapshot feeds the weight split and the tenant gate.
/// A concurrent PUT cannot change the weights seen by this request. The
/// final version is decided and the EDG-27 route guard applied BEFORE the
/// tenant gate (EDG-29): an app that cannot be reached on this route
/// answers `NOT_FOUND` in the shape of an unknown worker even when the
/// tenant gate would fail, without calling identify, so the gate never
/// leaks the app's existence. EDG-31 extends the same rule to the
/// resolution failures that happen before the guard on this path: when the
/// app is hidden on the owner-less public origin (no version reachable by
/// a public name/pin route is admitted by the route guard there), a failed
/// weighted selection answers in the shape of an unknown worker instead of
/// `ROUTING_UNAVAILABLE` — on the worker's own host and for internal
/// requests the detailed error stays. EDG-31 (F2): on the nominal and
/// homepage routes the guard refusal and this normalized failure answer
/// the SAME response the absence of the route would answer
/// (`route_absence_error`). EDG-31 (emenda 3): both are surfaced as the
/// typed `PrepareWorkerError::AliasRefusal` — on a plugin base the pipeline
/// re-resolves the original path excluding the base and dispatches the
/// router's answer without it (equivalence by construction); the nominal
/// and homepage arms convert the refusal back into the absence error, so
/// their responses do not change. The selection depends only on the cohort
/// cookie, the policy snapshot, `required_host` and `required_plugin_base`
/// — never on the tenant — so the reorder keeps every visible behavior.
/// `edger_cohort` is never copied into `x-tenant-id`.
/// Cookie bytes are copied before any await so the request is not borrowed
/// across the tenant lookup.
async fn prepare_worker(
    state: &OrchestratorState,
    worker: WorkerRef,
    allow_internal: bool,
    input: CohortInput,
) -> Result<(WorkerRef, Option<String>, Option<String>), PrepareWorkerError> {
    let CohortInput {
        version_pinned,
        required_host,
        required_plugin_base,
        authority,
        cookie_header,
    } = input;
    let policy = if state.server.tenant_routing_enabled() || state.server.weighted_routing_enabled()
    {
        state.index.routing_policy(&worker.name)?
    } else {
        None
    };
    let (final_worker, cohort_cookie) =
        if version_pinned || allow_internal || !state.server.weighted_routing_enabled() {
            (worker, None)
        } else if policy
            .as_ref()
            .is_some_and(|policy| policy.traffic.is_some())
        {
            let policy = policy.as_ref().unwrap();
            let (cohort, minted) = cohort_for_cookie_header(cookie_header.as_deref());
            let selected = state
                .index
                .select_weighted_worker(
                    &worker.name,
                    &cohort,
                    policy,
                    required_host.as_deref(),
                    required_plugin_base.as_deref(),
                )
                .map_err(|err| {
                    // EDG-31: a seleção ponderada falha ANTES do guard de
                    // rota. Numa origem pública sem dono, a falha de uma app
                    // escondida (nenhuma versão alcançável por rota pública
                    // seria admitida pelo guard ali) é a recusa tipada do
                    // alias — o 503 `application not available` revelaria a
                    // existência do app. A recusa vira a resposta da queda
                    // (a base é excluída e o router resolve o caminho de
                    // novo) quando a rota é uma base de plugin (emenda 3),
                    // ou a resposta de ausência nas rotas por nome e
                    // homepage. Host próprio (`required_host`) e
                    // requisições internas mantêm o erro detalhado.
                    if !allow_internal
                        && required_host.is_none()
                        && state.index.hidden_on_public_origin(&worker.name)
                    {
                        PrepareWorkerError::AliasRefusal
                    } else {
                        PrepareWorkerError::Core(err)
                    }
                })?;
            match selected {
                Some(selected) => (selected, minted.then(|| cohort_set_cookie(&cohort))),
                None => (worker, None),
            }
        } else {
            (worker, None)
        };
    require_data_plane_route_allowed(&final_worker, allow_internal, required_host.is_some())?;
    // EDG-29: the tenant gate runs only on a version the route guard already
    // admitted, after the final version is decided. `tenant_for_worker`
    // depends on the logical app's policy snapshot, the visitor authority
    // and the flags — never on the selected version — so nothing about the
    // gate changes with this order; only the failure that surfaces first
    // does (a hidden app answers `NOT_FOUND`, not a tenant error).
    let trusted_tenant = tenant_for_worker(
        state,
        authority,
        &final_worker,
        allow_internal,
        policy.as_ref(),
    )
    .await?;
    Ok((final_worker, trusted_tenant, cohort_cookie))
}

/// EDG-27: the `hosts`/`nameRoute` rule is decided by the version that will
/// actually receive the dispatch — the weighted selection may have chosen
/// another version of the logical app, and a protected default must not
/// hide a chosen version that opted in (nor may an opted-in default
/// authorize a chosen version that did not). A version that declares
/// `hosts` and did not opt in with `nameRoute: true` does not answer a
/// public request that did not arrive on one of its own hosts: the nominal
/// route (`/<name>/…`, with or without an `@version` pin), the homepage
/// fallback and the plugin base on an owner-less Host all refuse the
/// request before any dispatch — no pool slot, no worker invocation, and
/// nothing counts in the worker's request metrics. A vhost dispatch (the
/// request arrived on the worker's own host, D6 — marked by
/// `via_owned_host`, the `required_host` of the resolved route) and
/// internal requests (`allow_internal`: authenticated control-plane invoke,
/// cron with root Bearer) keep being served; workers without `hosts` are
/// unaffected. The per-version rule is the shared `admitted_on_public_origin`
/// predicate (manifest index), which the EDG-31 resolution-error
/// normalization uses to decide whether the app is hidden on this origin.
/// EDG-31 (F2/emenda 3): the refusal is the typed
/// `PrepareWorkerError::AliasRefusal` — never a client-facing error. On a
/// plugin base the pipeline re-resolves the ORIGINAL path through the
/// router excluding the base and dispatches whatever the router answers
/// without it (equivalence by construction, the `HOMEPAGE` signal and the
/// router's own errors included); on the nominal and homepage routes the
/// pipeline converts the refusal back into the absence error the route
/// would answer (`route_absence_error`), so those responses do not change.
fn require_data_plane_route_allowed(
    worker: &WorkerRef,
    allow_internal: bool,
    via_owned_host: bool,
) -> Result<(), PrepareWorkerError> {
    // A regra por versão vem de `admitted_on_public_origin` (manifest
    // index): o mesmo predicado decide o EDG-31 "escondido na origem",
    // então a recusa e a normalização dos erros de resolução não podem
    // divergir.
    if allow_internal || via_owned_host || admitted_on_public_origin(worker) {
        Ok(())
    } else {
        Err(PrepareWorkerError::AliasRefusal)
    }
}

fn cookie_header_from(req: &Request<Body>) -> Option<String> {
    req.headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Domain availability is checked for the logical app, independently of the
/// version selected for this request. User authorization remains in the worker.
async fn tenant_for_worker(
    state: &OrchestratorState,
    authority: Option<String>,
    _worker: &WorkerRef,
    allow_internal: bool,
    policy: Option<&RoutingPolicy>,
) -> Result<Option<String>, CoreError> {
    // Cron and other root-authenticated internal invocations carry no visitor
    // domain. The public `@version` route still passes the tenant gate.
    // `policy` is the snapshot already loaded for this request's logical app.
    if allow_internal {
        return Ok(None);
    }
    if !state.server.tenant_routing_enabled() {
        return Ok(None);
    }
    let Some(policy) = policy else {
        return Ok(None);
    };
    let TenantAccess::Allowlist { tenants } = &policy.tenant_access else {
        return Ok(None);
    };
    let metrics = state.server.tenant_routing_metrics();
    let authority = authority.ok_or_else(|| {
        metrics.denied();
        CoreError::new("TENANT_NOT_FOUND", "application not available")
    })?;
    let client = state.server.tenant_identity_client().ok_or_else(|| {
        metrics.unavailable();
        CoreError::new("TENANT_IDENTITY_UNAVAILABLE", "tenant identity unavailable")
    })?;
    let tenant = client.identify(&authority).await.map_err(|err| match err {
        crate::tenant_identity::IdentifyError::NotFound => {
            metrics.denied();
            CoreError::new("TENANT_NOT_FOUND", "application not available")
        }
        crate::tenant_identity::IdentifyError::Unavailable => {
            metrics.unavailable();
            CoreError::new("TENANT_IDENTITY_UNAVAILABLE", "tenant identity unavailable")
        }
    })?;
    if tenants.iter().any(|allowed| allowed == &tenant) {
        metrics.allowed();
        Ok(Some(tenant))
    } else {
        metrics.denied();
        Err(CoreError::new(
            "TENANT_NOT_FOUND",
            "application not available",
        ))
    }
}

struct DispatchParams {
    request_id: String,
    worker: WorkerRef,
    rewritten_path: String,
    kind_hint: Option<ExecutionKind>,
    principal: Option<edger_core::ApiKeyPrincipal>,
    base_path: Option<String>,
    trusted_tenant: Option<String>,
    cohort_cookie: Option<String>,
    /// (EDG-218) An authenticated internal caller (cron, health check on the
    /// data plane): its visits are not the app's audience and are not
    /// counted in the access statistics.
    allow_internal: bool,
    /// (EDG-33) The routed authority — with the port when the client sent
    /// one — when the request arrived on the worker's own host (vhost
    /// routing, D6; the `required_host` of the resolved route): the data
    /// plane then sends the absolute URI so the worker's `request.url`
    /// carries the real origin. `None` on every other path (name route,
    /// `@version` pin, homepage fallback, plugin base on an owner-less
    /// host, control-plane invoke, cron, health check and warmup).
    owned_host: Option<String>,
    /// (EDG-55) Whether this dispatch may open an SSE subscription or
    /// publish SSE events. `false` for the control-plane invoke, which
    /// never subscribes nor publishes (its `x-edger-sse-*` headers are
    /// still stripped).
    allow_sse: bool,
}

pub(crate) async fn invoke_worker(
    state: &OrchestratorState,
    mut req: Request<Body>,
    request_id: String,
    name: &str,
    version: Option<&str>,
    rewritten_path: String,
    principal: ApiKeyPrincipal,
) -> Result<Response<Body>, CoreError> {
    req.headers_mut().remove(ADMIN_CONTROL_AUTH_HEADER);
    req.headers_mut().remove(ADMIN_WORKER_VERSION_HEADER);
    req.headers_mut().remove(INTERNAL_REQUEST_HEADER);
    let (mut pending, mut body) = PendingRequest::new(state, req);
    loop {
        let req = pending.request(body);
        let worker = state.index.resolve_worker(name, version)?;
        let kind_hint = worker.kind.clone();
        let result = dispatch_worker(
            state,
            req,
            DispatchParams {
                request_id: request_id.clone(),
                worker,
                rewritten_path: rewritten_path.clone(),
                kind_hint: Some(kind_hint),
                principal: Some(principal.clone()),
                base_path: Some(format!("/{}", name.trim_end_matches('/'))),
                trusted_tenant: None,
                cohort_cookie: None,
                // Control-plane invoke is not a vhost dispatch: the worker
                // keeps the relative URI (EDG-33).
                owned_host: None,
                allow_sse: false,
                // (EDG-218) An authenticated control-plane call: its answer
                // is not the app's audience and is not counted.
                allow_internal: true,
            },
            &mut pending,
        )
        .await;
        match result {
            Ok(response) => return Ok(response),
            Err(DispatchError::Core(err)) => return Err(err),
            Err(DispatchError::Recycled(bytes)) => body = Body::from(bytes),
        }
    }
}

/// Every response of an app comes out of here, whatever the route, the kind of
/// the app or the shape of the answer.
///
/// (EDG-218) The access statistics count every answer that leaves here, the
/// errors included: the visit begins before the dispatch and is settled with
/// the status the answer carries. A `Recycled` answer is not counted: nothing
/// executed and the loop counts the next attempt. Core apps, `invoke` and the
/// trusted internal (cron) never count.
async fn dispatch_worker(
    state: &OrchestratorState,
    mut req: Request<Body>,
    params: DispatchParams,
    pending: &mut PendingRequest,
) -> Result<Response<Body>, DispatchError> {
    // (EDG-234) On standby, a visit to an app that keeps data on workerd
    // goes to the leader first, before the access statistics count it:
    // the leader counts it. The leader said it did not run it, and this
    // instance leads now: serve it here, once.
    let via_socket = req
        .extensions()
        .get::<crate::leader_forward::ViaLeaderSocket>()
        .is_some();
    if let Some(socket) = state.server.leader_socket() {
        let decision = crate::leader_forward::ForwardDecision {
            role_standby: state.server.leadership().role() == LeadershipRole::Standby,
            engine_workerd: state.index.js_engine() == JsEngine::Workerd,
            keeps_data: crate::leader_forward::keeps_data(&params.worker),
            is_core: is_core_app(&params.worker.name),
            is_invoke: params.principal.is_some(),
            is_internal: params.allow_internal,
            is_websocket: crate::leader_forward::asks_for_websocket(req.headers()),
            already_forwarded: pending.forwarded,
            has_socket: true,
            via_socket,
        };
        if crate::leader_forward::should_forward(decision) {
            let peer = req
                .extensions()
                .get::<axum::extract::ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0);
            let metrics = state.server.forward_metrics();
            if let Some(metrics) = &metrics {
                if metrics.first_forward(&params.worker.name, &params.worker.version) {
                    tracing::info!(
                        worker = %params.worker.name,
                        version = %params.worker.version,
                        "forwarding visits of an app that keeps data to the leader"
                    );
                }
            }
            let outcome = crate::leader_forward::forward_to_leader(
                &socket,
                req,
                &params.request_id,
                peer,
                effective_max_body_size_bytes_usize(&params.worker.config),
                crate::leader_forward::head_timeout(&params.worker),
            )
            .await;
            match outcome {
                crate::leader_forward::ForwardOutcome::Response(response) => {
                    record_forward(&metrics, crate::leader_forward::ForwardKind::Ok);
                    return Ok(response);
                }
                crate::leader_forward::ForwardOutcome::NotRun(returned) => {
                    record_forward(&metrics, crate::leader_forward::ForwardKind::Returned);
                    pending.forwarded = true;
                    req = returned;
                }
                crate::leader_forward::ForwardOutcome::NoLeader(returned) => {
                    req = returned;
                }
                crate::leader_forward::ForwardOutcome::Lost => {
                    record_forward(&metrics, crate::leader_forward::ForwardKind::Failed);
                    return Ok(error_response(
                        StatusCode::BAD_GATEWAY,
                        &CoreError::new(
                            crate::leader_forward::LEADER_LOST,
                            "the leader did not answer; the request was not sent again",
                        ),
                    ));
                }
                crate::leader_forward::ForwardOutcome::HeadTimeout => {
                    record_forward(&metrics, crate::leader_forward::ForwardKind::Failed);
                    return Ok(error_response(
                        StatusCode::GATEWAY_TIMEOUT,
                        &CoreError::new(
                            crate::leader_forward::LEADER_LOST,
                            "the leader did not answer in time; the request was not sent again",
                        ),
                    ));
                }
                crate::leader_forward::ForwardOutcome::OverLimit => {
                    return Err(
                        CoreError::new("PAYLOAD_TOO_LARGE", "request body exceeds limit").into(),
                    );
                }
            }
        }
    }
    let visit = begin_access_visit(&req, &params);
    let outcome = dispatch_worker_inner(state, req, params, pending).await;
    match outcome {
        Ok(mut response) => {
            if let Some(visit) = visit {
                let status = response.status();
                response.extensions_mut().insert(visit.finish(status));
            }
            Ok(response)
        }
        Err(err) => {
            // (EDG-234) On the socket, an answer no process ran is marked so
            // the standby serves the visit once it leads. Never on the port.
            // That instance counts the visit, so it does not count here.
            if let DispatchError::Core(core) = &err {
                let mut response = error_response(map_error_status(core), core);
                if mark_not_run(
                    &mut response,
                    core.code.as_str(),
                    via_socket,
                    state.server.leadership().role(),
                ) {
                    if let Some(visit) = visit {
                        visit.discard();
                    }
                    return Ok(response);
                }
            }
            if let Some(visit) = visit {
                match &err {
                    DispatchError::Core(core) => visit.fail(map_error_status(core)),
                    DispatchError::Recycled(_) => visit.discard(),
                }
            }
            Err(err)
        }
    }
}

/// (EDG-234) An error no process ran: always `WORKERD_DATA_BUSY`, and the
/// data errors after the role left `Leader`.
fn leader_did_not_run(code: &str, role: LeadershipRole) -> bool {
    code == WORKERD_DATA_BUSY
        || (role != LeadershipRole::Leader
            && matches!(code, WORKERD_DATA_OTHER_VERSION | WORKERD_MIGRATION_FAILED))
}

/// Mark an answer on the leader socket as `not run`, so the standby serves
/// the visit once it leads. Only on the socket, and only for an error no
/// process ran. Returns whether the mark went on.
fn mark_not_run(
    response: &mut Response<Body>,
    code: &str,
    via_socket: bool,
    role: LeadershipRole,
) -> bool {
    if !via_socket || !leader_did_not_run(code, role) {
        return false;
    }
    // Carried as an extension: only the socket service turns it into the
    // header, so a header an app forged never crosses the socket.
    response
        .extensions_mut()
        .insert(crate::leader_forward::NotRunMark);
    true
}

fn record_forward(
    metrics: &Option<std::sync::Arc<crate::leader_forward::ForwardMetrics>>,
    kind: crate::leader_forward::ForwardKind,
) {
    if let Some(metrics) = metrics {
        metrics.record(kind);
    }
}

/// (EDG-218) Begins the counted visit from the slot the counting middleware
/// left in the request, or `None` when the answer of this dispatch must not
/// count.
fn begin_access_visit(
    req: &Request<Body>,
    params: &DispatchParams,
) -> Option<crate::access_stats::PendingVisit> {
    let slot = crate::access_stats::AccessVisitSlot::of(req)?;
    let worker = &params.worker;
    let input = crate::access_stats::VisitInput {
        headers: req.headers(),
        peer: req
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0),
        worker: &worker.name,
        namespace: worker.namespace.as_deref(),
        version: &worker.version,
        path: params.rewritten_path.split('?').next().unwrap_or(""),
        method: req.method(),
        redacted: worker.config.log_path == LogPathMode::Redacted,
        skip: is_core_app(&worker.name) || params.principal.is_some() || params.allow_internal,
    };
    crate::access_stats::begin_visit(Some(slot), &input)
}

async fn dispatch_worker_inner(
    state: &OrchestratorState,
    mut req: Request<Body>,
    params: DispatchParams,
    pending: &mut PendingRequest,
) -> Result<Response<Body>, DispatchError> {
    // (EDG-135, EDG-136) Away from its own host, an app shares the origin with
    // the console: its service worker stays inside the path of the app, and no
    // header of its answers acts on the whole origin.
    if params.owned_host.is_some() || is_core_app(&params.worker.name) {
        return dispatch_to_worker(state, req, params, pending).await;
    }
    let script = crate::service_worker::asks_for_script(req.headers());
    if script {
        let path = req.uri().path();
        let base_path = params
            .base_path
            .clone()
            .unwrap_or_else(|| worker_base_path(&params.worker, path));
        if let Err(err) = crate::service_worker::refuse_wide_script(path, &base_path) {
            record_refused_script(state, &req, &params, &err);
            return Err(err.into());
        }
        crate::service_worker::drop_validators(req.headers_mut());
    }
    let mut response = dispatch_to_worker(state, req, params, pending).await?;
    crate::shared_origin::strip_whole_origin_headers(response.headers_mut());
    if script {
        crate::service_worker::finish_script(&mut response)?;
    }
    Ok(response)
}

/// (EDG-136) The operational event of a refused service worker script, at most
/// one per app and version in a minute.
fn record_refused_script(
    state: &OrchestratorState,
    req: &Request<Body>,
    params: &DispatchParams,
    err: &CoreError,
) {
    let worker = &params.worker;
    if !state
        .server
        .service_worker_refusals()
        .admits(&worker.name, &worker.version)
    {
        return;
    }
    // The same path as the one of the `dispatch` event: relative to the app,
    // without the query, and hidden by `logPath: redacted` (EDG-96).
    let path = match worker.config.log_path {
        LogPathMode::Full => params.rewritten_path.split('?').next().unwrap_or(""),
        LogPathMode::Redacted => crate::operational_log::REDACTED_PATH,
    };
    state
        .server
        .operational_events()
        .record(OperationalEventInput {
            source: OperationalEventSource::Orchestrator,
            kind: "worker.service_worker_scope".into(),
            level: OperationalEventLevel::Warn,
            namespace: worker.namespace.clone(),
            worker: Some(worker.name.clone()),
            version: Some(worker.version.clone()),
            process_id: None,
            request_id: Some(params.request_id.clone()),
            trace_id: trace_id_from_headers(req.headers()),
            outcome: Some("refused".into()),
            status: Some(map_error_status(err).as_u16()),
            duration_ms: None,
            timeout_ms: None,
            code: Some(err.code.clone()),
            message: Some(err.message.clone()),
            truncated: None,
            dropped_count: None,
            method: Some(req.method().to_string()),
            path: Some(path.to_owned()),
            content_type: None,
        });
}

#[tracing::instrument(
    name = "worker.dispatch",
    skip_all,
    fields(
        request_id = %params.request_id,
        worker.name = %params.worker.name,
        worker.version = %params.worker.version,
        worker.namespace = params.worker.namespace.as_deref().unwrap_or("")
    )
)]
async fn dispatch_to_worker(
    state: &OrchestratorState,
    mut req: Request<Body>,
    params: DispatchParams,
    pending: &mut PendingRequest,
) -> Result<Response<Body>, DispatchError> {
    let trace_id = trace_id_from_headers(req.headers());
    #[cfg(feature = "otel")]
    attach_remote_trace_parent(req.headers());
    // Conditional revalidation (RFC 9110 §13.1.2, EDG-5 part 2): the method
    // and If-None-Match must be read BEFORE the request is consumed by the
    // dispatch below — the buffered response is turned into a 304 Not
    // Modified at the response conversion using these values.
    let conditional_method = req.method().to_string();
    let file_request = FileRequest::new(req.method(), req.headers());
    // If-None-Match is a list field and may arrive as several header lines;
    // RFC 9110 §5.2 makes a repeated field equivalent to the comma-joined
    // value in received order, so join every value BEFORE the parser sees it.
    // If any value is not valid header text the header is malformed and must
    // never yield a 304 (a malformed validator is a "no match").
    let if_none_match = req
        .headers()
        .get_all("if-none-match")
        .into_iter()
        .map(|value| value.to_str())
        .collect::<Result<Vec<&str>, _>>()
        .ok()
        .filter(|values| !values.is_empty())
        .map(|values| values.join(", "));
    // (EDG-33) Read BEFORE the request is consumed, like the conditional
    // method above: the first `X-Forwarded-Proto` value chooses the scheme
    // of the absolute `request.url` on a vhost dispatch (`owned_host`).
    let forwarded_proto = req
        .headers()
        .get_all("x-forwarded-proto")
        .into_iter()
        .next()
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let DispatchParams {
        request_id,
        worker,
        rewritten_path,
        kind_hint,
        principal,
        base_path,
        trusted_tenant,
        cohort_cookie,
        owned_host,
        allow_sse,
        allow_internal: _,
    } = params;

    // No request header can assert tenant identity. Only the authenticated
    // service-to-service lookup above may supply this value to a worker.
    req.headers_mut().remove("x-tenant-id");
    if let Some(tenant) = trusted_tenant {
        req.headers_mut().insert(
            "x-tenant-id",
            HeaderValue::from_str(&tenant).expect("validated Tenancit slug is a header value"),
        );
    }

    // (EDG-55) A worker with `sse` never sees an `x-edger-sse-*` header from
    // the visitor, on any route: those names are the guest's own channel to
    // the host and must not be forgeable from outside.
    let strips_sse_headers = worker.config.sse.is_some();
    if strips_sse_headers {
        strip_sse_request_headers(req.headers_mut());
    }

    // Per-worker admission ceiling (Epic 20.08): protects an individual worker
    // from a single abusive caller exhausting its queue/slots before the pool's
    // backpressure engages. Ops-of-runtime; the worker still owns app auth.
    // A request that comes back after a recycle was already counted.
    if let Some(rps) = worker
        .config
        .rate_limit_rps
        .filter(|_| pending.rate_counted.as_deref() != Some(worker.name.as_str()))
    {
        if !crate::rate_limit::allow(&worker.name, rps) {
            return Err(CoreError::new(
                "RATE_LIMITED",
                format!("worker '{}' rate limit exceeded ({rps}/s)", worker.name),
            )
            .into());
        }
        pending.rate_counted = Some(worker.name.clone());
    }

    let started = *pending.started.get_or_insert_with(std::time::Instant::now);
    let dispatched_at = std::time::Instant::now();
    tracing::info!(
        request_id = %request_id,
        worker_name = %worker.name,
        worker_version = %worker.version,
        worker_namespace = worker.namespace.as_deref().unwrap_or(""),
        "worker dispatch"
    );
    // Only the control-plane invoke brings its principal.
    let control_plane = principal.is_some();
    // Data plane is open, but the `x-edger-internal` marker (used by cron and
    // authenticated control-plane invocation) must stay trustworthy. External
    // callers can present the header only when their control credential is root.
    let internal_principal = match principal {
        Some(principal) => Some(principal),
        // Any other visit does not depend on the store of the console, whatever
        // credential it carries for the app.
        None if !header_is_true(req.headers(), INTERNAL_REQUEST_HEADER) => None,
        None => state.auth.authenticate_headers(req.headers()).await?,
    };
    sanitize_internal_headers(&mut req, internal_principal.as_ref());
    // Behind a stripping proxy (Kong route with strip_path) the public URL
    // carries a prefix this process never sees in the request path. Honoring
    // X-Forwarded-Prefix keeps the emitted <base href> — and x-base — aligned
    // with the URL the browser actually used; the value is charset-checked
    // because it lands inside served HTML.
    let forwarded_prefix = req
        .headers()
        .get("x-forwarded-prefix")
        .and_then(|value| value.to_str().ok())
        .and_then(normalized_forwarded_prefix)
        .unwrap_or_default();
    // (EDG-216) The other engines get the request as it came.
    let opening = if state.index.js_engine() == JsEngine::Workerd {
        let joinable = !control_plane && worker.kind.uses_process_backend();
        Opening::of(&mut req, state.server.web_sockets(), &worker.name, joinable)?
    } else {
        None
    };
    let max_body_bytes = effective_max_body_size_bytes_usize(&worker.config);
    let mut serialized =
        axum_to_serialized_with_limit(req, request_id.clone(), max_body_bytes).await?;
    let (original_path, query) = split_path_query(&serialized.uri);
    let base_path = base_path.unwrap_or_else(|| worker_base_path(&worker, original_path));
    let public_base_path = if base_path == "/" {
        if forwarded_prefix.is_empty() {
            base_path.clone()
        } else {
            forwarded_prefix.clone()
        }
    } else {
        format!("{forwarded_prefix}{base_path}")
    };
    serialized.uri = append_query(rewritten_path, query);
    // (EDG-9) Dispatch telemetry: the worker-relative path WITHOUT its
    // query string (`rewritten_path` is consumed by `append_query` above),
    // captured BEFORE the vhost absolutization (EDG-33) so the logged path
    // stays worker-relative.
    let dispatch_path = serialized.uri.split('?').next().unwrap_or("").to_string();
    // (EDG-96) The only path the dispatch telemetry may record. The mode
    // comes from the version that serves this request; `dispatch_path` stays
    // the real value because it also selects the SSE mode.
    let logged_path = match worker.config.log_path {
        LogPathMode::Full => dispatch_path.as_str(),
        LogPathMode::Redacted => crate::operational_log::REDACTED_PATH,
    };
    // (EDG-33) A request that arrived on the worker's own host (vhost
    // routing) crosses the isolate boundary with the REAL origin: the
    // routed authority — exactly as it arrived, with the port when the
    // client sent one — and the scheme from the first `X-Forwarded-Proto`
    // value. Only the process-backend kinds understand the absolute form:
    // fetch and routes hand the uri to the worker's `new Request` (the
    // persistent-process harness and the legacy CLI bridge both pass a
    // scheme-bearing uri through, so `request.url` carries the real
    // origin), and the fullstack glue strips the authority before matching
    // and rewrites the base behind it. Static SPA and WASM read
    // `SerializedRequest.uri` as a worker-relative path, so the FINAL
    // worker of those kinds keeps the relative URI and today's behavior.
    // Every other path (name route, `@version`, homepage, plugin base,
    // control-plane invoke) keeps the relative URI too; the harness and
    // the CLI bridge then fill it with their `http://edger.local`
    // placeholder.
    if let Some(authority) = owned_host {
        if worker.kind.uses_process_backend() {
            serialized.uri =
                owned_host_uri(&serialized.uri, &authority, forwarded_proto.as_deref());
        }
    }
    // (EDG-130) A file that EdgeR itself serves for a user app, on the data
    // plane. Decided by the route, never by what the app answers.
    let host_file = !control_plane
        && !is_core_app(&worker.name)
        && match (&worker.kind, &worker.config.fullstack) {
            (ExecutionKind::StaticSpa { .. }, _) => true,
            (ExecutionKind::Fullstack { .. }, Some(fullstack)) => {
                is_fullstack_host_route(&serialized.uri, &worker.dir, fullstack)
            }
            _ => false,
        };
    serialized.base_href = Some(base_href(&public_base_path));
    set_header(&mut serialized.headers, "x-request-id", &request_id);
    set_header(&mut serialized.headers, "x-base", &public_base_path);
    #[cfg(feature = "otel")]
    inject_current_trace_context(&mut serialized.headers);

    let request_method = serialized.method.clone();
    let sse_mode = if allow_sse {
        sse_mode_for(&worker, &request_method, &dispatch_path)
    } else {
        SseMode::Off
    };
    let body = serialized.body.clone();
    let worker_result = match sse_mode {
        SseMode::Off => fetch_with_retry(state, &worker, serialized, kind_hint, pending)
            .await
            .map(Produced::Worker),
        SseMode::Subscribe | SseMode::Publish => {
            run_sse_execution(
                state,
                &worker,
                serialized,
                kind_hint,
                sse_mode,
                &request_id,
                pending,
            )
            .await
        }
    };
    // (EDG-153) The default version may have changed after this visit resolved
    // it. Refused twice, the visit asks for a version that is not the default.
    let not_default = matches!(&worker_result, Err(WorkerError::Isolation(err))
        if err.code == WORKERD_DATA_OTHER_VERSION)
        && pending
            .refused_version
            .replace(worker.version.clone())
            .as_ref()
            != Some(&worker.version);
    if (not_default || matches!(worker_result, Err(WorkerError::Recycled)))
        && state.pool.renew_visit(&mut pending.visit)
    {
        tracing::info!(
            request_id = %request_id,
            worker_name = %worker.name,
            worker_version = %worker.version,
            "worker recycled before the request reached a process; resolving it again"
        );
        return Err(DispatchError::Recycled(body.unwrap_or_default()));
    }

    let produced = match worker_result.map_err(worker_error_to_core) {
        Ok(Produced::Reply(response)) => return Ok(response),
        Ok(produced) => produced,
        Err(err) => {
            let status = map_error_status(&err).as_u16();
            state.server.worker_errors().record_while(
                &worker.name,
                &worker.version,
                &request_id,
                status,
                &err.code,
                &err.message,
                // Not of a version deleted while this visit ran, installed again
                // or not.
                || {
                    let (name, version) = (&worker.name, &worker.version);
                    state.index.has_version_since(name, version, dispatched_at)
                },
            );
            state
                .server
                .operational_events()
                .record(OperationalEventInput {
                    source: OperationalEventSource::Runtime,
                    kind: "dispatch".into(),
                    level: OperationalEventLevel::Error,
                    namespace: worker.namespace.clone(),
                    worker: Some(worker.name.clone()),
                    version: Some(worker.version.clone()),
                    process_id: None,
                    request_id: Some(request_id.clone()),
                    trace_id: trace_id.clone(),
                    outcome: Some(err.code.clone()),
                    status: Some(status),
                    duration_ms: Some(started.elapsed().as_millis() as u64),
                    timeout_ms: None,
                    code: Some(err.code.clone()),
                    message: Some(err.message.clone()),
                    truncated: None,
                    dropped_count: None,
                    // (EDG-9) request facts only — never header values.
                    method: Some(request_method.clone()),
                    path: Some(logged_path.to_string()),
                    content_type: None,
                });
            crate::operational_log::log_dispatch_event(
                &request_id,
                &worker.name,
                &worker.version,
                worker.namespace.as_deref().unwrap_or(""),
                &request_method,
                logged_path,
                None,
                &err.code,
                started.elapsed().as_millis() as u64,
                status,
            );
            return Err(err.into());
        }
    };

    // (EDG-55) A worker with `sse` answers with no `x-edger-sse-*` header on
    // any route, streamed heads included.
    let mut produced = produced;
    if strips_sse_headers {
        if let Produced::Worker(worker_response) = &mut produced {
            match worker_response {
                edger_core::WorkerResponse::Buffered(response) => {
                    strip_sse_headers(&mut response.headers)
                }
                edger_core::WorkerResponse::Streamed(response) => {
                    strip_sse_headers(&mut response.headers)
                }
                edger_core::WorkerResponse::Upgraded(response) => {
                    strip_sse_headers(&mut response.headers)
                }
            }
        }
    }
    let response_status = match &produced {
        Produced::Worker(edger_core::WorkerResponse::Buffered(response)) => response.status,
        Produced::Worker(edger_core::WorkerResponse::Streamed(response)) => response.status,
        Produced::Worker(edger_core::WorkerResponse::Upgraded(response)) => response.status,
        Produced::Subscribed { .. } => StatusCode::OK.as_u16(),
        Produced::Reply(_) => unreachable!("replies return before this point"),
    };
    // (EDG-9) Dispatch telemetry: the response content-type is the worker's
    // `content-type` header (case-insensitive). Only that single header
    // value is recorded — never other headers, cookies or auth material.
    let content_type: Option<String> = match &produced {
        Produced::Worker(edger_core::WorkerResponse::Buffered(response)) => response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone()),
        Produced::Worker(edger_core::WorkerResponse::Streamed(response)) => response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone()),
        Produced::Worker(edger_core::WorkerResponse::Upgraded(_)) => None,
        Produced::Subscribed { .. } => Some("text/event-stream".into()),
        Produced::Reply(_) => None,
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    state
        .server
        .operational_events()
        .record(OperationalEventInput {
            source: OperationalEventSource::Runtime,
            kind: "dispatch".into(),
            level: if response_status >= 500 {
                OperationalEventLevel::Error
            } else {
                OperationalEventLevel::Info
            },
            namespace: worker.namespace.clone(),
            worker: Some(worker.name.clone()),
            version: Some(worker.version.clone()),
            process_id: None,
            request_id: Some(request_id.clone()),
            trace_id,
            outcome: Some(if response_status >= 500 {
                "http_5xx".into()
            } else {
                "ok".into()
            }),
            status: Some(response_status),
            duration_ms: Some(duration_ms),
            timeout_ms: None,
            code: None,
            message: None,
            truncated: None,
            dropped_count: None,
            // (EDG-9) request facts + response content-type only.
            method: Some(request_method.clone()),
            path: Some(logged_path.to_string()),
            content_type: content_type.clone(),
        });

    crate::operational_log::log_dispatch_event(
        &request_id,
        &worker.name,
        &worker.version,
        worker.namespace.as_deref().unwrap_or(""),
        &request_method,
        logged_path,
        content_type.as_deref(),
        "ok",
        duration_ms,
        response_status,
    );

    let worker_response = match produced {
        Produced::Worker(worker_response) => worker_response,
        Produced::Subscribed {
            headers,
            subscription,
        } => {
            let mut response = sse_subscription_response(headers, subscription)?;
            if let Some(cookie) = cohort_cookie {
                if let Ok(value) = HeaderValue::from_str(&cookie) {
                    response.headers_mut().append(header::SET_COOKIE, value);
                }
            }
            return Ok(response);
        }
        Produced::Reply(response) => return Ok(response),
    };
    let mut response = match worker_response {
        edger_core::WorkerResponse::Buffered(response) => {
            // Only a BUFFERED response can be short-circuited to a 304: its
            // status and headers fully describe the representation a client
            // already has. Streams are never short-circuited — the body may
            // not have been fully read. A 304 carries no body and only the
            // revalidation fields; it is built BEFORE the cohort Set-Cookie
            // append and the pipeline_handler markers (AppResponse /
            // x-request-id), so those survive on the 304 as well.
            let not_modified = crate::conditional::should_not_modify(
                &conditional_method,
                if_none_match.as_deref(),
                response.status,
                &response.headers,
            );
            if not_modified {
                // A 304 must carry the `Vary` the 200 of the SAME request
                // would carry. The tower-http compression layer appends
                // `Vary: Accept-Encoding` to a 200 whenever the EDG-2
                // predicate deems it eligible (even when the client asks for
                // no compression) but never to a 304 (bodyless, skipped). So
                // evaluate the ORIGINAL 200's eligibility as it would be
                // marked AppResponse — that marker is applied by
                // pipeline_handler AFTER dispatch_worker returns — and, if
                // eligible, make sure the 304 lists accept-encoding in Vary,
                // without duplicating or dropping existing Vary fields.
                let mut original_200 = serialized_to_axum(response.clone())?;
                mark_app_response(&mut original_200);
                // Mirror the tower-http compression layer's guards exactly
                // (future.rs: `content-encoding` and `content-range` are
                // rejected BEFORE the predicate runs, and the predicate does
                // not see either header). A 200 that already carries one of
                // them is never compressed, so its 304 must not announce
                // `Vary: accept-encoding` either.
                let headers = original_200.headers();
                let compressible = !headers.contains_key(header::CONTENT_ENCODING)
                    && !headers.contains_key(header::CONTENT_RANGE)
                    && crate::compression::app_response_predicate().should_compress(&original_200);
                let not_modified = crate::conditional::build_not_modified(&response);
                let response = serialized_to_axum(not_modified)?;
                let response = if compressible {
                    response_with_vary_accept_encoding(response)
                } else {
                    response
                };
                // RFC 9110 §15.4.5: a 304 must not carry representation-data
                // fields. Axum stamps `content-length: 0` on any exact-size
                // empty body at the top-level route (outside every
                // middleware), so the 304 body is an empty stream with an
                // unknown — not exact — size, which keeps that header from
                // being injected.
                response.map(|_| {
                    Body::from_stream(futures_util::stream::empty::<
                        std::result::Result<bytes::Bytes, std::io::Error>,
                    >())
                })
            } else {
                serialized_to_axum(response)?
            }
        }
        edger_core::WorkerResponse::Streamed(streamed) => crate::wire::streamed_to_axum(streamed)?,
        edger_core::WorkerResponse::Upgraded(upgraded) => {
            let Some(opening) = opening else {
                return Err(CoreError::new("WORKER_ERROR", "a WebSocket nobody asked for").into());
            };
            let mut response = serialized_to_axum(SerializedResponse {
                status: upgraded.status,
                headers: upgraded.headers,
                body: None,
            })?;
            opening.accept(&mut response, upgraded.join);
            response
        }
    };
    if host_file {
        let status = response.status();
        file_request.finish(status, response.headers_mut());
    }
    if let Some(cookie) = cohort_cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    Ok(response)
}

/// What one dispatch produced (EDG-55).
enum Produced {
    /// A worker response (buffered or streamed), converted by the common
    /// path.
    Worker(WorkerResponse),
    /// The guest authorized an SSE subscription: the host holds the
    /// connection and the guest has already finished.
    Subscribed {
        headers: Vec<(String, String)>,
        subscription: SseSubscription,
    },
    /// A ready response (an SSE error), returned as is.
    Reply(Response<Body>),
}

/// How the SSE settings of the worker apply to one request (EDG-55).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SseMode {
    Off,
    Publish,
    Subscribe,
}

/// `GET` on a `subscribe` route subscribes; any other method but `HEAD`
/// on a `publish` route may publish; everything else is a plain request.
/// `path` is worker-relative and still percent-encoded.
fn sse_mode_for(worker: &WorkerRef, method: &str, path: &str) -> SseMode {
    let Some(sse) = worker.config.sse.as_ref() else {
        return SseMode::Off;
    };
    if method.eq_ignore_ascii_case("HEAD") {
        return SseMode::Off;
    }
    if method.eq_ignore_ascii_case("GET") && sse.subscribe.iter().any(|route| route.matches(path)) {
        return SseMode::Subscribe;
    }
    if sse.publish.iter().any(|route| route.matches(path)) {
        return SseMode::Publish;
    }
    SseMode::Off
}

fn strip_sse_request_headers(headers: &mut HeaderMap) {
    let names: Vec<axum::http::HeaderName> = headers
        .keys()
        .filter(|name| is_sse_header_name(name.as_str()))
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
}

/// The common worker fetch, with the one retry of an idempotent request
/// after a transient transport failure.
async fn fetch_with_retry(
    state: &OrchestratorState,
    worker: &WorkerRef,
    serialized: SerializedRequest,
    kind_hint: Option<ExecutionKind>,
    pending: &mut PendingRequest,
) -> Result<WorkerResponse, WorkerError> {
    let request_id = serialized.request_id.clone();
    let retry_request = serialized.clone();
    let retry_kind_hint = kind_hint.clone();
    let request_method = serialized.method.clone();
    let first_attempt = state
        .pool
        .fetch_visit_stream(worker, serialized, kind_hint, &mut pending.visit)
        .await;
    match first_attempt {
        Err(err)
            if !pending.transport_retried
                && should_retry_worker_transport(&request_method, &err) =>
        {
            pending.transport_retried = true;
            tracing::warn!(
                request_id = %request_id,
                worker_name = %worker.name,
                worker_version = %worker.version,
                error = %crate::known_secrets::redact(&err.to_string()),
                "retrying idempotent worker request after transient transport failure"
            );
            state
                .pool
                .fetch_visit_stream(worker, retry_request, retry_kind_hint, &mut pending.visit)
                .await
        }
        result => result,
    }
}

/// SSE subscribe / publish route (EDG-55): the guest runs to completion
/// (slot already free), then the host decides from its response.
async fn run_sse_execution(
    state: &OrchestratorState,
    worker: &WorkerRef,
    serialized: SerializedRequest,
    kind_hint: Option<ExecutionKind>,
    mode: SseMode,
    request_id: &str,
    pending: &mut PendingRequest,
) -> Result<Produced, WorkerError> {
    let Some(sse) = worker.config.sse.clone() else {
        return fetch_with_retry(state, worker, serialized, kind_hint, pending)
            .await
            .map(Produced::Worker);
    };
    let max_body_bytes = match mode {
        SseMode::Subscribe => SSE_SUBSCRIBE_MAX_BODY_BYTES,
        SseMode::Publish | SseMode::Off => effective_max_body_size_bytes_usize(&worker.config),
    };
    let request_method = serialized.method.clone();
    let retry_request = serialized.clone();
    let retry_kind_hint = kind_hint.clone();
    let fallback_request = serialized.clone();
    let fallback_kind_hint = kind_hint.clone();
    let first_attempt = state
        .pool
        .fetch_visit_completed(
            worker,
            serialized,
            kind_hint,
            max_body_bytes,
            &mut pending.visit,
        )
        .await;
    let result = match first_attempt {
        Err(err)
            if !pending.transport_retried
                && should_retry_worker_transport(&request_method, &err) =>
        {
            pending.transport_retried = true;
            tracing::warn!(
                request_id = %request_id,
                worker_name = %worker.name,
                worker_version = %worker.version,
                error = %crate::known_secrets::redact(&err.to_string()),
                "retrying idempotent worker request after transient transport failure"
            );
            state
                .pool
                .fetch_visit_completed(
                    worker,
                    retry_request,
                    retry_kind_hint,
                    max_body_bytes,
                    &mut pending.visit,
                )
                .await
        }
        result => result,
    };
    let CompletedResponse {
        status,
        mut headers,
        body,
    } = match result {
        Ok(completed) => completed,
        // The answer is served by the host (an asset): no guest ran, so
        // there are no directives; the normal path serves it.
        Err(WorkerError::CompletedNotGuest) => {
            return fetch_with_retry(state, worker, fallback_request, fallback_kind_hint, pending)
                .await
                .map(Produced::Worker);
        }
        Err(WorkerError::CompletedBodyTooLarge { .. }) => {
            return Ok(Produced::Reply(match mode {
                SseMode::Publish | SseMode::Off => sse_response_too_large(),
                SseMode::Subscribe => sse_invalid_directive(),
            }));
        }
        Err(err) => return Err(err),
    };

    let broker = state.server.sse_broker();
    let scope = SseScope {
        worker: worker.name.clone(),
        namespace: worker.namespace.clone(),
    };
    match mode {
        SseMode::Subscribe if status == 200 => match parse_subscribe(&headers) {
            Err(_) => {
                tracing::warn!(
                    request_id = %request_id,
                    worker_name = %worker.name,
                    "invalid SSE subscribe directive"
                );
                return Ok(Produced::Reply(sse_invalid_directive()));
            }
            Ok(Some(topics)) => {
                let Some(broker) = broker else {
                    return Ok(Produced::Reply(sse_unavailable()));
                };
                let app_max = usize::try_from(sse.max_connections).unwrap_or(usize::MAX);
                return Ok(
                    match broker.subscribe(
                        scope,
                        topics,
                        app_max,
                        std::time::Duration::from_millis(sse.ttl_ms),
                    ) {
                        Ok(subscription) => Produced::Subscribed {
                            headers,
                            subscription,
                        },
                        Err(SseSubscribeError::Capacity) => Produced::Reply(sse_capacity()),
                        Err(SseSubscribeError::Unavailable) => Produced::Reply(sse_unavailable()),
                    },
                );
            }
            Ok(None) => {}
        },
        SseMode::Publish if (200..300).contains(&status) => {
            if let Some(broker) = broker.filter(|broker| broker.is_enabled()) {
                match parse_publish(&headers) {
                    Err(_) => {
                        tracing::warn!(
                            request_id = %request_id,
                            worker_name = %worker.name,
                            "invalid SSE publish directive"
                        );
                        return Ok(Produced::Reply(sse_invalid_directive()));
                    }
                    Ok(events) if !events.is_empty() => broker.publish(&scope, events),
                    Ok(_) => {}
                }
            }
        }
        _ => {}
    }
    strip_sse_headers(&mut headers);
    Ok(Produced::Worker(WorkerResponse::Buffered(
        SerializedResponse {
            status,
            headers,
            body: if body.is_empty() { None } else { Some(body) },
        },
    )))
}

/// The host-served SSE response of an authorized subscription: the five
/// contract headers, the guest's other headers (cookies included), no
/// length, no validators, no encoding.
fn sse_subscription_response(
    headers: Vec<(String, String)>,
    subscription: SseSubscription,
) -> Result<Response<Body>, CoreError> {
    const DROPPED: [&str; 7] = [
        "cache-control",
        "content-encoding",
        "content-length",
        "content-type",
        "etag",
        "last-modified",
        "transfer-encoding",
    ];
    let mut headers: Vec<(String, String)> = headers
        .into_iter()
        .filter(|(name, _)| {
            !is_sse_header_name(name)
                && !DROPPED
                    .iter()
                    .any(|dropped| name.eq_ignore_ascii_case(dropped))
        })
        .collect();
    headers.push(("content-type".into(), "text/event-stream".into()));
    headers.push(("cache-control".into(), "no-store".into()));
    headers.push(("x-accel-buffering".into(), "no".into()));
    let response = serialized_to_axum(SerializedResponse {
        status: StatusCode::OK.as_u16(),
        headers,
        body: None,
    })?;
    Ok(response.map(|_| Body::from_stream(subscription)))
}

fn sse_invalid_directive() -> Response<Body> {
    json_error(
        StatusCode::BAD_GATEWAY,
        "SSE_INVALID_DIRECTIVE",
        "the worker returned an invalid SSE directive",
    )
}

fn sse_response_too_large() -> Response<Body> {
    json_error(
        StatusCode::BAD_GATEWAY,
        "SSE_RESPONSE_TOO_LARGE",
        "the worker response is larger than the allowed size",
    )
}

fn sse_capacity() -> Response<Body> {
    let mut response = json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "SSE_CAPACITY",
        "no SSE connection available",
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

fn sse_unavailable() -> Response<Body> {
    json_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "SSE_UNAVAILABLE",
        "SSE is not available",
    )
}

/// Ensure `accept-encoding` is listed in the response's `Vary`. Mirrors the
/// rule the tower-http compression layer applies to a compressible 200: it
/// appends `Vary: Accept-Encoding` unless some Vary value already contains
/// "accept-encoding" (case-insensitive). Existing Vary fields are preserved.
fn response_with_vary_accept_encoding(mut res: Response<Body>) -> Response<Body> {
    const NEEDLE: &[u8] = b"accept-encoding";
    if !res
        .headers()
        .get_all(header::VARY)
        .into_iter()
        .any(|value| bytes_contains_ignore_ascii_case(value.as_bytes(), NEEDLE))
    {
        res.headers_mut()
            .append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    res
}

/// Case-insensitive byte-substring test — the same primitive tower-http uses
/// when deciding whether to append `Vary: Accept-Encoding`.
fn bytes_contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn trace_id_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let value = headers.get("traceparent")?.to_str().ok()?;
    let mut parts = value.split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some()
        || version.len() != 2
        || trace_id.len() != 32
        || parent_id.len() != 16
        || flags.len() != 2
        || trace_id.bytes().all(|byte| byte == b'0')
        || !trace_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !parent_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !flags.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(trace_id.to_ascii_lowercase())
}

#[cfg(feature = "otel")]
fn attach_remote_trace_parent(headers: &axum::http::HeaderMap) {
    use opentelemetry::global;
    use opentelemetry::propagation::Extractor;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);
    impl Extractor for HeaderExtractor<'_> {
        fn get(&self, key: &str) -> Option<&str> {
            self.0.get(key).and_then(|value| value.to_str().ok())
        }
        fn keys(&self) -> Vec<&str> {
            self.0.keys().map(axum::http::HeaderName::as_str).collect()
        }
    }

    let parent =
        global::get_text_map_propagator(|propagator| propagator.extract(&HeaderExtractor(headers)));
    let _ = tracing::Span::current().set_parent(parent);
}

#[cfg(feature = "otel")]
struct WorkerHeaderInjector<'a>(&'a mut Vec<(String, String)>);

#[cfg(feature = "otel")]
impl opentelemetry::propagation::Injector for WorkerHeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        set_header(self.0, key, &value);
    }
}

#[cfg(feature = "otel")]
fn inject_current_trace_context(headers: &mut Vec<(String, String)>) {
    use opentelemetry::global;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let context = tracing::Span::current().context();
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&context, &mut WorkerHeaderInjector(headers));
    });
}

fn should_retry_worker_transport(method: &str, err: &WorkerError) -> bool {
    let is_idempotent = method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
    is_idempotent
        && matches!(
            err,
            WorkerError::Isolation(isolation)
                if matches!(isolation.code.as_str(), "UDS_IO" | "UDS_POISONED" | WORKERD_IO)
        )
}

fn handle_reserved(kind: ReservedPath) -> Result<Response<Body>, CoreError> {
    match kind {
        ReservedPath::Health => Ok(json_error(StatusCode::OK, "OK", "use /health route")),
        ReservedPath::Ready => Ok(json_error(StatusCode::OK, "OK", "use /ready route")),
        ReservedPath::Api => Ok(json_error(
            StatusCode::NOT_FOUND,
            "API_STUB",
            "api proxy not configured",
        )),
        ReservedPath::WellKnown => Ok(json_error(
            StatusCode::NOT_FOUND,
            "WELL_KNOWN",
            "well-known handler not configured",
        )),
    }
}

fn map_error_status(err: &CoreError) -> StatusCode {
    match err.code.as_str() {
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "FORBIDDEN" | "SERVICE_WORKER_SCOPE" => StatusCode::FORBIDDEN,
        "NOT_FOUND" | "TENANT_NOT_FOUND" => StatusCode::NOT_FOUND,
        "COLLISION" | WORKERD_DATA_OTHER_VERSION => StatusCode::CONFLICT,
        "PAYLOAD_TOO_LARGE" => StatusCode::PAYLOAD_TOO_LARGE,
        "HEADER_TOO_LARGE" => StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
        "HEADER_INVALID" => StatusCode::BAD_REQUEST,
        "WORKER_QUEUE_FULL" => StatusCode::TOO_MANY_REQUESTS,
        "RATE_LIMITED" => StatusCode::TOO_MANY_REQUESTS,
        "SERVICE_WORKER_NOT_MODIFIED" | crate::leader_forward::LEADER_LOST => {
            StatusCode::BAD_GATEWAY
        }
        "WORKER_QUEUE_TIMEOUT"
        | WEBSOCKET_CAPACITY
        | "TENANT_IDENTITY_UNAVAILABLE"
        | "LOCK_ERROR"
        | "ROUTING_UNAVAILABLE"
        | "CONSOLE_STORE_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
        "WORKER_CIRCUIT_OPEN" | WORKERD_DATA_BUSY | WORKERD_MIGRATION_FAILED => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        "VALIDATION_ERROR" | "PARSE_ERROR" | "BODY_ERROR" => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn worker_error_to_core(err: WorkerError) -> CoreError {
    match err {
        WorkerError::WorkerQueueFull => CoreError::new("WORKER_QUEUE_FULL", err.to_string()),
        WorkerError::WorkerQueueTimeout => CoreError::new("WORKER_QUEUE_TIMEOUT", err.to_string()),
        WorkerError::CircuitOpen { .. } => CoreError::new("WORKER_CIRCUIT_OPEN", err.to_string()),
        WorkerError::Isolation(err)
            if [
                edger_isolation::MEMORY_LIMIT_CODE,
                edger_isolation::CONTAINER_MEMORY_CODE,
            ]
            .contains(&err.code.as_str()) =>
        {
            CoreError::new(edger_isolation::MEMORY_LIMIT_CODE, err.message)
        }
        WorkerError::Isolation(err)
            if [
                WORKERD_DATA_BUSY,
                WORKERD_DATA_OTHER_VERSION,
                WORKERD_MIGRATION_FAILED,
            ]
            .contains(&err.code.as_str()) =>
        {
            CoreError::new(&err.code, err.message)
        }
        WorkerError::Isolation(err) if err.code == edger_isolation::OUTSIDE_SYMLINK_CODE => {
            CoreError::new(edger_isolation::OUTSIDE_SYMLINK_CODE, err.message)
        }
        _ => CoreError::new("WORKER_ERROR", err.to_string()),
    }
}

fn worker_base_path(worker: &WorkerRef, original_path: &str) -> String {
    let base = format!("/{}", worker.name);
    if original_path == base || original_path.starts_with(&format!("{base}/")) {
        return base;
    }
    // `/name@version/...` (and `/@scope/name@version/...`) is a public address
    // too: its base keeps the version segment, otherwise the <base href> of a
    // SPA served there points at `/` and every relative asset misses.
    if let Some(rest) = original_path.strip_prefix(&format!("{base}@")) {
        let version = rest.split('/').next().unwrap_or_default();
        if !version.is_empty() {
            return format!("{base}@{version}");
        }
    }
    "/".into()
}

fn normalize_rewritten_path(remainder: &str) -> String {
    if remainder.is_empty() {
        "/".into()
    } else if remainder.starts_with('/') {
        remainder.to_string()
    } else {
        format!("/{remainder}")
    }
}

fn split_path_query(uri: &str) -> (&str, Option<&str>) {
    match uri.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (uri, None),
    }
}

fn append_query(mut path: String, query: Option<&str>) -> String {
    if let Some(query) = query {
        path.push('?');
        path.push_str(query);
    }
    path
}

fn base_href(base_path: &str) -> String {
    if base_path == "/" {
        "/".into()
    } else {
        format!("{}/", base_path.trim_end_matches('/'))
    }
}

/// (EDG-33) Scheme of the absolute `request.url` on a vhost dispatch:
/// `https` when the FIRST value of `X-Forwarded-Proto` is `https`
/// (case-insensitive; repeated header lines are one comma-joined list —
/// RFC 9110 §5.2 — so the first value is the first comma-separated element
/// of the first line), `http` in every other case: header absent, empty or
/// any other value (`http`, `javascript`, ...). Only `http` and `https`
/// ever reach the worker.
fn forwarded_scheme(forwarded_proto: Option<&str>) -> &'static str {
    if forwarded_proto
        .and_then(|value| value.split(',').next())
        .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
    {
        "https"
    } else {
        "http"
    }
}

/// (EDG-33) The absolute URI sent in `SerializedRequest.uri` when the
/// request arrived on the worker's own host (vhost routing): the routed
/// authority (with the port when the client sent one) plus the
/// worker-relative path and query already assembled for the dispatch.
fn owned_host_uri(uri: &str, authority: &str, forwarded_proto: Option<&str>) -> String {
    format!("{}://{authority}{uri}", forwarded_scheme(forwarded_proto))
}

// Only a proxy of ours sets this header, but the data plane is open: a forged
// value would otherwise flow verbatim into the <base href> of served HTML.
// Reject anything that is not a plain absolute path with a tame charset.
fn normalized_forwarded_prefix(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with('/') || trimmed.contains("..") {
        return None;
    }
    let safe = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '@'));
    if !safe {
        return None;
    }
    Some(trimmed.to_string())
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
    {
        *existing = value.to_string();
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// (EDG-161) An app gets the mark only from root, and then a single `true`.
fn sanitize_internal_headers(req: &mut Request<Body>, principal: Option<&ApiKeyPrincipal>) {
    let marked = header_is_true(req.headers(), INTERNAL_REQUEST_HEADER);
    // Every value of it, whatever it says.
    req.headers_mut().remove(INTERNAL_REQUEST_HEADER);
    if marked && principal.is_some_and(|principal| principal.is_root) {
        req.headers_mut().remove(header::AUTHORIZATION);
        req.headers_mut().remove("x-api-key");
        req.headers_mut()
            .insert(INTERNAL_REQUEST_HEADER, HeaderValue::from_static("true"));
    }
}

fn header_is_true(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response<Body> {
    let body = Json(json!({ "code": code, "message": message }));
    (status, body).into_response()
}

fn error_response(status: StatusCode, err: &CoreError) -> Response<Body> {
    // (EDG-64) A known secret in a worker error never reaches the
    // answer, including a stderr tail cut at the beginning of one.
    let message = crate::known_secrets::redact_message(&err.message);
    let mut response = json_error(status, &err.code, &message);
    set_retry_after(&mut response, err);
    response
}

/// (EDG-153) How long a visitor waits before another try for data that another
/// process has. Most often it leaves in much less. The same for a WebSocket that
/// had no room (EDG-216).
const DATA_RETRY_AFTER: HeaderValue = HeaderValue::from_static("5");

pub(crate) fn set_retry_after(response: &mut Response<Body>, err: &CoreError) {
    if [WORKERD_DATA_BUSY, WEBSOCKET_CAPACITY].contains(&err.code.as_str()) {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, DATA_RETRY_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn error_response_never_carries_a_known_secret() {
        let canary = "pipe-canary-5b02-ww";
        crate::known_secrets::register_known_secret(canary);
        let err = CoreError::new("WORKER_ERROR", format!("boom {canary} marker"));
        let response = error_response(StatusCode::INTERNAL_SERVER_ERROR, &err);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains(canary), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(text.contains("boom") && text.contains("marker"), "{text}");
    }

    /// (EDG-234) The `not run` mark goes on only on the socket, and only
    /// for an error no process ran.
    #[test]
    fn the_not_run_mark_is_only_for_the_socket() {
        let mut response = Response::builder().status(503).body(Body::empty()).unwrap();
        assert!(mark_not_run(
            &mut response,
            WORKERD_DATA_BUSY,
            true,
            LeadershipRole::Leader
        ));
        // The mark is an extension: only the socket service makes it a
        // header, so an app's own copy of the header never survives.
        assert!(response
            .extensions()
            .get::<crate::leader_forward::NotRunMark>()
            .is_some());
        assert!(!response
            .headers()
            .contains_key(crate::leader_forward::NOT_RUN_HEADER));
        // On the port, never.
        let mut response = Response::builder().status(503).body(Body::empty()).unwrap();
        assert!(!mark_not_run(
            &mut response,
            WORKERD_DATA_BUSY,
            false,
            LeadershipRole::Leader
        ));
        assert!(response
            .extensions()
            .get::<crate::leader_forward::NotRunMark>()
            .is_none());
        // A data error while still the leader is not `not run` unless it
        // is `WORKERD_DATA_BUSY`.
        let mut response = Response::builder().status(409).body(Body::empty()).unwrap();
        assert!(!mark_not_run(
            &mut response,
            WORKERD_DATA_OTHER_VERSION,
            true,
            LeadershipRole::Leader
        ));
        assert!(mark_not_run(
            &mut response,
            WORKERD_DATA_OTHER_VERSION,
            true,
            LeadershipRole::Stopping
        ));
        // An error a process may have run is never marked.
        let mut response = Response::builder().status(500).body(Body::empty()).unwrap();
        assert!(!mark_not_run(
            &mut response,
            "WORKERD_IO",
            true,
            LeadershipRole::Stopping
        ));
    }

    #[test]
    fn forwarded_prefix_is_normalized_and_charset_checked() {
        assert_eq!(normalized_forwarded_prefix("/apps"), Some("/apps".into()));
        assert_eq!(normalized_forwarded_prefix("/apps/"), Some("/apps".into()));
        assert_eq!(normalized_forwarded_prefix(" /apps "), Some("/apps".into()));
        assert_eq!(normalized_forwarded_prefix("/"), None);
        assert_eq!(normalized_forwarded_prefix(""), None);
        assert_eq!(normalized_forwarded_prefix("apps"), None);
        // The value lands inside served HTML: anything that could break out
        // of the <base href> attribute must be rejected, not escaped.
        assert_eq!(normalized_forwarded_prefix("/a\">x"), None);
        assert_eq!(normalized_forwarded_prefix("/../etc"), None);
    }

    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use edger_core::WorkerManifest;
    use edger_isolation::MockIsolate;
    use edger_worker::{IsolateFactory, PoolConfig};
    use tower::ServiceExt;

    use crate::auth::ControlAuth;

    #[cfg(feature = "otel")]
    use opentelemetry::propagation::Injector as _;

    struct StubFactory;
    impl IsolateFactory for StubFactory {
        fn create_isolate(
            &self,
            _worker_ref: &edger_core::WorkerRef,
        ) -> Box<dyn edger_core::Isolate> {
            Box::new(MockIsolate::new())
        }
    }

    fn pipeline_with_hello() -> OrchestratorState {
        pipeline_with_auth(ControlAuth::with_static_key("test-root"))
    }

    fn pipeline_with_auth(auth: ControlAuth) -> OrchestratorState {
        let mut index = ManifestIndex::new();
        index
            .insert(
                PathBuf::from("/workers/hello"),
                WorkerManifest {
                    name: "hello".into(),
                    version: Some("1.0.0".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let server = ServerState::new_unready();
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
        server.mark_ready(pool.clone());
        OrchestratorState {
            server,
            pool,
            index,
            auth,
        }
    }

    fn auth_header() -> (&'static str, &'static str) {
        ("authorization", "Bearer test-root")
    }

    #[cfg(feature = "otel")]
    #[test]
    fn worker_header_injector_replaces_existing_trace_context() {
        let mut headers = vec![("TraceParent".into(), "stale".into())];
        WorkerHeaderInjector(&mut headers).set(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
        );

        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "TraceParent");
        assert_eq!(
            headers[0].1,
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );
    }

    #[tokio::test]
    async fn health_via_pipeline_does_not_hit_worker() {
        let state = pipeline_with_hello();
        let app = build_pipeline(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn worker_request_dispatches_to_pool_mock() {
        let state = pipeline_with_hello();
        let app = build_pipeline(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/hello")
                    .header(auth_header().0, auth_header().1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("fetch:GET /"));
    }

    #[tokio::test]
    async fn worker_request_preserves_query_after_path_rewrite() {
        let state = pipeline_with_hello();
        let app = build_pipeline(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/hello?name=Alice")
                    .header(auth_header().0, auth_header().1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("fetch:GET /?name=Alice"));
    }

    #[tokio::test]
    async fn admin_session_is_open_when_no_root_key_source_exists() {
        let app = build_pipeline(pipeline_with_auth(ControlAuth::new(Default::default())));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["principal"]["isRoot"], true);
    }

    #[tokio::test]
    async fn admin_workers_requires_configured_root_key() {
        let app = build_pipeline(pipeline_with_hello());
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/workers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let wrong = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/admin/workers")
                    .header("x-api-key", "wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let ok = app
            .oneshot(
                Request::builder()
                    .uri("/api/admin/workers")
                    .header("x-api-key", "test-root")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn weighted_homepage_dispatch_uses_the_cohort_version() {
        let _plane_lock = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        for (directory, version) in [("v1", "1.0.0"), ("v2", "2.0.0")] {
            let dir = root.path().join(directory);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("manifest.yaml"),
                format!(
                    "name: app\nversion: '{version}'\nentrypoint: index.ts\nkind: fetch\nbase: /\n"
                ),
            )
            .unwrap();
            std::fs::write(
                dir.join("index.ts"),
                "export default () => new Response('ok')",
            )
            .unwrap();
        }
        let index =
            crate::load_manifests_from_roots(&[], None, &[root.path().to_path_buf()]).unwrap();
        let policy = crate::parse_routing_policy(
            br#"{"name":"app","tenantAccess":{"mode":"public"},"traffic":{"versions":[{"version":"1.0.0","weight":100}]}}"#,
        )
        .unwrap();
        crate::persist_routing_policy(&index, &policy).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None));

        struct Rec(Arc<std::sync::Mutex<Option<String>>>);
        impl IsolateFactory for Rec {
            fn create_isolate(
                &self,
                worker_ref: &edger_core::WorkerRef,
            ) -> Box<dyn edger_core::Isolate> {
                *self.0.lock().unwrap() = Some(worker_ref.version.clone());
                Box::new(MockIsolate::new())
            }
        }

        let server = ServerState::new_unready();
        server.enable_weighted_routing();
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Rec(seen.clone())));
        server.mark_ready(pool.clone());
        let state = OrchestratorState {
            server,
            pool,
            index,
            auth: ControlAuth::with_static_key("root-key"),
        };
        assert_eq!(state.index.homepage().unwrap().version, "2.0.0");
        let response = handle_request(
            &state,
            Request::builder().uri("/").body(Body::empty()).unwrap(),
            "req-home".into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().as_deref(), Some("1.0.0"));
        assert!(response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|value| value.to_str().unwrap_or("").starts_with("edger_cohort=")));
        assert_eq!(state.index.default_version("app"), None);
    }

    // EDG-27/EDG-31 (emenda 3): the rule is decided by the version that will
    // actually receive the dispatch, for a public origin that did not arrive
    // on the worker's own host (nominal, homepage fallback and plugin base
    // share it). The refusal is the typed `PrepareWorkerError::AliasRefusal`:
    // on a plugin base the pipeline re-resolves the original path excluding
    // the base (the router's own answer is the response), and on the nominal
    // and homepage routes it is converted into the absence error
    // (`route_absence_error`).
    fn hosted_ref(name_route: bool, hosts: Vec<&str>) -> WorkerRef {
        let manifest = WorkerManifest {
            name: "hosted".into(),
            version: Some("1.0.0".into()),
            hosts: hosts.into_iter().map(String::from).collect(),
            name_route,
            ..Default::default()
        };
        edger_core::create_worker_ref(std::path::PathBuf::from("/w/hosted"), manifest).unwrap()
    }

    #[test]
    fn data_plane_route_refusal_is_the_typed_signal_and_the_nominal_absence_keeps_its_shape() {
        let worker = hosted_ref(false, vec!["app.example.test"]);
        let err = require_data_plane_route_allowed(&worker, false, false).unwrap_err();
        assert!(
            matches!(err, PrepareWorkerError::AliasRefusal),
            "a recusa é o sinal tipado, não um erro client-facing"
        );
        // A rota por nome continua respondendo a forma de ausência.
        let absence = route_absence_error("hosted");
        assert_eq!(absence.code, "NOT_FOUND");
        assert_eq!(absence.message, "worker not found: hosted");
    }

    #[test]
    fn data_plane_route_refusal_on_a_plugin_base_is_the_typed_fallthrough_signal() {
        // EDG-31 (emenda 3): a base de plugin NÃO imita mais a ausência — a
        // recusa é o sinal tipado `AliasRefusal`, e o pipeline resolve o
        // caminho original de novo pelo router excluindo a base (a resposta
        // é a do próprio router sem a base: a próxima base, a rota por
        // nome, a homepage ou sua ausência, o sinal `HOMEPAGE`,
        // `PARSE_ERROR`…). A equivalência por construção é coberta pelos
        // testes de integração (name_route_hosts / tenant_routing).
        let worker = hosted_ref(false, vec!["app.example.test"]);
        let err = require_data_plane_route_allowed(&worker, false, false).unwrap_err();
        assert!(matches!(err, PrepareWorkerError::AliasRefusal));
    }

    #[test]
    fn data_plane_route_refusal_on_the_homepage_keeps_the_unconfigured_absence_shape() {
        // EDG-31 (F2): the homepage route answers the same message as an
        // unconfigured homepage — without the worker's real name. (EDG-220)
        // The shape is decided by the router and rides the route: the
        // pipeline never synthesizes it.
        let worker = hosted_ref(false, vec!["app.example.test"]);
        let err = require_data_plane_route_allowed(&worker, false, false).unwrap_err();
        assert!(matches!(err, PrepareWorkerError::AliasRefusal));
        let mut index = ManifestIndex::new();
        index
            .insert(
                PathBuf::from("/w/hosted"),
                WorkerManifest {
                    name: "hosted".into(),
                    version: Some("1.0.0".into()),
                    base: Some("/".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let route = crate::router::resolve_route("//", None, &index).unwrap();
        match route {
            ResolvedRoute::HomepageFallback {
                worker, absence, ..
            } => {
                assert_eq!(worker.name, "hosted");
                assert_eq!(absence.code, "NOT_FOUND");
                assert_eq!(absence.message, "no homepage configured");
            }
            other => panic!("expected homepage fallback, got {other:?}"),
        }
    }

    #[test]
    fn data_plane_route_open_with_opt_in() {
        let worker = hosted_ref(true, vec!["app.example.test"]);
        assert!(require_data_plane_route_allowed(&worker, false, false).is_ok());
    }

    #[test]
    fn data_plane_route_open_for_internal_dispatch() {
        let worker = hosted_ref(false, vec!["app.example.test"]);
        assert!(require_data_plane_route_allowed(&worker, true, false).is_ok());
    }

    #[test]
    fn data_plane_route_open_on_own_host() {
        let worker = hosted_ref(false, vec!["app.example.test"]);
        assert!(require_data_plane_route_allowed(&worker, false, true).is_ok());
    }

    #[test]
    fn data_plane_route_unaffected_without_hosts() {
        let worker = hosted_ref(false, Vec::new());
        assert!(require_data_plane_route_allowed(&worker, false, false).is_ok());
    }

    // EDG-33: the absolute `request.url` of a vhost dispatch — scheme,
    // port, query and encoded path.
    #[test]
    fn owned_host_uri_uses_https_when_the_first_forwarded_proto_is_https() {
        assert_eq!(
            owned_host_uri("/probe?q=1", "app.example", Some("https")),
            "https://app.example/probe?q=1"
        );
        // Case-insensitive.
        assert_eq!(
            owned_host_uri("/probe?q=1", "app.example", Some("HTTPS")),
            "https://app.example/probe?q=1"
        );
        // The FIRST value of the list decides; surrounding OWS is ignorable.
        assert_eq!(
            owned_host_uri("/probe?q=1", "app.example", Some("https, http")),
            "https://app.example/probe?q=1"
        );
        assert_eq!(
            owned_host_uri("/probe?q=1", "app.example", Some(" https , http")),
            "https://app.example/probe?q=1"
        );
    }

    #[test]
    fn owned_host_uri_uses_http_for_any_other_forwarded_proto() {
        for value in ["http", "javascript", "wss", "http, https", " ", ""] {
            assert_eq!(
                owned_host_uri("/probe?q=1", "app.example", Some(value)),
                "http://app.example/probe?q=1",
                "value {value:?}"
            );
        }
        // Header absent: http.
        assert_eq!(
            owned_host_uri("/probe?q=1", "app.example", None),
            "http://app.example/probe?q=1"
        );
    }

    #[test]
    fn owned_host_uri_keeps_the_port_and_encoded_path_and_query() {
        assert_eq!(
            owned_host_uri(
                "/a%20b/c%2Fd?x=1&y=%C3%A9",
                "app.example:8443",
                Some("https")
            ),
            "https://app.example:8443/a%20b/c%2Fd?x=1&y=%C3%A9"
        );
        assert_eq!(
            owned_host_uri("/", "app.example", None),
            "http://app.example/"
        );
        assert_eq!(
            owned_host_uri("/probe", "app.example:80", Some("javascript")),
            "http://app.example:80/probe"
        );
    }

    // (EDG-33) The real origin crosses the isolate boundary ONLY for the
    // kinds that understand an absolute `request.url`: the process backend
    // (fetch, routes, fullstack — the harness and the CLI bridge pass a
    // scheme-bearing uri through to the worker's `new Request`) and the
    // fullstack glue, which strips the authority before matching. Static
    // SPA and WASM read `SerializedRequest.uri` as a worker-relative path
    // and keep the relative form. This pins the decision set to the core
    // vocabulary predicate the dispatch gates on.
    #[test]
    fn edg33_real_origin_goes_only_to_process_backend_kinds() {
        assert!(ExecutionKind::FetchHandler.uses_process_backend());
        assert!(ExecutionKind::RoutesTable.uses_process_backend());
        assert!(ExecutionKind::Fullstack {
            adapter: "hono".into()
        }
        .uses_process_backend());
        assert!(!ExecutionKind::StaticSpa { inject_base: true }.uses_process_backend());
        assert!(!ExecutionKind::StaticSpa { inject_base: false }.uses_process_backend());
        assert!(!ExecutionKind::WasmModule { entry: None }.uses_process_backend());
        assert!(!ExecutionKind::WasmModule {
            entry: Some("a.wasm".into())
        }
        .uses_process_backend());
    }

    fn state_with_hosted_worker_in(
        dir: std::path::PathBuf,
        manifest: WorkerManifest,
    ) -> OrchestratorState {
        let mut index = ManifestIndex::new();
        index.insert(dir, manifest).unwrap();
        let server = ServerState::new_unready();
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
        server.mark_ready(pool.clone());
        OrchestratorState {
            server,
            pool,
            index,
            auth: ControlAuth::with_static_key("test-root"),
        }
    }

    // (EDG-33) A static-spa worker served on its OWN host (vhost routing)
    // keeps the RELATIVE uri: static-spa dispatch never reaches the isolate
    // — the pool serves it through the Rust-side resolver, which reads
    // `SerializedRequest.uri` as a worker-relative path — so an existing
    // asset resolves to its OWN content instead of the absolute vhost uri
    // falling through to the shell. Real file layout (two small files), no
    // marker isolate: the isolate would be asserting on a consumer that is
    // not even in this dispatch path.
    #[tokio::test]
    async fn static_spa_on_its_own_host_keeps_the_relative_uri() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            "<html><body>SHELL-MARKER</body></html>",
        )
        .unwrap();
        std::fs::write(dir.path().join("app.js"), "console.log(\"ASSET-MARKER\");").unwrap();
        let state = state_with_hosted_worker_in(
            dir.path().to_path_buf(),
            WorkerManifest {
                name: "site".into(),
                version: Some("1.0.0".into()),
                hosts: vec!["site.example.test".into()],
                kind: Some("static".into()),
                entrypoint: Some("index.html".into()),
                ..Default::default()
            },
        );
        let app = build_pipeline(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("https://site.example.test/app.js")
                    .header(auth_header().0, auth_header().1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        // The existing asset answers with its own content, never the shell:
        // the resolver only finds `app.js` when the uri is worker-relative.
        assert_eq!(body, "console.log(\"ASSET-MARKER\");");
        assert!(!body.contains("SHELL-MARKER"));
    }

    // (EDG-33) Same decision for WASM: the module keeps the RELATIVE uri.
    #[tokio::test]
    async fn wasm_on_its_own_host_keeps_the_relative_uri() {
        let state = state_with_hosted_worker_in(
            PathBuf::from("/workers/wapp"),
            WorkerManifest {
                name: "wapp".into(),
                version: Some("1.0.0".into()),
                hosts: vec!["wapp.example.test".into()],
                kind: Some("wasm".into()),
                entrypoint: Some("app.wasm".into()),
                ..Default::default()
            },
        );
        let app = build_pipeline(state);
        let res = app
            .oneshot(
                Request::builder()
                    .uri("https://wapp.example.test/ping")
                    .header(auth_header().0, auth_header().1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        // The marker isolate echoes `wasm:METHOD URI`: the uri must be the
        // worker-relative one.
        assert!(body.contains("wasm:GET /ping"), "got: {body}");
        assert!(!body.contains("wapp.example.test"), "got: {body}");
    }
}
