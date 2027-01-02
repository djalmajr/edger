//! HTTP server — health/readiness probes and request tracing (story 05.01).

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use axum::{Json, Router};
use edger_worker::WorkerPool;
use serde_json::json;
use tower_http::trace::TraceLayer;
use tracing::info;
use uuid::Uuid;

use crate::compression::CompressionConfig;
use crate::cron::CronMetrics;
use crate::metrics::{
    cron_metrics_prometheus, http_metrics_prometheus, leadership_metrics_prometheus,
    pool_metrics_prometheus, stream_detach_metrics_prometheus, tenant_routing_metrics_prometheus,
    CompressionMetrics, HttpMetrics, TenantRoutingMetrics,
};

/// Listener configuration (addr from `PORT` env in the binary).
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub addr: SocketAddr,
}

impl ServerConfig {
    /// Build the listener config from an explicit IP (e.g. `EDGER_BIND`) and port.
    pub fn from_bind(ip: IpAddr, port: u16) -> Self {
        Self {
            addr: SocketAddr::new(ip, port),
        }
    }
}

/// Serviço SQLD gerenciado + origem de dados do host, registrados juntos no
/// boot. Nunca lidos de env/arquivo por request.
struct SqldManagedHost {
    service: Arc<crate::sqld_provision::SqldProvisionService>,
    data_origin: String,
}

struct ServerStateInner {
    ready: AtomicBool,
    tenant_routing_enabled: AtomicBool,
    weighted_routing_enabled: AtomicBool,
    pool: std::sync::RwLock<Option<WorkerPool>>,
    tenant_identity: std::sync::RwLock<Option<crate::tenant_identity::TenantIdentityClient>>,
    cron_metrics: CronMetrics,
    http_metrics: HttpMetrics,
    tenant_routing_metrics: TenantRoutingMetrics,
    /// Data-plane compression settings (EDG-6). Set once before
    /// `build_pipeline` (first call wins); read at pipeline assembly.
    compression_config: std::sync::OnceLock<CompressionConfig>,
    /// (EDG-98) Turn off older versions when the default changes.
    auto_disable_old_versions: std::sync::OnceLock<bool>,
    keep_versions: std::sync::OnceLock<u32>,
    /// Compression byte counters (EDG-6): shared by the pipeline layers and
    /// rendered by `/metrics`.
    compression_metrics: CompressionMetrics,
    operational_events: crate::observability::OperationalStore,
    worker_errors: crate::worker_errors::WorkerErrorLog,
    /// Process-wide stream-detach budget (multiproc backend only): its
    /// `StreamDetachStats` snapshot feeds the `/metrics` block. `None` when
    /// the backend does not run the multiproc detach pipeline — the block
    /// stays absent.
    detach_budget: std::sync::OnceLock<std::sync::Arc<edger_isolation::StreamDetachBudget>>,
    /// Cofre de segredos de app (EDG-38): registro no boot (uma vez). As
    /// rotas de admin lêem o valor por aqui; `None` = instância sem
    /// `EDGER_SECRETS_KEY_FILE` (as rotas respondem 503
    /// `SECRETS_UNAVAILABLE`).
    app_secrets: std::sync::OnceLock<std::sync::Arc<crate::app_secrets::AppSecretVault>>,
    /// (EDG-221) Histórico de mudanças de cada app: registro no boot (uma
    /// vez). O arquivo nasce com a primeira escrita, não no boot. `None` =
    /// instância de biblioteca sem binário: as rotas de leitura respondem o
    /// histórico vazio e as de escrita nada registram (a mudança acontece).
    deployments: std::sync::OnceLock<std::sync::Arc<crate::deployments::DeploymentStore>>,
    /// Serviço host de banco SQLD gerenciado (EDG-54) e a origem de dados
    /// normalizada do host: registro no boot (uma vez). `None` = serviço
    /// desconfigurado (as rotas de banco respondem 503 `SQLD_UNAVAILABLE`).
    sqld_managed: std::sync::OnceLock<SqldManagedHost>,
    /// Contadores do guarda de saída (EDG-38): registro no boot (uma vez).
    /// `None` = nenhum guarda configurado; o `/metrics` sai sem as linhas
    /// `edger_egress_*`.
    egress_metrics: std::sync::OnceLock<crate::metrics::EgressMetrics>,
    /// Broker SSE do host (EDG-55): registro no boot (uma vez). `None` =
    /// broker desligado: as rotas `subscribe` respondem 503
    /// `SSE_UNAVAILABLE`, as rotas `publish` descartam as diretivas e o
    /// `/metrics` sai sem as linhas `edger_sse_*`.
    sse_broker: std::sync::OnceLock<std::sync::Arc<crate::sse_broker::SseBroker>>,
    /// (EDG-216) The WebSockets of the apps, with the limits of the first use.
    web_sockets: std::sync::OnceLock<std::sync::Arc<crate::websocket::WebSockets>>,
    /// (EDG-153) The data of the apps on workerd. `None` with another engine.
    data_folders: std::sync::OnceLock<crate::workerd_data::DataFolders>,
    /// (EDG-163) The engine itself, for the operations on those data.
    workerd: std::sync::OnceLock<std::sync::Arc<edger_isolation::workerd::WorkerdRuntime>>,
    /// (EDG-164) Only behind a guardian (`EDGER_SPARE=on`).
    instance: std::sync::OnceLock<crate::instance::InstanceLink>,
    /// (EDG-115) Whether this instance may change the shared state.
    leadership: crate::leadership::Leadership,
    /// (EDG-136) When each version last had a refused script recorded.
    service_worker_refusals: crate::service_worker::RefusalLimit,
    /// (EDG-118) When a refused `Host` last had a line in the log.
    invalid_hosts: crate::request_host::InvalidHostLog,
    /// (EDG-218) The access statistics of the apps, off when the boot did
    /// not start the module.
    access_stats: std::sync::OnceLock<crate::access_stats::AccessStats>,
    /// (EDG-234) The leader socket next to the lock, when the engine is
    /// workerd; a standby forwards over it.
    leader_socket: std::sync::OnceLock<std::path::PathBuf>,
    /// (EDG-234) Forward counters, only with workerd.
    forward_metrics: std::sync::OnceLock<std::sync::Arc<crate::leader_forward::ForwardMetrics>>,
}

