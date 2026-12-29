//! Bounded, queryable operational events for the local cPanel.
//!
//! This store is intentionally in-memory and allowlisted. It is the local
//! source of truth; external exporters consume the same envelope later.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use edger_core::{
    principal_can_access_namespace, principal_can_access_worker, without_server_folders,
    ApiKeyPrincipal,
};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::saved_output::{SavedApp, SavedLine, SavedOutput};

const MAX_MESSAGE_LEN: usize = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationalEventSource {
    Runtime,
    Orchestrator,
    Release,
    Drain,
    Console,
}

impl OperationalEventSource {
    fn label(self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Orchestrator => "orchestrator",
            Self::Release => "release",
            Self::Drain => "drain",
            Self::Console => "console",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationalEventLevel {
    Info,
    Warn,
    Error,
}

impl OperationalEventLevel {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct OperationalEventInput {
    pub source: OperationalEventSource,
    pub kind: String,
    pub level: OperationalEventLevel,
    pub namespace: Option<String>,
    pub worker: Option<String>,
    pub version: Option<String>,
    pub process_id: Option<String>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub outcome: Option<String>,
    pub status: Option<u16>,
    pub duration_ms: Option<u64>,
    /// Per-frame read timeout in ms (EDG-17): set only on
    /// `stream.frame_timeout` events.
    pub timeout_ms: Option<u64>,
    /// Dispatch telemetry (EDG-9): the HTTP method, the worker-relative path
    /// WITHOUT its query string, and the response `content-type`. Set only on
    /// `dispatch` events; no sensitive header values (cookies, auth) are
    /// ever recorded.
    pub method: Option<String>,
    pub path: Option<String>,
    pub content_type: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub truncated: Option<bool>,
    pub dropped_count: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationalEvent {
    pub id: u64,
    pub at_ms: u128,
    pub source: OperationalEventSource,
    pub kind: String,
    pub level: OperationalEventLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Per-frame read timeout in ms (EDG-17): set only on
    /// `stream.frame_timeout` events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Dispatch telemetry (EDG-9): method, query-less path, response
    /// content-type (see `OperationalEventInput`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_count: Option<u64>,
}

impl OperationalEvent {
    fn identity_matches(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && self.worker == other.worker
            && self.version == other.version
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OperationalStoreConfig {
    pub global_capacity: usize,
    pub per_identity_capacity: usize,
}

impl Default for OperationalStoreConfig {
    fn default() -> Self {
        Self {
            global_capacity: 2_000,
            per_identity_capacity: 200,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OperationalEventQuery {
    pub before: Option<u64>,
    pub limit: Option<usize>,
    pub since_ms: Option<u128>,
    pub until_ms: Option<u128>,
    pub namespace: Option<String>,
    pub worker: Option<String>,
    pub version: Option<String>,
    pub process_id: Option<String>,
    pub source: Option<String>,
    pub kind: Option<String>,
    pub level: Option<String>,
    pub outcome: Option<String>,
    pub status: Option<u16>,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    /// Escopo de QUEM pergunta, que é diferente dos filtros acima: aqueles o
    /// chamador escolhe, este ele não pode afrouxar. Sem isso, uma key com
    /// `observability:read` — permission que deixou de ser root-only — leria
    /// os eventos de qualquer worker, inclusive de outro tenant. `None` é o
    /// uso interno do runtime, que enxerga tudo.
    pub scope: Option<ApiKeyPrincipal>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationalStoreStats {
    pub capacity: usize,
    pub size: usize,
    pub evicted: u64,
    pub dropped: u64,
    pub truncated: u64,
    pub oldest_id: Option<u64>,
    pub newest_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationalEventPage {
    pub events: Vec<OperationalEvent>,
    pub next_cursor: Option<u64>,
    pub stats: OperationalStoreStats,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationalEventTail {
    pub events: Vec<OperationalEvent>,
    pub gap: bool,
    pub oldest_available: Option<u64>,
    pub newest_available: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperationalSeriesPoint {
    pub start_ms: u128,
    pub request_count: u64,
    pub error_count: u64,
    pub duration_p95_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperationalSeries {
    pub window_ms: u64,
    pub bucket_ms: u64,
    pub store_started_at_ms: u128,
    pub partial_window: bool,
    /// Of every visit of the window. It cannot be made from the ones of the points.
    pub duration_p95_ms: Option<u64>,
    pub points: Vec<OperationalSeriesPoint>,
}

struct OperationalStoreInner {
    events: VecDeque<OperationalEvent>,
    next_id: u64,
    evicted: u64,
    dropped: u64,
    truncated: u64,
    started_at_ms: u128,
}

impl Default for OperationalStoreInner {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
            next_id: 0,
            evicted: 0,
            dropped: 0,
            truncated: 0,
            started_at_ms: now_ms(),
        }
    }
}

#[derive(Clone)]
pub struct OperationalStore {
    config: OperationalStoreConfig,
    inner: Arc<Mutex<OperationalStoreInner>>,
    notifier: broadcast::Sender<u64>,
    saved: Arc<OnceLock<SavedOutput>>,
}

impl Default for OperationalStore {
    fn default() -> Self {
        Self::new(OperationalStoreConfig::default())
    }
}

impl OperationalStore {
    pub fn new(config: OperationalStoreConfig) -> Self {
        let (notifier, _) = broadcast::channel(256);
        Self {
            config: OperationalStoreConfig {
                global_capacity: config.global_capacity.max(1),
                per_identity_capacity: config.per_identity_capacity.max(1),
            },
            inner: Arc::new(Mutex::new(OperationalStoreInner::default())),
            notifier,
            saved: Arc::default(),
        }
    }

    /// (EDG-43) From here on the console of the apps also goes to the volume.
    pub fn keep_output(&self, saved: SavedOutput) {
        let _ = self.saved.set(saved);
    }

    pub fn saved_output(&self) -> Option<&SavedOutput> {
        self.saved.get()
    }

    /// An app process killed for its memory (EDG-111).
    pub fn record_memory_kill(&self, kill: &edger_isolation::MemoryKill) {
        let mut message = kill.message();
        if let edger_isolation::MemoryKillCause::Container(usage) = kill.cause {
            let mb = |bytes: u64| bytes / (1024 * 1024);
            message.push_str(&format!(
                " (container: {} MB of {} MB)",
                mb(usage.used_bytes),
                mb(usage.limit_bytes)
            ));
        }
        self.record(OperationalEventInput {
            source: OperationalEventSource::Runtime,
            kind: "worker.memory_limit".into(),
            level: OperationalEventLevel::Warn,
            namespace: kill.owner.namespace.clone(),
            worker: Some(kill.owner.worker.clone()),
            version: Some(kill.owner.version.clone()),
            process_id: Some(kill.process_id.clone()),
            request_id: None,
            trace_id: None,
            outcome: Some(kill.cause.label().into()),
            status: None,
            duration_ms: None,
            timeout_ms: None,
            code: Some(edger_isolation::MEMORY_LIMIT_CODE.into()),
            message: Some(message),
            truncated: None,
            dropped_count: None,
            method: None,
            path: None,
            content_type: None,
        });
    }

    pub fn record(&self, input: OperationalEventInput) -> Option<u64> {
        let Ok(mut inner) = self.inner.lock() else {
            return None;
        };
        inner.dropped = inner
            .dropped
            .saturating_add(input.dropped_count.unwrap_or_default());
        if input.truncated.unwrap_or(false) {
            inner.truncated = inner.truncated.saturating_add(1);
        }
        inner.next_id = inner.next_id.saturating_add(1);
        let event = OperationalEvent {
            id: inner.next_id,
            at_ms: now_ms(),
            source: input.source,
            // (EDG-64) Identity fields are EdgeR's own: the filters and
            // the key scope read them, and a secret equal to an app name
            // must not hide that app's events. They keep the old rule.
            kind: sanitize_token(&input.kind),
            level: input.level,
            namespace: input.namespace.map(|value| sanitize_token(&value)),
            worker: input.worker.map(|value| sanitize_token(&value)),
            version: input.version.map(|value| sanitize_token(&value)),
            process_id: input.process_id.map(|value| sanitize_token(&value)),
            request_id: input.request_id.map(|value| sanitize_field(&value)),
            trace_id: input.trace_id.map(|value| sanitize_field(&value)),
            outcome: input.outcome.map(|value| sanitize_token(&value)),
            status: input.status,
            duration_ms: input.duration_ms,
            timeout_ms: input.timeout_ms,
            method: input.method.map(|value| sanitize_field(&value)),
            path: input.path.map(|value| sanitize_field(&value)),
            content_type: input.content_type.map(|value| sanitize_field(&value)),
            code: input.code.map(|value| sanitize_field(&value)),
            message: input.message.map(|value| {
                let shown = sanitize_message(&value);
                // (EDG-64) A cut line may end with the beginning of a
                // known value: that tail is replaced too.
                if input.truncated.unwrap_or(false) {
                    crate::known_secrets::redact_truncated_tail(&shown).into_owned()
                } else {
                    shown
                }
            }),
            truncated: input.truncated,
            dropped_count: input.dropped_count,
        };
        let id = event.id;
        inner.events.push_back(event.clone());

        while inner
            .events
            .iter()
            .filter(|candidate| candidate.identity_matches(&event))
            .count()
            > self.config.per_identity_capacity
        {
            if let Some(index) = inner
                .events
                .iter()
                .position(|candidate| candidate.identity_matches(&event))
            {
                inner.events.remove(index);
                inner.evicted = inner.evicted.saturating_add(1);
            } else {
                break;
            }
        }
        while inner.events.len() > self.config.global_capacity {
            inner.events.pop_front();
            inner.evicted = inner.evicted.saturating_add(1);
        }
        drop(inner);
        self.save(&event);
        emit_operational_event(&event);
        let _ = self.notifier.send(id);
        Some(id)
    }

    /// The event, and not the input: what is kept has no known secret either.
    fn save(&self, event: &OperationalEvent) {
        let (Some(saved), OperationalEventSource::Console, Some(worker)) =
            (self.saved.get(), event.source, event.worker.as_deref())
        else {
            return;
        };
        saved.save(
            SavedApp::new(worker),
            SavedLine {
                at_ms: event.at_ms as u64,
                level: event.level.label().into(),
                version: event.version.clone().unwrap_or_default(),
                process_id: event.process_id.clone(),
                message: event.message.clone().unwrap_or_default(),
                truncated: event.truncated,
                dropped_count: event.dropped_count,
            },
        );
    }

    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.notifier.subscribe()
    }

    pub fn tail(&self, query: OperationalEventQuery, after: u64) -> OperationalEventTail {
        let Ok(inner) = self.inner.lock() else {
            return OperationalEventTail {
                events: Vec::new(),
                gap: true,
                oldest_available: None,
                newest_available: None,
            };
        };
        let oldest_available = inner.events.front().map(|event| event.id);
        let newest_available = inner.events.back().map(|event| event.id);
        let gap =
            after > 0 && oldest_available.is_some_and(|oldest| oldest > after.saturating_add(1));
        let limit = query.limit.unwrap_or(100).clamp(1, 200);
        let events = inner
            .events
            .iter()
            .filter(|event| event.id > after && event_matches(event, &query))
            .take(limit)
            .cloned()
            .collect();
        OperationalEventTail {
            events,
            gap,
            oldest_available,
            newest_available,
        }
    }

    pub fn query(&self, query: OperationalEventQuery) -> OperationalEventPage {
        let Ok(inner) = self.inner.lock() else {
            return OperationalEventPage {
                events: Vec::new(),
                next_cursor: None,
                stats: OperationalStoreStats {
                    capacity: self.config.global_capacity,
                    dropped: 1,
                    ..Default::default()
                },
            };
        };
        let limit = query.limit.unwrap_or(100).clamp(1, 200);
        let mut matches = inner
            .events
            .iter()
            .rev()
            .filter(|event| event_matches(event, &query));
        let events: Vec<_> = matches.by_ref().take(limit).cloned().collect();
        let next_cursor = if matches.next().is_some() {
            events.last().map(|event| event.id)
        } else {
            None
        };
        OperationalEventPage {
            events,
            next_cursor,
            stats: OperationalStoreStats {
                capacity: self.config.global_capacity,
                size: inner.events.len(),
                evicted: inner.evicted,
                dropped: inner.dropped,
                truncated: inner.truncated,
                oldest_id: inner.events.front().map(|event| event.id),
                newest_id: inner.events.back().map(|event| event.id),
            },
        }
    }

    pub fn series(
        &self,
        mut query: OperationalEventQuery,
        window_ms: u64,
        bucket_ms: u64,
    ) -> OperationalSeries {
        let window_ms = window_ms.clamp(30_000, 15 * 60_000);
        let bucket_ms = bucket_ms.clamp(5_000, 60_000).min(window_ms);
        let end_ms = now_ms();
        let start_ms = end_ms.saturating_sub(window_ms as u128);
        query.since_ms = Some(start_ms);
        query.until_ms = Some(end_ms);
        query.kind = Some("dispatch".into());

        let Ok(inner) = self.inner.lock() else {
            return OperationalSeries {
                window_ms,
                bucket_ms,
                store_started_at_ms: end_ms,
                partial_window: true,
                duration_p95_ms: None,
                points: Vec::new(),
            };
        };
        let mut buckets: BTreeMap<u128, (u64, u64, Vec<u64>)> = BTreeMap::new();
        let mut cursor = start_ms - (start_ms % bucket_ms as u128);
        while cursor <= end_ms {
            buckets.insert(cursor, (0, 0, Vec::new()));
            cursor = cursor.saturating_add(bucket_ms as u128);
        }
        for event in inner
            .events
            .iter()
            .filter(|event| event_matches(event, &query))
        {
            let bucket = event.at_ms - (event.at_ms % bucket_ms as u128);
            let entry = buckets.entry(bucket).or_default();
            entry.0 = entry.0.saturating_add(1);
            if event.level == OperationalEventLevel::Error
                || event.status.is_some_and(|status| status >= 500)
                || event
                    .outcome
                    .as_deref()
                    .is_some_and(|outcome| outcome != "ok")
            {
                entry.1 = entry.1.saturating_add(1);
            }
            if let Some(duration_ms) = event.duration_ms {
                entry.2.push(duration_ms);
            }
        }
        let duration_p95_ms = p95(buckets
            .values()
            .flat_map(|(_, _, durations)| durations.iter().copied())
            .collect());
        let points = buckets
            .into_iter()
            .map(
                |(start_ms, (request_count, error_count, durations))| OperationalSeriesPoint {
                    start_ms,
                    request_count,
                    error_count,
                    duration_p95_ms: p95(durations),
                },
            )
            .collect();
        OperationalSeries {
            window_ms,
            bucket_ms,
            store_started_at_ms: inner.started_at_ms,
            partial_window: inner.started_at_ms > start_ms || inner.evicted > 0,
            duration_p95_ms,
            points,
        }
    }
}

/// The value that 95 of each 100 durations do not pass.
fn p95(mut durations: Vec<u64>) -> Option<u64> {
    durations.sort_unstable();
    let index = (durations.len() * 95).div_ceil(100).checked_sub(1)?;
    durations.get(index).copied()
}

fn emit_operational_event(event: &OperationalEvent) {
    macro_rules! emit {
        ($macro:ident) => {
            tracing::$macro!(
                target: "edger_orchestrator::operational_event",
                event_id = event.id,
                event_source = event.source.label(),
                event_kind = event.kind.as_str(),
                event_level = event.level.label(),
                worker_namespace = event.namespace.as_deref().unwrap_or(""),
                worker_name = event.worker.as_deref().unwrap_or(""),
                worker_version = event.version.as_deref().unwrap_or(""),
                process_id = event.process_id.as_deref().unwrap_or(""),
                request_id = event.request_id.as_deref().unwrap_or(""),
                trace_id = event.trace_id.as_deref().unwrap_or(""),
                http_method = event.method.as_deref().unwrap_or(""),
                http_path = event.path.as_deref().unwrap_or(""),
                content_type = event.content_type.as_deref().unwrap_or(""),
                event_outcome = event.outcome.as_deref().unwrap_or(""),
                http_status_code = event.status.unwrap_or_default(),
                event_duration_ms = event.duration_ms.unwrap_or_default(),
                error_code = event.code.as_deref().unwrap_or(""),
                event_message = event.message.as_deref().unwrap_or(""),
                event_truncated = event.truncated.unwrap_or(false),
                event_dropped_count = event.dropped_count.unwrap_or_default(),
                "operational event"
            )
        };
    }

    match event.level {
        OperationalEventLevel::Info => emit!(info),
        OperationalEventLevel::Warn => emit!(warn),
        OperationalEventLevel::Error => emit!(error),
    }
}

/// O evento pertence a quem pergunta? Root e uso interno passam direto. Para o
/// resto, um evento que nomeia worker ou namespace só aparece se aquele nome
/// estiver no escopo da key. Evento sem nenhum dos dois é do runtime, não de
/// um tenant, e segue visível para quem tem a permission.
fn event_in_scope(event: &OperationalEvent, query: &OperationalEventQuery) -> bool {
    let Some(principal) = query.scope.as_ref() else {
        return true;
    };
    if principal.is_root {
        return true;
    }
    event
        .worker
        .as_deref()
        .is_none_or(|worker| principal_can_access_worker(principal, worker))
        && event
            .namespace
            .as_deref()
            .is_none_or(|namespace| principal_can_access_namespace(principal, namespace))
}

fn event_matches(event: &OperationalEvent, query: &OperationalEventQuery) -> bool {
    event_in_scope(event, query)
        && query.before.is_none_or(|before| event.id < before)
        && query.since_ms.is_none_or(|since| event.at_ms >= since)
        && query.until_ms.is_none_or(|until| event.at_ms <= until)
        && option_matches(&query.namespace, &event.namespace)
        && option_matches(&query.worker, &event.worker)
        && option_matches(&query.version, &event.version)
        && option_matches(&query.process_id, &event.process_id)
        && query
            .source
            .as_deref()
            .is_none_or(|source| event.source.label().eq_ignore_ascii_case(source))
        && query
            .kind
            .as_deref()
            .is_none_or(|kind| event.kind.eq_ignore_ascii_case(kind))
        && query
            .level
            .as_deref()
            .is_none_or(|level| event.level.label().eq_ignore_ascii_case(level))
        && option_matches(&query.outcome, &event.outcome)
        && query
            .status
            .is_none_or(|status| event.status == Some(status))
        && option_matches(&query.request_id, &event.request_id)
        && option_matches(&query.trace_id, &event.trace_id)
}

fn option_matches(filter: &Option<String>, value: &Option<String>) -> bool {
    filter
        .as_deref()
        .is_none_or(|expected| value.as_deref() == Some(expected))
}

fn sanitize_token(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect()
}

/// (EDG-64) A known secret is replaced before the field is cut, so no
/// piece of it survives the limit.
fn sanitize_field(value: &str) -> String {
    sanitize_token(&crate::known_secrets::redact(value))
}

/// What a message must not have. A word that announces a secret takes the whole
/// message away, because nothing says where the secret ends. A path of the server
/// loses its folders, and takes the message away only when its end is not certain.
fn sanitize_message(value: &str) -> String {
    // (EDG-64) Known secrets are replaced before any cut, then the
    // existing rules apply to what is left.
    let value = crate::known_secrets::redact(value);
    let lower = value.to_ascii_lowercase();
    if [
        "authorization",
        "cookie",
        "password",
        "secret",
        "token",
        "api_key",
        "api-key",
        "body",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return "[redacted]".into();
    }
    let Some(shown) = without_server_folders(&value) else {
        return "[redacted]".into();
    };
    shown
        .chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .take(MAX_MESSAGE_LEN)
        .collect()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        sanitize_message, OperationalEventInput, OperationalEventLevel, OperationalEventSource,
        OperationalStore, MAX_MESSAGE_LEN,
    };

    /// EDG-199: the last point with a visit is not the window.
    #[test]
    fn the_p95_of_a_series_is_the_one_of_the_whole_window() {
        let store = OperationalStore::default();
        let series = || store.series(Default::default(), 60_000, 15_000);
        assert_eq!(series().duration_p95_ms, None);
        // The 20 visits take from 1 to 20 ms, so the 19th is the p95. The slow half is
        // 30 s older, in another point than the fast one.
        for duration in (1..=20).rev() {
            store.record(OperationalEventInput {
                source: OperationalEventSource::Runtime,
                kind: "dispatch".into(),
                level: OperationalEventLevel::Info,
                namespace: None,
                worker: Some("alpha".into()),
                version: Some("1.0.0".into()),
                process_id: None,
                request_id: None,
                trace_id: None,
                outcome: Some("ok".into()),
                status: Some(200),
                duration_ms: Some(duration),
                timeout_ms: None,
                method: None,
                path: None,
                content_type: None,
                code: None,
                message: None,
                truncated: None,
                dropped_count: None,
            });
            if duration > 10 {
                store.inner.lock().unwrap().events.back_mut().unwrap().at_ms -= 30_000;
            }
        }
        let series = series();
        assert_eq!(series.duration_p95_ms, Some(19));
        let points: Vec<_> = series
            .points
            .iter()
            .filter_map(|point| point.duration_p95_ms)
            .collect();
        assert_eq!(points.first(), Some(&20));
        assert!(points.last().is_some_and(|last| *last <= 10), "{points:?}");
    }

    #[test]
    fn a_message_that_announces_a_secret_does_not_appear_at_all() {
        for message in [
            "Error: bad password hunter2 at file:///data/apps/shop/index.ts:2:9",
            "Authorization: Bearer abc",
            "Set-Cookie: a=b",
            "SECRET=abc",
            "invalid TOKEN abc",
            "api_key=abc",
            "x-api-key: abc",
            "request body: abc",
        ] {
            assert_eq!(sanitize_message(message), "[redacted]", "{message}");
        }
    }

    #[test]
    fn a_known_secret_is_replaced_before_the_cut() {
        let canary = "obs-canary-7d31-zz";
        crate::known_secrets::register_known_secret(canary);
        // 490 + "[redacted]" is exactly the limit: cutting first would
        // leave the first bytes of the value.
        let message = format!("{}{}", "x".repeat(490), canary);
        let shown = sanitize_message(&message);
        assert!(!shown.contains(canary), "{shown}");
        assert!(shown.ends_with("[redacted]"), "{shown}");
        assert_eq!(shown.chars().count(), MAX_MESSAGE_LEN);
        assert_eq!(
            sanitize_message(&format!("plain {canary} tail")),
            "plain [redacted] tail"
        );
    }

    #[test]
    fn record_redacts_a_known_secret_in_every_text_field() {
        use super::{OperationalEventInput, OperationalEventLevel, OperationalEventSource};
        let canary = "rec-canary-4f66-aa";
        crate::known_secrets::register_known_secret(canary);
        let store = super::OperationalStore::default();
        store.record(OperationalEventInput {
            source: OperationalEventSource::Console,
            kind: "console".into(),
            level: OperationalEventLevel::Info,
            namespace: None,
            worker: Some("app".into()),
            version: None,
            process_id: None,
            request_id: None,
            trace_id: None,
            outcome: None,
            status: None,
            duration_ms: None,
            timeout_ms: None,
            code: None,
            message: Some(format!("line {canary} tail")),
            truncated: None,
            dropped_count: None,
            method: None,
            path: Some(format!("/{canary}")),
            content_type: None,
        });
        let page = store.query(Default::default());
        assert_eq!(page.events.len(), 1);
        assert_eq!(
            page.events[0].message.as_deref(),
            Some("line [redacted] tail")
        );
        assert_eq!(page.events[0].path.as_deref(), Some("/[redacted]"));
    }

    #[test]
    fn a_secret_equal_to_an_app_name_does_not_hide_its_events() {
        use super::{OperationalEventInput, OperationalEventLevel, OperationalEventSource};
        // The secret is exactly the name of the app.
        crate::known_secrets::register_known_secret("shared-name");
        let store = super::OperationalStore::default();
        store.record(OperationalEventInput {
            source: OperationalEventSource::Console,
            kind: "console".into(),
            level: OperationalEventLevel::Info,
            namespace: None,
            worker: Some("shared-name".into()),
            version: Some("1.0.0".into()),
            process_id: Some("proc-1".into()),
            request_id: None,
            trace_id: None,
            outcome: Some("ok".into()),
            status: None,
            duration_ms: None,
            timeout_ms: None,
            code: None,
            message: Some("hello shared-name world".into()),
            truncated: None,
            dropped_count: None,
            method: None,
            path: None,
            content_type: None,
        });
        // The identity fields keep the name, so the app query finds it.
        let page = store.query(super::OperationalEventQuery {
            worker: Some("shared-name".into()),
            ..Default::default()
        });
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].worker.as_deref(), Some("shared-name"));
        // The message, which is app text, is redacted.
        assert_eq!(
            page.events[0].message.as_deref(),
            Some("hello [redacted] world")
        );
    }

    #[test]
    fn a_truncated_message_ending_in_a_value_is_redacted() {
        use super::{OperationalEventInput, OperationalEventLevel, OperationalEventSource};
        crate::known_secrets::register_known_secret("trunc-canary-9f27");
        let store = super::OperationalStore::default();
        store.record(OperationalEventInput {
            source: OperationalEventSource::Console,
            kind: "console".into(),
            level: OperationalEventLevel::Info,
            namespace: None,
            worker: Some("app".into()),
            version: None,
            process_id: None,
            request_id: None,
            trace_id: None,
            outcome: None,
            status: None,
            duration_ms: None,
            timeout_ms: None,
            code: None,
            message: Some("head trunc-canar".into()),
            truncated: Some(true),
            dropped_count: None,
            method: None,
            path: None,
            content_type: None,
        });
        let page = store.query(Default::default());
        assert_eq!(page.events[0].message.as_deref(), Some("head [redacted]"));
    }

    #[test]
    fn a_path_of_the_server_loses_its_folders_or_hides_the_message() {
        let long = format!("at file:///{}/a.ts:1 {}", "d".repeat(600), "x".repeat(600));
        let shown = sanitize_message(&long);
        assert!(shown.starts_with("at .../a.ts:1 xxx"), "{shown}");
        assert_eq!(shown.chars().count(), MAX_MESSAGE_LEN);
        assert_eq!(
            sanitize_message("cannot open /home/ana maria/x"),
            "[redacted]"
        );
    }
}
