//! Prometheus text exposition for edger runtime metrics.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use edger_isolation::StreamDetachStats;
use edger_worker::metrics::{WorkerGroupMetrics, WorkerHealthMetrics, WorkerProcessMetrics};
use edger_worker::{PoolMetrics, WorkerState, WorkerStats};
use serde::Serialize;

use crate::cron::CronMetrics;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsStatsResponse {
    pub pool: MetricsPoolStats,
    pub workers: Vec<MetricsWorkerStats>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsPoolStats {
    pub active_requests: u64,
    pub active_workers: usize,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub ephemeral_inflight: u64,
    pub ephemeral_queued: u64,
    pub ephemeral_rejected: u64,
    pub idle_workers: usize,
    pub request_duration_ms_last: u64,
    pub spawn_latency_ms_last: u64,
    pub spawn_latency_ms_p50: u64,
    pub terminated_total: u64,
    pub total_workers: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsWorkerStats {
    pub active_processes: usize,
    pub app: String,
    pub health: MetricsWorkerHealthStats,
    pub id: String,
    pub idle_processes: usize,
    pub max_processes: usize,
    pub name: String,
    pub namespace: Option<String>,
    pub processes: Vec<MetricsWorkerProcessStats>,
    pub queued: u64,
    pub recycle: MetricsWorkerRecycleStats,
    pub rejected_total: u64,
    pub request_duration_ms_last: u64,
    pub request_duration_ms_p95: u64,
    pub request_total: u64,
    pub requests: u32,
    /// Group-level dispatched requests by worker-side result
    /// (`ok` + `error`): survives instance recycling, unlike `requests`.
    pub requests_total: u64,
    pub state: &'static str,
    pub terminating_processes: usize,
    pub timeout_total: u64,
    pub total_processes: usize,
    pub unhealthy: bool,
    pub uptime_seconds: u64,
    pub version: String,
    pub wait_ms: u64,
    pub wait_ms_p50: u64,
    pub wait_ms_p95: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsWorkerHealthStats {
    pub consecutive_failures: u64,
    pub failure_count: u64,
    pub last_failure_at_ms: Option<u64>,
    pub last_failure_code: Option<String>,
    pub last_success_at_ms: Option<u64>,
    pub observed_at_ms: Option<u64>,
    pub sample_count: u64,
    pub status: &'static str,
    pub success_count: u64,
    pub window_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsWorkerProcessStats {
    pub id: String,
    pub requests: u32,
    pub state: &'static str,
    pub unhealthy: bool,
    pub uptime_seconds: u64,
    pub active_request: Option<MetricsWorkerActiveRequest>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsWorkerActiveRequest {
    pub request_id: String,
    pub age_ms: u64,
    pub streaming: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MetricsWorkerRecycleStats {
    pub error: u64,
    pub max_requests: u64,
    pub oom_shutdown: u64,
    pub ttl: u64,
}

#[derive(Clone, Debug, Default)]
pub struct HttpMetrics {
    inner: Arc<HttpMetricsInner>,
}

#[derive(Debug, Default)]
struct HttpMetricsInner {
    duration_ms_last: AtomicU64,
    requests: Mutex<BTreeMap<(String, u16), u64>>,
}

/// Low-cardinality tenant gate outcomes. Hostnames, slugs and tokens never
/// become metric labels.
#[derive(Clone, Debug, Default)]
pub struct TenantRoutingMetrics {
    inner: Arc<TenantRoutingMetricsInner>,
}

#[derive(Debug, Default)]
struct TenantRoutingMetricsInner {
    allowed: AtomicU64,
    denied: AtomicU64,
    unavailable: AtomicU64,
}

impl TenantRoutingMetrics {
    pub fn allowed(&self) {
        self.inner.allowed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn denied(&self) {
        self.inner.denied.fetch_add(1, Ordering::Relaxed);
    }

    pub fn unavailable(&self) {
        self.inner.unavailable.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn tenant_routing_metrics_prometheus(metrics: &TenantRoutingMetrics) -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_tenant_routing_allowed_total",
        "counter",
        "Requests admitted by tenant allowlist",
        metrics.inner.allowed.load(Ordering::Relaxed),
    );
    push_metric(
        &mut out,
        "edger_tenant_routing_denied_total",
        "counter",
        "Requests denied by missing or disallowed tenant identity",
        metrics.inner.denied.load(Ordering::Relaxed),
    );
    push_metric(
        &mut out,
        "edger_tenant_routing_unavailable_total",
        "counter",
        "Requests denied because tenant identity was unavailable",
        metrics.inner.unavailable.load(Ordering::Relaxed),
    );
    out
}

impl HttpMetrics {
    pub fn record(&self, method: &str, status: u16, duration: Duration) {
        self.inner
            .duration_ms_last
            .store(duration.as_millis() as u64, Ordering::Relaxed);
        let mut requests = self.inner.requests.lock().expect("http metrics lock");
        *requests
            .entry((method.to_ascii_uppercase(), status))
            .or_default() += 1;
    }

    pub fn duration_ms_last(&self) -> u64 {
        self.inner.duration_ms_last.load(Ordering::Relaxed)
    }

    fn request_counts(&self) -> Vec<((String, u16), u64)> {
        self.inner
            .requests
            .lock()
            .expect("http metrics lock")
            .iter()
            .map(|(key, count)| (key.clone(), *count))
            .collect()
    }
}

pub fn metrics_stats_response(
    metrics: &PoolMetrics,
    workers: &[WorkerStats],
) -> MetricsStatsResponse {
    let active_requests =
        (metrics.active_workers as u64).saturating_sub(metrics.idle_workers as u64);
    MetricsStatsResponse {
        pool: MetricsPoolStats {
            active_requests,
            active_workers: metrics.active_workers,
            cache_hits: metrics.cache_hits,
            cache_misses: metrics.cache_misses,
            ephemeral_inflight: metrics.ephemeral_inflight,
            ephemeral_queued: metrics.ephemeral_queued,
            ephemeral_rejected: metrics.ephemeral_rejected,
            idle_workers: metrics.idle_workers,
            request_duration_ms_last: metrics.request_duration_ms_last,
            spawn_latency_ms_last: metrics.spawn_latency_ms_last,
            spawn_latency_ms_p50: metrics.spawn_latency_ms_p50,
            terminated_total: metrics.terminated_total,
            total_workers: metrics.active_workers,
        },
        workers: metrics_worker_stats(metrics, workers),
    }
}

pub fn pool_metrics_prometheus(metrics: &PoolMetrics) -> String {
    let total_workers = metrics.active_workers as u64;
    let idle_workers = metrics.idle_workers as u64;
    let active_requests = total_workers.saturating_sub(idle_workers);

    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_pool_workers",
        "gauge",
        "Workers currently retained in the pool",
        total_workers,
    );
    push_metric(
        &mut out,
        "edger_pool_idle_workers",
        "gauge",
        "Workers currently idle in the pool",
        idle_workers,
    );
    push_metric(
        &mut out,
        "edger_pool_active_requests",
        "gauge",
        "Workers currently handling requests",
        active_requests,
    );
    push_metric(
        &mut out,
        "edger_pool_cache_hits_total",
        "counter",
        "Worker pool cache hits",
        metrics.cache_hits,
    );
    push_metric(
        &mut out,
        "edger_pool_cache_misses_total",
        "counter",
        "Worker pool cache misses",
        metrics.cache_misses,
    );
    push_metric(
        &mut out,
        "edger_pool_terminated_total",
        "counter",
        "Workers terminated since pool creation",
        metrics.terminated_total,
    );
    push_metric(
        &mut out,
        "edger_pool_spawn_latency_ms_last",
        "gauge",
        "Last observed worker spawn latency in milliseconds",
        metrics.spawn_latency_ms_last,
    );
    push_metric(
        &mut out,
        "edger_pool_spawn_latency_ms_p50",
        "gauge",
        "Median worker spawn latency from the recent in-process sample window",
        metrics.spawn_latency_ms_p50,
    );
    push_metric(
        &mut out,
        "edger_pool_request_duration_ms_last",
        "gauge",
        "Last observed worker request duration in milliseconds",
        metrics.request_duration_ms_last,
    );
    push_metric(
        &mut out,
        "edger_ephemeral_inflight",
        "gauge",
        "Ephemeral worker requests currently executing",
        metrics.ephemeral_inflight,
    );
    push_metric(
        &mut out,
        "edger_ephemeral_queued",
        "gauge",
        "Ephemeral worker requests waiting for a concurrency slot",
        metrics.ephemeral_queued,
    );
    push_metric(
        &mut out,
        "edger_ephemeral_rejected_total",
        "counter",
        "Ephemeral worker requests rejected because the queue was full",
        metrics.ephemeral_rejected,
    );
    push_worker_group_metrics(&mut out, &metrics.worker_groups);
    out
}

pub fn cron_metrics_prometheus(metrics: &CronMetrics) -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_cron_executions_total",
        "counter",
        "Cron job executions completed successfully",
        metrics.executions_total(),
    );
    push_metric(
        &mut out,
        "edger_cron_failures_total",
        "counter",
        "Cron job executions that failed dispatch or returned an error status",
        metrics.failures_total(),
    );
    // (EDG-34) The tracked-job gauges: the counters the scheduler's
    // supervisor publishes. Count-only by design — no worker, path or
    // schedule label (the operator sees identities in the admin listing).
    push_metric_header(
        &mut out,
        "edger_cron_jobs",
        "gauge",
        "Cron jobs the scheduler currently tracks, by state",
    );
    out.push_str("edger_cron_jobs{state=\"active\"} ");
    out.push_str(&metrics.active_jobs().to_string());
    out.push('\n');
    out.push_str("edger_cron_jobs{state=\"draining\"} ");
    out.push_str(&metrics.draining_jobs().to_string());
    out.push('\n');
    out.push('\n');
    out
}

/// (EDG-115) Whether this instance is the leader, and since when.
pub fn leadership_metrics_prometheus(leadership: &crate::leadership::Leadership) -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_leader",
        "gauge",
        "1 when this instance may change the shared state and runs the cron, 0 otherwise",
        u64::from(leadership.is_leader()),
    );
    push_metric(
        &mut out,
        "edger_leader_changed_timestamp_seconds",
        "gauge",
        "Unix time of the last leadership change of this instance, or of its start",
        leadership.changed_at_unix(),
    );
    out
}

/// (EDG-164) Only behind a guardian.
pub fn spare_metrics_prometheus(ready: bool) -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_spare_ready",
        "gauge",
        "1 when another process is loaded and can take the place of this one, 0 otherwise",
        u64::from(ready),
    );
    out
}