/// Shared application state for health/readiness and future pipeline wiring.
#[derive(Clone)]
pub struct ServerState {
    inner: Arc<ServerStateInner>,
}

impl ServerState {
    pub fn new_unready() -> Self {
        Self {
            inner: Arc::new(ServerStateInner {
                ready: AtomicBool::new(false),
                tenant_routing_enabled: AtomicBool::new(false),
                weighted_routing_enabled: AtomicBool::new(false),
                pool: std::sync::RwLock::new(None),
                tenant_identity: std::sync::RwLock::new(None),
                cron_metrics: CronMetrics::default(),
                http_metrics: HttpMetrics::default(),
                tenant_routing_metrics: TenantRoutingMetrics::default(),
                compression_config: std::sync::OnceLock::new(),
                auto_disable_old_versions: std::sync::OnceLock::new(),
                keep_versions: std::sync::OnceLock::new(),
                compression_metrics: CompressionMetrics::default(),
                operational_events: crate::observability::OperationalStore::default(),
                worker_errors: crate::worker_errors::WorkerErrorLog::default(),
                detach_budget: std::sync::OnceLock::new(),
                app_secrets: std::sync::OnceLock::new(),
                deployments: std::sync::OnceLock::new(),
                sqld_managed: std::sync::OnceLock::new(),
                egress_metrics: std::sync::OnceLock::new(),
                sse_broker: std::sync::OnceLock::new(),
                web_sockets: std::sync::OnceLock::new(),
                data_folders: std::sync::OnceLock::new(),
                workerd: std::sync::OnceLock::new(),
                instance: std::sync::OnceLock::new(),
                leadership: crate::leadership::Leadership::default(),
                service_worker_refusals: crate::service_worker::RefusalLimit::default(),
                invalid_hosts: crate::request_host::InvalidHostLog::default(),
                access_stats: std::sync::OnceLock::new(),
                leader_socket: std::sync::OnceLock::new(),
                forward_metrics: std::sync::OnceLock::new(),
            }),
        }
    }

    pub fn mark_ready(&self, pool: WorkerPool) {
        *self.inner.pool.write().expect("pool lock") = Some(pool);
        self.inner.ready.store(true, Ordering::SeqCst);
    }

    /// Register the process-wide stream-detach budget (multiproc backend
    /// only). Setting it twice is a no-op: the first budget wins.
    pub fn set_stream_detach_budget(
        &self,
        budget: std::sync::Arc<edger_isolation::StreamDetachBudget>,
    ) {
        let _ = self.inner.detach_budget.set(budget);
    }

    /// Snapshot of the stream-detach counters, or `None` when the backend
    /// does not run the multiproc detach pipeline (the `/metrics` block is
    /// then omitted).
    pub fn stream_detach_stats(&self) -> Option<edger_isolation::StreamDetachStats> {
        self.inner.detach_budget.get().map(|budget| budget.stats())
    }

    /// Registra os contadores do guarda de saída (EDG-38), para o `/metrics`
    /// (`edger_egress_*`). Definido no boot, uma vez; definir duas vezes é
    /// no-op (a primeira chamada vence).
    pub fn set_egress_metrics(&self, metrics: crate::metrics::EgressMetrics) {
        let _ = self.inner.egress_metrics.set(metrics);
    }

    /// As linhas Prometheus do guarda de saída, ou `None` quando nenhum
    /// guarda foi registrado (o `/metrics` fica como era, sem linha do
    /// guarda). Os dois renderizadores do `/metrics` leem por aqui.
    pub fn egress_metrics_prometheus(&self) -> Option<String> {
        self.inner
            .egress_metrics
            .get()
            .map(crate::metrics::egress_metrics_prometheus)
    }

    /// (EDG-164) Set once, at boot.
    pub fn set_instance(&self, link: crate::instance::InstanceLink) {
        let _ = self.inner.instance.set(link);
    }

    /// Nothing without a guardian.
    pub(crate) fn spare_metrics_prometheus(&self) -> String {
        self.inner.instance.get().map_or_else(String::new, |link| {
            crate::metrics::spare_metrics_prometheus(link.spare_ready())
        })
    }

    /// (EDG-153) Set once, at boot.
    pub fn set_data_folders(&self, folders: crate::workerd_data::DataFolders) {
        let _ = self.inner.data_folders.set(folders);
    }

    pub fn data_folders(&self) -> Option<&crate::workerd_data::DataFolders> {
        self.inner.data_folders.get()
    }

    /// (EDG-163) Set once, at boot, only with that engine.
    pub fn set_workerd(&self, runtime: std::sync::Arc<edger_isolation::workerd::WorkerdRuntime>) {
        let _ = self.inner.workerd.set(runtime);
    }

    pub(crate) fn workerd(
        &self,
    ) -> Option<&std::sync::Arc<edger_isolation::workerd::WorkerdRuntime>> {
        self.inner.workerd.get()
    }

    /// The `edger_workerd_data_*` lines, only with workerd.
    pub(crate) fn data_metrics_prometheus(&self) -> Option<String> {
        self.data_folders()
            .map(|folders| crate::metrics::data_metrics_prometheus(&folders.measures()))
    }

    /// Registra o broker SSE do host (EDG-55). Definido no boot, uma vez;
    /// definir duas vezes é no-op (a primeira chamada vence).
    pub fn set_sse_broker(&self, broker: std::sync::Arc<crate::sse_broker::SseBroker>) {
        let _ = self.inner.sse_broker.set(broker);
    }

    /// O broker SSE registrado, ou `None` (broker desligado).
    pub fn sse_broker(&self) -> Option<std::sync::Arc<crate::sse_broker::SseBroker>> {
        self.inner.sse_broker.get().cloned()
    }

    pub fn web_sockets(&self) -> &std::sync::Arc<crate::websocket::WebSockets> {
        self.inner.web_sockets.get_or_init(|| {
            crate::websocket::WebSockets::new(crate::websocket::WebSocketLimits::from_env())
        })
    }

    /// (EDG-218) Registra as estatísticas de acesso (uma vez; a segunda
    /// chamada é no-op).
    pub fn set_access_stats(&self, stats: crate::access_stats::AccessStats) {
        let _ = self.inner.access_stats.set(stats);
    }