/// (EDG-123) Lines of the log that never reached the standard output.
pub fn log_metrics_prometheus() -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_log_dropped_lines_total",
        "counter",
        "Log lines dropped because the standard output did not take them",
        crate::log_writer::dropped_lines_total(),
    );
    out
}

/// (EDG-43) Only with the output of the apps kept on the volume.
pub fn saved_output_metrics_prometheus(events: &crate::observability::OperationalStore) -> String {
    let mut out = String::new();
    if let Some(saved) = events.saved_output() {
        push_metric(
            &mut out,
            "edger_saved_output_lost_lines_total",
            "counter",
            "Console lines of the apps that were not kept on the volume",
            saved.lost_lines_total(),
        );
    }
    out
}

pub fn http_metrics_prometheus(metrics: &HttpMetrics) -> String {
    let mut out = String::new();
    out.push_str("# HELP edger_http_requests_total HTTP requests handled by the orchestrator\n");
    out.push_str("# TYPE edger_http_requests_total counter\n");
    for ((method, status), count) in metrics.request_counts() {
        out.push_str("edger_http_requests_total{method=\"");
        out.push_str(&escape_label_value(&method));
        out.push_str("\",status=\"");
        out.push_str(&status.to_string());
        out.push_str("\"} ");
        out.push_str(&count.to_string());
        out.push('\n');
    }
    out.push('\n');
    push_metric(
        &mut out,
        "edger_http_request_duration_ms_last",
        "gauge",
        "Last observed HTTP request duration in milliseconds",
        metrics.duration_ms_last(),
    );
    out
}

/// Content-codings the data plane can deliver through the compression layer
/// (EDG-6 byte counters). The label set is fixed at two values — no
/// worker/route labels, to keep cardinality bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionEncoding {
    /// Brotli (`br`).
    Br,
    /// Gzip (`gzip`).
    Gzip,
}

impl CompressionEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            CompressionEncoding::Br => "br",
            CompressionEncoding::Gzip => "gzip",
        }
    }
}

/// Byte counters of the data-plane compression, per content-coding (EDG-6):
/// `*_in` counts the response bytes BEFORE compression, `*_out` the
/// compressed bytes delivered. Both are recorded when the compressed body
/// ends — including streaming (the encoder flushes per chunk) and abandoned
/// bodies (whatever passed is counted). Cloned handles share the same
/// counters, like `HttpMetrics`.
#[derive(Clone, Debug, Default)]
pub struct CompressionMetrics {
    inner: Arc<CompressionMetricsInner>,
}

#[derive(Debug, Default)]
struct CompressionMetricsInner {
    br_bytes_in: AtomicU64,
    br_bytes_out: AtomicU64,
    gzip_bytes_in: AtomicU64,
    gzip_bytes_out: AtomicU64,
}