    /// As estatísticas de acesso, ou `None` (módulo desligado).
    pub fn access_stats(&self) -> Option<crate::access_stats::AccessStats> {
        self.inner.access_stats.get().cloned()
    }

    /// (EDG-234) Set once, at boot, only with workerd.
    pub fn set_leader_socket(&self, path: std::path::PathBuf) {
        let _ = self.inner.leader_socket.set(path);
    }

    pub fn leader_socket(&self) -> Option<std::path::PathBuf> {
        self.inner.leader_socket.get().cloned()
    }

    /// (EDG-234) Set once, at boot, only with workerd.
    pub fn set_forward_metrics(
        &self,
        metrics: std::sync::Arc<crate::leader_forward::ForwardMetrics>,
    ) {
        let _ = self.inner.forward_metrics.set(metrics);
    }

    pub fn forward_metrics(&self) -> Option<std::sync::Arc<crate::leader_forward::ForwardMetrics>> {
        self.inner.forward_metrics.get().cloned()
    }

    pub(crate) fn forward_metrics_prometheus(&self) -> Option<String> {
        self.forward_metrics()
            .map(|metrics| metrics.prometheus())
            .filter(|text| !text.is_empty())
    }

    /// As linhas Prometheus `edger_sse_*`, ou `None` sem broker. Os dois
    /// renderizadores do `/metrics` leem por aqui.
    pub fn sse_metrics_prometheus(&self) -> Option<String> {
        self.inner
            .sse_broker
            .get()
            .map(|broker| crate::metrics::sse_metrics_prometheus(&broker.snapshot()))
    }

    /// Registra o cofre de segredos de app (EDG-38). Definido no boot, uma
    /// vez; definir duas vezes é no-op (a primeira chamada vence).
    pub fn set_app_secrets(&self, vault: std::sync::Arc<crate::app_secrets::AppSecretVault>) {
        let _ = self.inner.app_secrets.set(vault);
    }

    /// O cofre de segredos de app, quando registrado no boot (`None` quando
    /// a instância subiu sem `EDGER_SECRETS_KEY_FILE`). As rotas de admin e
    /// o resolvedor de injeção no spawn leem por aqui.
    pub fn app_secrets(&self) -> Option<&std::sync::Arc<crate::app_secrets::AppSecretVault>> {
        self.inner.app_secrets.get()
    }

    /// Registra o store do histórico de deploy (EDG-221). Definido no boot,
    /// uma vez; definir duas vezes é no-op (a primeira chamada vence).
    pub fn set_deployments(&self, store: std::sync::Arc<crate::deployments::DeploymentStore>) {
        let _ = self.inner.deployments.set(store);
    }

    /// O store do histórico de deploy, quando registrado (EDG-221). As
    /// rotas de escrita registram a mudança aqui; as de leitura página por
    /// aqui. `None` responde histórico vazio, nunca erro.
    pub fn deployments(&self) -> Option<&std::sync::Arc<crate::deployments::DeploymentStore>> {
        self.inner.deployments.get()
    }

    /// Registra o serviço SQLD gerenciado (EDG-54) e a origem de dados
    /// normalizada do host. Definido no boot, uma vez; definir duas vezes é
    /// no-op (a primeira chamada vence). Não constrói nem valida o serviço.
    pub fn set_sqld_managed(
        &self,
        service: Arc<crate::sqld_provision::SqldProvisionService>,
        data_origin: impl Into<String>,
    ) {
        let _ = self.inner.sqld_managed.set(SqldManagedHost {
            service,
            data_origin: data_origin.into(),
        });
    }

    /// O serviço SQLD gerenciado, quando registrado no boot.
    pub fn sqld_service(&self) -> Option<&Arc<crate::sqld_provision::SqldProvisionService>> {
        self.inner.sqld_managed.get().map(|host| &host.service)
    }

    /// A origem de dados normalizada do host (a mesma do serviço), quando
    /// registrado no boot.
    pub fn sqld_data_origin(&self) -> Option<&str> {
        self.inner
            .sqld_managed
            .get()
            .map(|host| host.data_origin.as_str())
    }