impl CompressionMetrics {
    /// Record one completed compressed response (exactly once per response,
    /// fired by the drop of the final-body wrapper).
    pub fn add(&self, encoding: CompressionEncoding, bytes_in: u64, bytes_out: u64) {
        match encoding {
            CompressionEncoding::Br => {
                self.inner
                    .br_bytes_in
                    .fetch_add(bytes_in, Ordering::Relaxed);
                self.inner
                    .br_bytes_out
                    .fetch_add(bytes_out, Ordering::Relaxed);
            }
            CompressionEncoding::Gzip => {
                self.inner
                    .gzip_bytes_in
                    .fetch_add(bytes_in, Ordering::Relaxed);
                self.inner
                    .gzip_bytes_out
                    .fetch_add(bytes_out, Ordering::Relaxed);
            }
        }
    }

    pub fn br_bytes_in(&self) -> u64 {
        self.inner.br_bytes_in.load(Ordering::Relaxed)
    }

    pub fn br_bytes_out(&self) -> u64 {
        self.inner.br_bytes_out.load(Ordering::Relaxed)
    }

    pub fn gzip_bytes_in(&self) -> u64 {
        self.inner.gzip_bytes_in.load(Ordering::Relaxed)
    }

    pub fn gzip_bytes_out(&self) -> u64 {
        self.inner.gzip_bytes_out.load(Ordering::Relaxed)
    }
}

/// Prometheus rendering of the compression byte counters. Both label sets
/// are always present (even at zero) so the counters exist before the first
/// compressed response.
pub fn compression_metrics_prometheus(metrics: &CompressionMetrics) -> String {
    let mut out = String::new();
    push_metric_header(
        &mut out,
        "edger_http_compression_bytes_in_total",
        "counter",
        "Response bytes of compressed app responses before compression, by content-encoding",
    );
    out.push_str("edger_http_compression_bytes_in_total{encoding=\"br\"} ");
    out.push_str(&metrics.br_bytes_in().to_string());
    out.push('\n');
    out.push_str("edger_http_compression_bytes_in_total{encoding=\"gzip\"} ");
    out.push_str(&metrics.gzip_bytes_in().to_string());
    out.push('\n');
    out.push('\n');
    push_metric_header(
        &mut out,
        "edger_http_compression_bytes_out_total",
        "counter",
        "Compressed response bytes delivered to clients, by content-encoding",
    );
    out.push_str("edger_http_compression_bytes_out_total{encoding=\"br\"} ");
    out.push_str(&metrics.br_bytes_out().to_string());
    out.push('\n');
    out.push_str("edger_http_compression_bytes_out_total{encoding=\"gzip\"} ");
    out.push_str(&metrics.gzip_bytes_out().to_string());
    out.push('\n');
    out.push('\n');
    out
}

/// Per-worker egress guard counters (EDG-38): the request totals by outcome
/// (`ok` / `blocked` / `error` / `timeout` / `limit`, the same labels as the
/// `worker.egress` operational event outcome) and the upstream response body
/// bytes forwarded to the worker, for the life of the `edger` process.
/// Cloned handles share the same counters, like `HttpMetrics`.
#[derive(Clone, Debug, Default)]
pub struct EgressMetrics {
    inner: Arc<EgressMetricsInner>,
}

#[derive(Debug, Default)]
struct EgressMetricsInner {
    workers: Mutex<BTreeMap<String, EgressWorkerCounters>>,
}

#[derive(Clone, Debug, Default)]
struct EgressWorkerCounters {
    ok: u64,
    blocked: u64,
    error: u64,
    timeout: u64,
    limit: u64,
    response_bytes: u64,
}

impl EgressMetrics {
    /// Record one finished egress call (exactly once per request): the
    /// outcome label and the forwarded body bytes (zero for refusals).
    pub fn record(&self, worker: &str, outcome: &str, response_bytes: u64) {
        let mut guard = self
            .inner
            .workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = guard.entry(worker.to_string()).or_default();
        match outcome {
            "ok" => entry.ok = entry.ok.saturating_add(1),
            "blocked" => entry.blocked = entry.blocked.saturating_add(1),
            "error" => entry.error = entry.error.saturating_add(1),
            "timeout" => entry.timeout = entry.timeout.saturating_add(1),
            "limit" => entry.limit = entry.limit.saturating_add(1),
            _ => {}
        }
        entry.response_bytes = entry.response_bytes.saturating_add(response_bytes);
    }

    fn snapshot(&self) -> Vec<(String, EgressWorkerCounters)> {
        let guard = self
            .inner
            .workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// Prometheus rendering of the egress counters:
/// `edger_egress_requests_total{worker,outcome}` and
/// `edger_egress_response_bytes_total{worker}`. A worker appears after its
/// first egress call (all five outcome labels are emitted for it).
pub fn egress_metrics_prometheus(metrics: &EgressMetrics) -> String {
    let mut out = String::new();
    push_metric_header(
        &mut out,
        "edger_egress_requests_total",
        "counter",
        "Egress guard requests by worker and outcome: ok = a destination response was forwarded (any HTTP status), blocked = the guard's policy refused the request before dialing, error = an upstream or protocol failure, timeout = a guard timeout, limit = the per-version concurrency limit",
    );
    let workers = metrics.snapshot();
    for (worker, counters) in &workers {
        for (label, value) in [
            ("ok", counters.ok),
            ("blocked", counters.blocked),
            ("error", counters.error),
            ("timeout", counters.timeout),
            ("limit", counters.limit),
        ] {
            out.push_str("edger_egress_requests_total{worker=\"");
            out.push_str(&escape_label_value(worker));
            out.push_str("\",outcome=\"");
            out.push_str(label);
            out.push_str("\"} ");
            out.push_str(&value.to_string());
            out.push('\n');
        }
    }
    out.push('\n');
    push_metric_header(
        &mut out,
        "edger_egress_response_bytes_total",
        "counter",
        "Upstream response body bytes the egress guard streamed to the worker, by worker",
    );
    for (worker, counters) in &workers {
        out.push_str("edger_egress_response_bytes_total{worker=\"");
        out.push_str(&escape_label_value(worker));
        out.push_str("\"} ");
        out.push_str(&counters.response_bytes.to_string());
        out.push('\n');
    }
    out.push('\n');
    out
}

/// (EDG-216) The WebSockets of the apps, each one since its first.
pub fn websocket_metrics_prometheus(
    apps: &std::collections::BTreeMap<String, crate::websocket::WebSocketCounts>,
) -> String {
    use crate::websocket::WebSocketCounts;
    type Value = fn(&WebSocketCounts) -> u64;
    const LINES: [(&str, &str, &str, Value); 3] = [
        (
            "edger_websocket_connections",
            "gauge",
            "WebSockets open now, by worker",
            |counts| counts.open as u64,
        ),
        (
            "edger_websocket_accepted_total",
            "counter",
            "WebSockets that the app accepted, by worker",
            |counts| counts.accepted,
        ),
        (
            "edger_websocket_refused_total",
            "counter",
            "WebSockets refused for lack of room, by worker",
            |counts| counts.refused,
        ),
    ];
    let mut out = String::new();
    if apps.is_empty() {
        return out;
    }
    for (name, kind, help, value) in LINES {
        push_metric_header(&mut out, name, kind, help);
        for (worker, counts) in apps {
            let (worker, value) = (escape_label_value(worker), value(counts));
            out.push_str(&format!("{name}{{worker=\"{worker}\"}} {value}\n"));
        }
        out.push('\n');
    }
    out
}

/// Prometheus rendering of the SSE broker (EDG-55):
/// `edger_sse_connections{worker}` (gauge),
/// `edger_sse_events_published_total{worker}`,
/// `edger_sse_disconnects_total{worker,reason}` and
/// `edger_sse_rejected_total{worker,reason}`. A worker appears after its
/// first subscription attempt or publication, with every reason label.
pub fn sse_metrics_prometheus(stats: &crate::sse_broker::SseStats) -> String {
    let mut out = String::new();
    push_metric_header(
        &mut out,
        "edger_sse_connections",
        "gauge",
        "SSE connections held by the host, by worker (a slot is held from the subscription to the end of the connection)",
    );
    for (worker, counters) in &stats.workers {
        out.push_str("edger_sse_connections{worker=\"");
        out.push_str(&escape_label_value(worker));
        out.push_str("\"} ");
        out.push_str(&counters.connections.to_string());
        out.push('\n');
    }
    out.push('\n');
    push_metric_header(
        &mut out,
        "edger_sse_events_published_total",
        "counter",
        "SSE events published by guests, by worker (one per event, whatever the number of subscribers)",
    );
    for (worker, counters) in &stats.workers {
        out.push_str("edger_sse_events_published_total{worker=\"");
        out.push_str(&escape_label_value(worker));
        out.push_str("\"} ");
        out.push_str(&counters.published.to_string());
        out.push('\n');
    }
    out.push('\n');
    push_metric_header(
        &mut out,
        "edger_sse_disconnects_total",
        "counter",
        "SSE connections ended, by worker and reason: client = the connection was dropped, ttl = the subscription lifetime ended, lagged = the subscriber queue overflowed, shutdown = the host is stopping",
    );
    for (worker, counters) in &stats.workers {
        for (label, value) in [
            ("client", counters.disconnect_client),
            ("ttl", counters.disconnect_ttl),
            ("lagged", counters.disconnect_lagged),
            ("shutdown", counters.disconnect_shutdown),
        ] {
            out.push_str("edger_sse_disconnects_total{worker=\"");
            out.push_str(&escape_label_value(worker));
            out.push_str("\",reason=\"");
            out.push_str(label);
            out.push_str("\"} ");
            out.push_str(&value.to_string());
            out.push('\n');
        }
    }
    out.push('\n');
    push_metric_header(
        &mut out,
        "edger_sse_rejected_total",
        "counter",
        "SSE subscriptions refused, by worker and reason: capacity = the app or process ceiling is full, unavailable = the broker is disabled or shut down",
    );
    for (worker, counters) in &stats.workers {
        for (label, value) in [
            ("capacity", counters.rejected_capacity),
            ("unavailable", counters.rejected_unavailable),
        ] {
            out.push_str("edger_sse_rejected_total{worker=\"");
            out.push_str(&escape_label_value(worker));
            out.push_str("\",reason=\"");
            out.push_str(label);
            out.push_str("\"} ");
            out.push_str(&value.to_string());
            out.push('\n');
        }
    }
    out.push('\n');
    out
}

fn escape_label_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn metrics_worker_stats(metrics: &PoolMetrics, workers: &[WorkerStats]) -> Vec<MetricsWorkerStats> {
    if metrics.worker_groups.is_empty() {
        return workers
            .iter()
            .map(metrics_worker_stats_from_instance)
            .collect();
    }

    metrics
        .worker_groups
        .iter()
        .map(|group| metrics_worker_stats_from_group(group, workers))
        .collect()
}

fn metrics_worker_stats_from_group(
    group: &WorkerGroupMetrics,
    workers: &[WorkerStats],
) -> MetricsWorkerStats {
    let matching_worker = workers.iter().find(|worker| {
        worker.name == group.name
            && worker.version == group.version
            && worker.namespace == group.namespace
    });
    let requests = group
        .processes
        .iter()
        .map(|process| process.request_count)
        .sum();
    let uptime_seconds = group
        .processes
        .iter()
        .map(|process| process.uptime_seconds)
        .max()
        .unwrap_or(0);
    MetricsWorkerStats {
        active_processes: group.active_processes,
        app: format!("{}@{}", group.name, group.version),
        health: metrics_health_stats(&group.health),
        id: matching_worker
            .map(|worker| worker.worker_id.to_string())
            .unwrap_or_default(),
        idle_processes: group.idle_processes,
        max_processes: group.max_processes,
        name: group.name.clone(),
        namespace: group.namespace.clone(),
        processes: group.processes.iter().map(metrics_process_stats).collect(),
        queued: group.queued,
        recycle: MetricsWorkerRecycleStats {
            error: group.recycle_error_total,
            max_requests: group.recycle_max_requests_total,
            oom_shutdown: group.recycle_oom_shutdown_total,
            ttl: group.recycle_ttl_total,
        },
        rejected_total: group.rejected_total,
        request_duration_ms_last: group.request_duration_ms_last,
        request_duration_ms_p95: group.request_duration_ms_p95,
        request_total: group.request_total,
        requests,
        requests_total: group
            .requests_ok_total
            .saturating_add(group.requests_cancelled_total)
            .saturating_add(group.requests_error_total),
        state: worker_group_state_label(group),
        terminating_processes: group.terminating_processes,
        timeout_total: group.timeout_total,
        total_processes: group.total_processes,
        unhealthy: group.processes.iter().any(|process| process.unhealthy),
        uptime_seconds,
        version: group.version.clone(),
        wait_ms: group.wait_ms_last,
        wait_ms_p50: group.wait_ms_p50,
        wait_ms_p95: group.wait_ms_p95,
    }
}

fn metrics_worker_stats_from_instance(worker: &WorkerStats) -> MetricsWorkerStats {
    let process = WorkerProcessMetrics {
        id: worker.worker_id,
        request_count: worker.request_count,
        state: worker.state,
        unhealthy: worker.unhealthy,
        uptime_seconds: worker.uptime_seconds,
        active_request: None,
    };
    MetricsWorkerStats {
        active_processes: usize::from(worker.state == WorkerState::Active),
        app: worker.app.clone(),
        health: metrics_health_stats(&WorkerHealthMetrics::default()),
        id: worker.worker_id.to_string(),
        idle_processes: usize::from(worker.state == WorkerState::Idle),
        max_processes: 1,
        name: worker.name.clone(),
        namespace: worker.namespace.clone(),
        processes: vec![metrics_process_stats(&process)],
        queued: 0,
        recycle: MetricsWorkerRecycleStats::default(),
        rejected_total: 0,
        request_duration_ms_last: 0,
        request_duration_ms_p95: 0,
        request_total: worker.request_count as u64,
        requests: worker.request_count,
        requests_total: worker.request_count as u64,
        state: worker_state_label(worker.state),
        terminating_processes: usize::from(worker.state == WorkerState::Terminating),
        timeout_total: 0,
        total_processes: 1,
        unhealthy: worker.unhealthy,
        uptime_seconds: worker.uptime_seconds,
        version: worker.version.clone(),
        wait_ms: 0,
        wait_ms_p50: 0,
        wait_ms_p95: 0,
    }
}

fn metrics_health_stats(health: &WorkerHealthMetrics) -> MetricsWorkerHealthStats {
    MetricsWorkerHealthStats {
        consecutive_failures: health.consecutive_failures,
        failure_count: health.failure_count,
        last_failure_at_ms: health.last_failure_at_ms,
        last_failure_code: health.last_failure_code.clone(),
        last_success_at_ms: health.last_success_at_ms,
        observed_at_ms: health.observed_at_ms,
        sample_count: health.sample_count,
        status: health.status.label(),
        success_count: health.success_count,
        window_ms: health.window_ms,
    }
}

fn metrics_process_stats(process: &WorkerProcessMetrics) -> MetricsWorkerProcessStats {
    MetricsWorkerProcessStats {
        id: process.id.to_string(),
        requests: process.request_count,
        state: worker_state_label(process.state),
        unhealthy: process.unhealthy,
        uptime_seconds: process.uptime_seconds,
        active_request: process
            .active_request
            .as_ref()
            .map(|request| MetricsWorkerActiveRequest {
                request_id: request.request_id.clone(),
                age_ms: request.age_ms,
                streaming: request.streaming,
            }),
    }
}

fn worker_group_state_label(group: &WorkerGroupMetrics) -> &'static str {
    if group.active_processes > 0 {
        "active"
    } else if group.idle_processes > 0 && group.idle_processes == group.total_processes {
        "idle"
    } else if group.total_processes == 0 {
        "absent"
    } else if group
        .processes
        .iter()
        .any(|process| process.state == WorkerState::Terminating)
    {
        "terminating"
    } else {
        "ready"
    }
}

fn worker_state_label(state: WorkerState) -> &'static str {
    match state {
        WorkerState::Creating => "creating",
        WorkerState::Ready => "ready",
        WorkerState::Active => "active",
        WorkerState::Idle => "idle",
        WorkerState::Terminating => "terminating",
        WorkerState::Terminated => "terminated",
        WorkerState::EphemeralTerm => "ephemeralTerm",
    }
}