    pub fn set_tenant_identity_client(&self, client: crate::tenant_identity::TenantIdentityClient) {
        *self
            .inner
            .tenant_identity
            .write()
            .expect("tenant identity lock") = Some(client);
    }

    pub fn enable_tenant_routing(&self) {
        self.inner
            .tenant_routing_enabled
            .store(true, Ordering::SeqCst);
    }

    pub fn tenant_routing_enabled(&self) -> bool {
        self.inner.tenant_routing_enabled.load(Ordering::SeqCst)
    }

    pub fn enable_weighted_routing(&self) {
        self.inner
            .weighted_routing_enabled
            .store(true, Ordering::SeqCst);
    }

    pub fn weighted_routing_enabled(&self) -> bool {
        self.inner.weighted_routing_enabled.load(Ordering::SeqCst)
    }

    pub fn tenant_identity_client(&self) -> Option<crate::tenant_identity::TenantIdentityClient> {
        self.inner
            .tenant_identity
            .read()
            .expect("tenant identity lock")
            .clone()
    }

    pub fn is_ready(&self) -> bool {
        self.inner.ready.load(Ordering::SeqCst)
            && self.inner.pool.read().expect("pool lock").is_some()
    }

    pub fn shutdown_pool(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.inner
            .pool
            .read()
            .expect("pool lock")
            .as_ref()
            .and_then(|pool| pool.shutdown())
    }

    pub fn pool_metrics(&self) -> Option<edger_worker::PoolMetrics> {
        self.inner
            .pool
            .read()
            .expect("pool lock")
            .as_ref()
            .map(WorkerPool::get_metrics)
    }

    pub fn cron_metrics(&self) -> CronMetrics {
        self.inner.cron_metrics.clone()
    }

    pub fn http_metrics(&self) -> HttpMetrics {
        self.inner.http_metrics.clone()
    }

    /// Set the data-plane compression settings (EDG-6). Must be called
    /// BEFORE `build_pipeline`: the first call wins, later calls are
    /// ignored (the pipeline reads the snapshot once at assembly).
    pub fn set_compression_config(&self, config: CompressionConfig) {
        let _ = self.inner.compression_config.set(config);
    }

    /// The effective data-plane compression settings (EDG-6); the default
    /// config when `set_compression_config` was never called.
    pub fn compression_config(&self) -> CompressionConfig {
        self.inner
            .compression_config
            .get()
            .copied()
            .unwrap_or_default()
    }

    /// (EDG-98) Set whether a default-version change turns off the older
    /// versions of the app. Set once at boot; the first call wins.
    pub fn set_auto_disable_old_versions(&self, enabled: bool) {
        let _ = self.inner.auto_disable_old_versions.set(enabled);
    }

    /// (EDG-98) On unless `set_auto_disable_old_versions(false)` was called.
    pub fn auto_disable_old_versions(&self) -> bool {
        self.inner
            .auto_disable_old_versions
            .get()
            .copied()
            .unwrap_or(true)
    }

    /// (EDG-222) How many of the newest versions of an app stay when another one
    /// starts to answer. Set once at boot; the first call wins.
    pub fn set_keep_versions(&self, keep: u32) {
        let _ = self.inner.keep_versions.set(keep);
    }

    /// Zero, which keeps every version, unless `set_keep_versions` said more.
    pub fn keep_versions(&self) -> u32 {
        self.inner.keep_versions.get().copied().unwrap_or(0)
    }

    pub fn compression_metrics(&self) -> CompressionMetrics {
        self.inner.compression_metrics.clone()
    }

    pub fn tenant_routing_metrics(&self) -> TenantRoutingMetrics {
        self.inner.tenant_routing_metrics.clone()
    }

    pub fn worker_errors(&self) -> crate::worker_errors::WorkerErrorLog {
        self.inner.worker_errors.clone()
    }

    /// (EDG-115) The leader, unless the binary put this instance on standby.
    pub fn leadership(&self) -> crate::leadership::Leadership {
        self.inner.leadership.clone()
    }

    pub(crate) fn service_worker_refusals(&self) -> &crate::service_worker::RefusalLimit {
        &self.inner.service_worker_refusals
    }

    pub(crate) fn invalid_hosts(&self) -> &crate::request_host::InvalidHostLog {
        &self.inner.invalid_hosts
    }