fn push_worker_group_metrics(out: &mut String, groups: &[WorkerGroupMetrics]) {
    if groups.is_empty() {
        return;
    }

    push_metric_header(
        out,
        "edger_worker_processes",
        "gauge",
        "Worker processes by state for each worker group",
    );
    for group in groups {
        push_worker_sample(
            out,
            "edger_worker_processes",
            group,
            &[("state", "total")],
            group.total_processes as u64,
        );
        push_worker_sample(
            out,
            "edger_worker_processes",
            group,
            &[("state", "active")],
            group.active_processes as u64,
        );
        push_worker_sample(
            out,
            "edger_worker_processes",
            group,
            &[("state", "idle")],
            group.idle_processes as u64,
        );
        push_worker_sample(
            out,
            "edger_worker_processes",
            group,
            &[("state", "terminating")],
            group.terminating_processes as u64,
        );
    }
    out.push('\n');

    push_worker_metric(
        out,
        "edger_worker_queue_depth",
        "gauge",
        "Persistent-worker requests currently waiting for this worker group",
        groups,
        |group| group.queued,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_enqueued_total",
        "counter",
        "Persistent-worker requests admitted into this worker group's wait queue",
        groups,
        |group| group.enqueued_total,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_rejected_total",
        "counter",
        "Persistent-worker requests rejected because this worker group's queue was full",
        groups,
        |group| group.rejected_total,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_timeout_total",
        "counter",
        "Persistent-worker requests that timed out waiting for this worker group",
        groups,
        |group| group.timeout_total,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_wait_ms_last",
        "gauge",
        "Last persistent-worker queue wait for this worker group in milliseconds",
        groups,
        |group| group.wait_ms_last,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_wait_ms_p50",
        "gauge",
        "Median persistent-worker queue wait from the recent in-process sample window",
        groups,
        |group| group.wait_ms_p50,
    );
    push_worker_metric(
        out,
        "edger_worker_queue_wait_ms_p95",
        "gauge",
        "95th percentile persistent-worker queue wait from the recent in-process sample window",
        groups,
        |group| group.wait_ms_p95,
    );

    push_metric_header(
        out,
        "edger_worker_recycle_total",
        "counter",
        "Worker processes recycled by cause for each worker group",
    );
    for group in groups {
        push_worker_sample(
            out,
            "edger_worker_recycle_total",
            group,
            &[("cause", "ttl")],
            group.recycle_ttl_total,
        );
        push_worker_sample(
            out,
            "edger_worker_recycle_total",
            group,
            &[("cause", "max_requests")],
            group.recycle_max_requests_total,
        );
        push_worker_sample(
            out,
            "edger_worker_recycle_total",
            group,
            &[("cause", "error")],
            group.recycle_error_total,
        );
        push_worker_sample(
            out,
            "edger_worker_recycle_total",
            group,
            &[("cause", "oom_shutdown")],
            group.recycle_oom_shutdown_total,
        );
    }
    out.push('\n');

    push_metric_header(
        out,
        "edger_worker_requests_total",
        "counter",
        "Worker requests dispatched to a process slot, by outcome: ok = the worker returned a response (any HTTP status), error = a worker/isolate error (timeout, crash, protocol error), cancelled = the dispatch future was dropped before a known result. Queue rejections and queue timeouts are excluded, and synthetic health checks (x-edger-health-check) are excluded. The counter is per worker identity (name/namespace/version) for the life of the edger process: it is not reset by instance recycling or LRU eviction/readmission, and resets only when the edger process restarts",
    );
    for group in groups {
        push_worker_sample(
            out,
            "edger_worker_requests_total",
            group,
            &[("outcome", "ok")],
            group.requests_ok_total,
        );
        push_worker_sample(
            out,
            "edger_worker_requests_total",
            group,
            &[("outcome", "error")],
            group.requests_error_total,
        );
        push_worker_sample(
            out,
            "edger_worker_requests_total",
            group,
            &[("outcome", "cancelled")],
            group.requests_cancelled_total,
        );
    }
    out.push('\n');
}