    pub fn operational_events(&self) -> crate::observability::OperationalStore {
        self.inner.operational_events.clone()
    }
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn live() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "live" })))
}

async fn ready(State(state): State<ServerState>) -> impl IntoResponse {
    if state.is_ready() {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready" })),
        )
    }
}

async fn metrics(State(state): State<ServerState>) -> impl IntoResponse {
    let metrics = state.pool_metrics().unwrap_or_default();
    let mut body = pool_metrics_prometheus(&metrics);
    body.push_str(&leadership_metrics_prometheus(&state.leadership()));
    body.push_str(&state.spare_metrics_prometheus());
    body.push_str(&crate::metrics::log_metrics_prometheus());
    body.push_str(&crate::metrics::saved_output_metrics_prometheus(
        &state.operational_events(),
    ));
    body.push_str(&cron_metrics_prometheus(&state.cron_metrics()));
    body.push_str(&http_metrics_prometheus(&state.http_metrics()));
    body.push_str(&crate::metrics::compression_metrics_prometheus(
        &state.compression_metrics(),
    ));
    body.push_str(&tenant_routing_metrics_prometheus(
        &state.tenant_routing_metrics(),
    ));
    if let Some(stats) = state.stream_detach_stats() {
        body.push_str(&stream_detach_metrics_prometheus(&stats));
    }
    if let Some(egress) = state.egress_metrics_prometheus() {
        body.push_str(&egress);
    }
    if let Some(data) = state.data_metrics_prometheus() {
        body.push_str(&data);
    }
    if let Some(sse) = state.sse_metrics_prometheus() {
        body.push_str(&sse);
    }
    if let Some(forwarded) = state.forward_metrics_prometheus() {
        body.push_str(&forwarded);
    }
    body.push_str(&crate::metrics::websocket_metrics_prometheus(
        &state.web_sockets().counts(),
    ));
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

pub fn request_id_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

pub async fn request_id_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    let mut req = req;
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    if let Ok(value) = HeaderValue::from_str(&request_id) {
        req.headers_mut().insert("x-request-id", value.clone());
        let mut response = next.run(req).await;
        response.headers_mut().insert("x-request-id", value);
        response
    } else {
        next.run(req).await
    }
}

pub async fn request_metrics_middleware(
    State(state): State<ServerState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_string();
    let started = Instant::now();
    let response = next.run(req).await;
    state
        .http_metrics()
        .record(&method, response.status().as_u16(), started.elapsed());
    response
}

/// Build the axum router with health/readiness routes and tracing middleware.
pub fn router(state: ServerState) -> Router {
    let metrics_state = state.clone();
    Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/livez", get(live))
        .route("/metrics", get(metrics))
        .route("/ready", get(ready))
        .route("/readyz", get(ready))
        .layer(middleware::from_fn_with_state(
            metrics_state,
            request_metrics_middleware,
        ))
        .layer(middleware::from_fn(request_id_middleware))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Bind and serve until the shutdown signal resolves. `into_make_service_with_connect_info` expõe
/// o IP REAL da conexão (peer do listener) aos handlers como `ConnectInfo` —
/// é a única fonte de IP confiável: headers de cliente (`X-Forwarded-For`,
/// `X-Real-IP`) nunca são usados para rate limit de credencial.
pub async fn serve<S>(config: ServerConfig, app: Router, shutdown_signal: S) -> anyhow::Result<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    serve_on(config.addr, listener, app, shutdown_signal).await
}

/// Silence after which the system asks whether the client is still there, and
/// between two questions; how many go without an answer is of the system.
const KEEPALIVE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// [`serve`] on a port that is already open.
pub async fn serve_on<S>(
    addr: SocketAddr,
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown_signal: S,
) -> anyhow::Result<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    info!(config.addr = %addr, "edger listening");
    let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
    // (EDG-216) A client that vanished without a word would hold its WebSocket
    // for ever when the app has nothing to send.
    let listener = listener.tap_io(|connection| {
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(KEEPALIVE_AFTER)
            .with_interval(KEEPALIVE_INTERVAL);
        let socket = socket2::SockRef::from(&*connection);
        if let Err(err) = socket.set_tcp_keepalive(&keepalive) {
            tracing::debug!(error = %err, "TCP keepalive not set");
        }
    });
    axum::serve(listener, make_service)
        .with_graceful_shutdown(shutdown_signal)
        .await?;
    Ok(())
}