fn push_worker_metric<F>(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    groups: &[WorkerGroupMetrics],
    value: F,
) where
    F: Fn(&WorkerGroupMetrics) -> u64,
{
    push_metric_header(out, name, kind, help);
    for group in groups {
        push_worker_sample(out, name, group, &[], value(group));
    }
    out.push('\n');
}

fn push_worker_sample(
    out: &mut String,
    name: &str,
    group: &WorkerGroupMetrics,
    extra_labels: &[(&str, &str)],
    value: u64,
) {
    out.push_str(name);
    out.push_str("{worker=\"");
    out.push_str(&escape_label_value(&group.name));
    out.push_str("\",version=\"");
    out.push_str(&escape_label_value(&group.version));
    out.push_str("\",namespace=\"");
    out.push_str(&escape_label_value(
        group.namespace.as_deref().unwrap_or(""),
    ));
    out.push('"');
    for (label, label_value) in extra_labels {
        out.push(',');
        out.push_str(label);
        out.push_str("=\"");
        out.push_str(&escape_label_value(label_value));
        out.push('"');
    }
    out.push_str("} ");
    out.push_str(&value.to_string());
    out.push('\n');
}

/// (EDG-153) The space that the data of each app takes, of the last look.
pub(crate) fn data_metrics_prometheus(measures: &[crate::workerd_data::DataMeasure]) -> String {
    const NAME: &str = "edger_workerd_data_bytes";
    const COPIED: &str = "edger_workerd_backup_timestamp_seconds";
    let line = |name: &str, one: &crate::workerd_data::DataMeasure, value: String| {
        format!(
            "{name}{{worker=\"{}\",namespace=\"{}\"}} {value}\n",
            escape_label_value(&one.size.name),
            escape_label_value(one.size.namespace.as_deref().unwrap_or("")),
        )
    };
    let mut out = String::new();
    push_metric_header(
        &mut out,
        NAME,
        "gauge",
        "Space on the disk of the data of an app on workerd, measured at most once a minute; a deleted app keeps its data",
    );
    for one in measures {
        out.push_str(&line(NAME, one, one.size.bytes.to_string()));
    }
    push_metric_header(
        &mut out,
        COPIED,
        "gauge",
        "When the newest copy of the data of an app on workerd was made, on this volume; 0 without any copy",
    );
    for one in measures {
        out.push_str(&line(COPIED, one, one.copied_at.unwrap_or(0).to_string()));
    }
    out
}

fn push_metric_header(out: &mut String, name: &str, kind: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(kind);
    out.push('\n');
}

/// Prometheus text exposition for the process-wide stream-detach counters
/// (the `StreamDetachStats` snapshot of the shared detach budget). No worker
/// label: the budget belongs to the whole process. The caller emits this
/// block only when the backend runs the multiproc detach pipeline; a
/// non-multiproc backend has no budget and the block stays absent.
pub fn stream_detach_metrics_prometheus(stats: &StreamDetachStats) -> String {
    let mut out = String::new();
    push_metric(
        &mut out,
        "edger_stream_detached_total",
        "counter",
        "Responses whose production completed while the stream-detach pipeline was active (the worker slot was released at production end)",
        stats.detached_total,
    );
    push_metric_header(
        &mut out,
        "edger_stream_detach_backpressure_total",
        "counter",
        "Stream-detach chunks that had to wait because a buffer budget was exhausted",
    );
    push_labeled_sample(
        &mut out,
        "edger_stream_detach_backpressure_total",
        &[("reason", "cap")],
        stats.fallback_cap_total,
    );
    push_labeled_sample(
        &mut out,
        "edger_stream_detach_backpressure_total",
        &[("reason", "budget")],
        stats.fallback_budget_total,
    );
    out.push('\n');
    // One entry per abandon outcome: adding a new `StreamDetachStats` field
    // (and its recorder) is a single line in this table.
    let abandoned_outcomes: [(&str, u64); 6] = [
        ("drained", stats.abandoned_drained_total),
        ("bytes_limit", stats.abandoned_drain_bytes_limit_total),
        ("time_limit", stats.abandoned_drain_time_limit_total),
        ("stream_error", stats.abandoned_drain_stream_error_total),
        ("socket_poisoned", stats.abandoned_socket_poisoned_total),
        ("cancelled", stats.abandoned_cancelled_total),
    ];
    push_metric_header(
        &mut out,
        "edger_stream_abandoned_total",
        "counter",
        "Abandoned stream drains by terminal outcome",
    );
    for (outcome, count) in abandoned_outcomes {
        push_labeled_sample(
            &mut out,
            "edger_stream_abandoned_total",
            &[("outcome", outcome)],
            count,
        );
    }
    out.push('\n');
    let max_duration_outcomes: [(&str, u64); 6] = [
        ("drained", stats.max_duration_drained_total),
        ("bytes_limit", stats.max_duration_drain_bytes_limit_total),
        ("time_limit", stats.max_duration_drain_time_limit_total),
        ("stream_error", stats.max_duration_drain_stream_error_total),
        ("socket_poisoned", stats.max_duration_socket_poisoned_total),
        ("cancelled", stats.max_duration_cancelled_total),
    ];
    push_metric_header(
        &mut out,
        "edger_stream_max_duration_total",
        "counter",
        "Streams cut by the configured total response-stream duration, by drain outcome",
    );
    for (outcome, count) in max_duration_outcomes {
        push_labeled_sample(
            &mut out,
            "edger_stream_max_duration_total",
            &[("outcome", outcome)],
            count,
        );
    }
    out.push('\n');
    // (EDG-17) Per-frame-timeout cuts: NEVER counted in
    // `edger_stream_abandoned_total` (client went away) or
    // `edger_stream_max_duration_total` (configured duration limit) —
    // this family means the per-frame read timeout fired.
    let frame_timeout_outcomes: [(&str, u64); 6] = [
        ("drained", stats.frame_timeout_drained_total),
        ("bytes_limit", stats.frame_timeout_drain_bytes_limit_total),
        ("time_limit", stats.frame_timeout_drain_time_limit_total),
        ("stream_error", stats.frame_timeout_drain_stream_error_total),
        ("socket_poisoned", stats.frame_timeout_socket_poisoned_total),
        ("cancelled", stats.frame_timeout_cancelled_total),
    ];
    push_metric_header(
        &mut out,
        "edger_stream_frame_timeout_total",
        "counter",
        "Streams cut by the per-frame read timeout, by drain outcome",
    );
    for (outcome, count) in frame_timeout_outcomes {
        push_labeled_sample(
            &mut out,
            "edger_stream_frame_timeout_total",
            &[("outcome", outcome)],
            count,
        );
    }
    out.push('\n');
    // (EDG-20) The per-version bundle cache rides this snapshot: the
    // `/metrics` multiproc block is the only rendering seam (the handlers
    // live outside this file), and the counters are process-wide.
    out.push_str(&bundle_cache_metrics_prometheus(stats));
    out
}

/// Prometheus text exposition for the process-wide per-version bundle cache
/// counters (EDG-20): one `edger_worker_bundle_total` sample per outcome.
/// `hit` = a spawn reused an existing bundle (no `deno bundle` ran); `miss`
/// = a spawn built and published the bundle; `error` = a build failed
/// (never cached); `uncached` = the worker dir was not writable and the
/// legacy per-process tempdir bundle ran instead.
pub fn bundle_cache_metrics_prometheus(stats: &StreamDetachStats) -> String {
    let mut out = String::new();
    let bundle_outcomes: [(&str, u64); 4] = [
        ("hit", stats.bundle_hit_total),
        ("miss", stats.bundle_miss_total),
        ("error", stats.bundle_error_total),
        ("uncached", stats.bundle_uncached_total),
    ];
    push_metric_header(
        &mut out,
        "edger_worker_bundle_total",
        "counter",
        "Worker bundle resolutions by outcome (hit = reused cached bundle, miss = built and published, error = build failed, uncached = per-process fallback because the worker dir is not writable)",
    );
    for (outcome, count) in bundle_outcomes {
        push_labeled_sample(
            &mut out,
            "edger_worker_bundle_total",
            &[("outcome", outcome)],
            count,
        );
    }
    out.push('\n');
    out
}

fn push_labeled_sample(out: &mut String, name: &str, labels: &[(&str, &str)], value: u64) {
    out.push_str(name);
    out.push('{');
    for (index, (label, label_value)) in labels.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(label);
        out.push_str("=\"");
        out.push_str(&escape_label_value(label_value));
        out.push('"');
    }
    out.push_str("} ");
    out.push_str(&value.to_string());
    out.push('\n');
}