/// Parse `PORT` env (default 3000) for Buntime-compatible binding.
pub fn port_from_env() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000)
}

/// Parse the `EDGER_BIND` value into a listening IP (default `0.0.0.0`).
pub fn parse_bind_ip(value: Option<&str>) -> Result<std::net::IpAddr, String> {
    match value {
        Some(raw) if !raw.trim().is_empty() => raw.trim().parse().map_err(|_| {
            format!("EDGER_BIND must be an IP address such as 127.0.0.1 or 0.0.0.0, got {raw:?}")
        }),
        _ => Ok(IpAddr::from([0, 0, 0, 0])),
    }
}

/// Parse the `EDGER_BIND` value (raw env bytes) into a listening IP (default `0.0.0.0`).
/// Fails when the variable is set to bytes that are not valid UTF-8 text.
pub fn parse_bind_os(value: Option<&std::ffi::OsStr>) -> Result<IpAddr, String> {
    match value {
        None => parse_bind_ip(None),
        Some(v) => match v.to_str() {
            Some(s) => parse_bind_ip(Some(s)),
            None => Err(format!(
                "EDGER_BIND must be valid UTF-8 text with an IP address such as 127.0.0.1 or 0.0.0.0, got {v:?}"
            )),
        },
    }
}

/// Read the listening IP from the `EDGER_BIND` env (default `0.0.0.0`).
pub fn bind_ip_from_env() -> Result<IpAddr, String> {
    parse_bind_os(std::env::var_os("EDGER_BIND").as_deref())
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn unready_state_is_not_ready() {
        let state = ServerState::new_unready();
        assert!(!state.is_ready());
    }

    #[test]
    fn parse_bind_ip_defaults_to_wildcard() {
        let wildcard = IpAddr::from([0, 0, 0, 0]);
        assert_eq!(parse_bind_ip(None).unwrap(), wildcard);
        assert_eq!(parse_bind_ip(Some("")).unwrap(), wildcard);
        assert_eq!(parse_bind_ip(Some("  ")).unwrap(), wildcard);
    }

    #[test]
    fn parse_bind_ip_accepts_ipv4_and_ipv6() {
        assert_eq!(
            parse_bind_ip(Some("127.0.0.1")).unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            parse_bind_ip(Some("::1")).unwrap(),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            parse_bind_ip(Some(" 0.0.0.0 ")).unwrap(),
            IpAddr::from([0, 0, 0, 0])
        );
    }

    #[test]
    fn parse_bind_ip_rejects_hostnames() {
        let err = parse_bind_ip(Some("localhost")).unwrap_err();
        assert!(err.contains("EDGER_BIND"), "got: {err}");
        assert!(err.contains("localhost"), "got: {err}");
    }

    #[test]
    fn parse_bind_os_maps_none_to_wildcard() {
        assert_eq!(parse_bind_os(None).unwrap(), IpAddr::from([0, 0, 0, 0]));
    }

    #[test]
    fn parse_bind_os_accepts_utf8_ip() {
        assert_eq!(
            parse_bind_os(Some(std::ffi::OsStr::new("127.0.0.1"))).unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn parse_bind_ip_accepts_ipv6_unspecified() {
        assert_eq!(parse_bind_ip(Some("::")).unwrap(), IpAddr::from([0u16; 8]));
    }

    #[test]
    #[cfg(unix)]
    fn parse_bind_os_rejects_non_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let err = parse_bind_os(Some(std::ffi::OsStr::from_bytes(b"\xff"))).unwrap_err();
        assert!(err.contains("EDGER_BIND"), "got: {err}");
        assert!(err.contains("UTF-8"), "got: {err}");
    }

    #[test]
    fn from_bind_builds_socket_addr_from_ip_and_port() {
        let config = ServerConfig::from_bind("127.0.0.1".parse::<IpAddr>().unwrap(), 19080);
        assert_eq!(config.addr.to_string(), "127.0.0.1:19080");
    }
}