fn push_metric(out: &mut String, name: &str, kind: &str, help: &str, value: u64) {
    push_metric_header(out, name, kind, help);
    out.push_str(name);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_metrics_have_job_gauges_with_only_state_labels() {
        let metrics = CronMetrics::default();
        let output = cron_metrics_prometheus(&metrics);

        assert!(output.contains("# TYPE edger_cron_jobs gauge"));
        assert!(output.contains("edger_cron_jobs{state=\"active\"} 0"));
        assert!(output.contains("edger_cron_jobs{state=\"draining\"} 0"));
        assert!(output.contains("edger_cron_executions_total 0"));
        assert!(output.contains("edger_cron_failures_total 0"));
        // Count-only: the job gauges carry exactly the `state` label set.
        for line in output
            .lines()
            .filter(|line| line.starts_with("edger_cron_jobs"))
        {
            assert!(line.contains("state=\""));
            assert!(!line.contains("worker="));
            assert!(!line.contains("path="));
            assert!(!line.contains("schedule="));
        }
    }

    #[test]
    fn tenant_routing_counters_have_no_tenant_or_hostname_labels() {
        let metrics = TenantRoutingMetrics::default();
        metrics.allowed();
        metrics.denied();
        metrics.unavailable();
        let output = tenant_routing_metrics_prometheus(&metrics);
        for name in [
            "edger_tenant_routing_allowed_total",
            "edger_tenant_routing_denied_total",
            "edger_tenant_routing_unavailable_total",
        ] {
            assert!(output.contains(&format!("{name} 1")));
        }
        assert!(!output.contains('{'));
        assert!(!output.contains("acme"));
    }

    #[test]
    fn prometheus_snapshot_contains_pool_metrics_without_secret_like_labels() {
        let output = pool_metrics_prometheus(&PoolMetrics {
            active_workers: 2,
            idle_workers: 1,
            cache_hits: 3,
            cache_misses: 4,
            ephemeral_inflight: 0,
            ephemeral_queued: 0,
            ephemeral_rejected: 1,
            request_duration_ms_last: 7,
            spawn_latency_ms_last: 5,
            spawn_latency_ms_p50: 6,
            terminated_total: 8,
            worker_queue_enqueued: 0,
            worker_queue_queued: 0,
            worker_queue_rejected: 0,
            worker_queue_timeout: 0,
            worker_queue_wait_ms_last: 0,
            worker_groups: Vec::new(),
        });

        assert!(output.contains("# TYPE edger_pool_cache_hits_total counter"));
        assert!(output.contains("edger_pool_cache_hits_total 3"));
        assert!(output.contains("edger_pool_active_requests 1"));
        assert!(!output.to_ascii_lowercase().contains("authorization"));
        assert!(!output.to_ascii_lowercase().contains("root_api_key"));
    }

    #[test]
    fn stats_response_contains_workers_without_raw_config() {
        let response = metrics_stats_response(
            &PoolMetrics {
                active_workers: 1,
                idle_workers: 1,
                cache_hits: 2,
                cache_misses: 1,
                ephemeral_inflight: 0,
                ephemeral_queued: 0,
                ephemeral_rejected: 0,
                request_duration_ms_last: 3,
                spawn_latency_ms_last: 4,
                spawn_latency_ms_p50: 5,
                terminated_total: 0,
                worker_queue_enqueued: 0,
                worker_queue_queued: 0,
                worker_queue_rejected: 0,
                worker_queue_timeout: 0,
                worker_queue_wait_ms_last: 0,
                worker_groups: Vec::new(),
            },
            &[WorkerStats {
                app: "echo@1.0.0".into(),
                name: "echo".into(),
                namespace: None,
                request_count: 2,
                state: WorkerState::Idle,
                unhealthy: false,
                uptime_seconds: 7,
                version: "1.0.0".into(),
                worker_id: uuid::Uuid::nil(),
            }],
        );

        let body = serde_json::to_string(&response).unwrap();
        assert!(body.contains("\"app\":\"echo@1.0.0\""));
        assert!(body.contains("\"state\":\"idle\""));
        assert!(!body.to_ascii_lowercase().contains("authorization"));
        assert!(!body.to_ascii_lowercase().contains("root_api_key"));
    }

    #[test]
    fn worker_group_requests_render_with_outcome_labels() {
        let output = pool_metrics_prometheus(&PoolMetrics {
            active_workers: 1,
            idle_workers: 1,
            cache_hits: 0,
            cache_misses: 0,
            ephemeral_inflight: 0,
            ephemeral_queued: 0,
            ephemeral_rejected: 0,
            request_duration_ms_last: 0,
            spawn_latency_ms_last: 0,
            spawn_latency_ms_p50: 0,
            terminated_total: 0,
            worker_queue_enqueued: 0,
            worker_queue_queued: 0,
            worker_queue_rejected: 0,
            worker_queue_timeout: 0,
            worker_queue_wait_ms_last: 0,
            worker_groups: vec![WorkerGroupMetrics {
                name: "echo".into(),
                version: "1.0.0".into(),
                requests_ok_total: 3,
                requests_error_total: 1,
                requests_cancelled_total: 2,
                ..Default::default()
            }],
        });

        assert!(output.contains("# TYPE edger_worker_requests_total counter"));
        assert!(output.contains(
            "edger_worker_requests_total{worker=\"echo\",version=\"1.0.0\",namespace=\"\",outcome=\"ok\"} 3"
        ));
        assert!(output.contains(
            "edger_worker_requests_total{worker=\"echo\",version=\"1.0.0\",namespace=\"\",outcome=\"error\"} 1"
        ));
        assert!(output.contains(
            "edger_worker_requests_total{worker=\"echo\",version=\"1.0.0\",namespace=\"\",outcome=\"cancelled\"} 2"
        ));
        // The lifetime contract is documented: process identity, not LRU
        // generation.
        assert!(output.contains("resets only when the edger process restarts"));
        assert!(output.contains("synthetic health checks (x-edger-health-check) are excluded"));
    }

    #[test]
    fn stream_detach_block_renders_every_counter_with_known_values() {
        let output = stream_detach_metrics_prometheus(&StreamDetachStats {
            detached_total: 2,
            fallback_cap_total: 1,
            fallback_budget_total: 4,
            abandoned_drained_total: 1,
            abandoned_drain_bytes_limit_total: 2,
            abandoned_drain_time_limit_total: 3,
            abandoned_drain_stream_error_total: 4,
            abandoned_socket_poisoned_total: 5,
            abandoned_cancelled_total: 6,
            max_duration_drained_total: 7,
            max_duration_drain_bytes_limit_total: 8,
            max_duration_drain_time_limit_total: 9,
            max_duration_drain_stream_error_total: 10,
            max_duration_socket_poisoned_total: 11,
            max_duration_cancelled_total: 12,
            frame_timeout_drained_total: 13,
            frame_timeout_drain_bytes_limit_total: 14,
            frame_timeout_drain_time_limit_total: 15,
            frame_timeout_drain_stream_error_total: 16,
            frame_timeout_socket_poisoned_total: 17,
            frame_timeout_cancelled_total: 18,
            bundle_hit_total: 1,
            bundle_miss_total: 2,
            bundle_error_total: 3,
            bundle_uncached_total: 4,
        });

        assert!(output.contains("# TYPE edger_stream_detached_total counter"));
        assert!(output.contains("edger_stream_detached_total 2"));
        assert!(output.contains("# TYPE edger_stream_detach_backpressure_total counter"));
        assert!(output.contains("edger_stream_detach_backpressure_total{reason=\"cap\"} 1"));
        assert!(output.contains("edger_stream_detach_backpressure_total{reason=\"budget\"} 4"));
        assert!(output.contains("# TYPE edger_stream_abandoned_total counter"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"drained\"} 1"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"bytes_limit\"} 2"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"time_limit\"} 3"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"stream_error\"} 4"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"socket_poisoned\"} 5"));
        assert!(output.contains("edger_stream_abandoned_total{outcome=\"cancelled\"} 6"));
        assert!(output.contains("# HELP edger_stream_max_duration_total"));
        assert!(output.contains("# TYPE edger_stream_max_duration_total counter"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"drained\"} 7"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"bytes_limit\"} 8"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"time_limit\"} 9"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"stream_error\"} 10"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"socket_poisoned\"} 11"));
        assert!(output.contains("edger_stream_max_duration_total{outcome=\"cancelled\"} 12"));
        assert!(output.contains("# HELP edger_stream_frame_timeout_total"));
        assert!(output.contains("# TYPE edger_stream_frame_timeout_total counter"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"drained\"} 13"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"bytes_limit\"} 14"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"time_limit\"} 15"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"stream_error\"} 16"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"socket_poisoned\"} 17"));
        assert!(output.contains("edger_stream_frame_timeout_total{outcome=\"cancelled\"} 18"));
        // (EDG-20) the bundle cache family renders next to the multiproc
        // counters, with the four outcomes and no worker label.
        assert!(output.contains("# HELP edger_worker_bundle_total"));
        assert!(output.contains("# TYPE edger_worker_bundle_total counter"));
        assert!(output.contains("edger_worker_bundle_total{outcome=\"hit\"} 1"));
        assert!(output.contains("edger_worker_bundle_total{outcome=\"miss\"} 2"));
        assert!(output.contains("edger_worker_bundle_total{outcome=\"error\"} 3"));
        assert!(output.contains("edger_worker_bundle_total{outcome=\"uncached\"} 4"));
        // Process-global counters: no worker label of any kind.
        assert!(!output.contains("worker="));
    }

    #[test]
    fn stats_response_exposes_group_requests_total_next_to_existing_counters() {
        let response = metrics_stats_response(
            &PoolMetrics {
                active_workers: 0,
                idle_workers: 0,
                cache_hits: 0,
                cache_misses: 0,
                ephemeral_inflight: 0,
                ephemeral_queued: 0,
                ephemeral_rejected: 0,
                request_duration_ms_last: 0,
                spawn_latency_ms_last: 0,
                spawn_latency_ms_p50: 0,
                terminated_total: 0,
                worker_queue_enqueued: 0,
                worker_queue_queued: 0,
                worker_queue_rejected: 0,
                worker_queue_timeout: 0,
                worker_queue_wait_ms_last: 0,
                worker_groups: vec![WorkerGroupMetrics {
                    name: "echo".into(),
                    version: "1.0.0".into(),
                    request_total: 5,
                    requests_ok_total: 3,
                    requests_error_total: 2,
                    requests_cancelled_total: 1,
                    ..Default::default()
                }],
            },
            &[],
        );

        let body = serde_json::to_string(&response).unwrap();
        // The new group-level total is ok + cancelled + error, next to the
        // untouched existing counters.
        assert!(body.contains("\"requestsTotal\":6"));
        assert!(body.contains("\"requestTotal\":5"));
        assert!(body.contains("\"name\":\"echo\""));
    }
}
