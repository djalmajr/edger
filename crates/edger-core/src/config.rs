//! Normalized worker configuration and parsers.

use crate::env_vars::{is_process_env_name, EnvSettings, EnvSources};
use crate::execution::{
    normalize_fullstack_adapter, ExecutionKind, ACCEPTED_KINDS, WASM_FULLSTACK_ADAPTER,
};
use crate::manifest::{
    DenoCacheMode, DurationValue, EgressManifest, LogPathMode, SseManifest, WorkerHealthCheckMode,
    WorkerIsolation, WorkerManifest, WorkerVisibility,
};

/// Runtime-normalized worker configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConfig {
    pub enabled: bool,
    pub visibility: WorkerVisibility,
    /// How dispatch telemetry records the request path (EDG-96).
    pub log_path: LogPathMode,
    /// Host aliases this version declares for vhost routing (EDG-27),
    /// filtered to the entries the vhost normalization would keep. A worker
    /// whose list holds no routable alias behaves like one without `hosts`.
    pub hosts: Vec<String>,
    /// Keep the name route (`/<name>/…`) open even when this version declares
    /// `hosts` (manifest `nameRoute`, default `false`; EDG-27). Has no effect
    /// when `hosts` is empty.
    pub name_route: bool,
    /// Worker directory on disk (set by pool at fetch time; pure path metadata).
    pub worker_dir: Option<std::path::PathBuf>,
    pub entrypoint: Option<String>,
    /// Release command (migrations etc.) run once per version before serving.
    pub release_command: Option<String>,
    pub health_check: Option<WorkerHealthCheckConfig>,
    /// Opt-in warmup of prewarmed/replenished processes (EDG-15): one
    /// synthetic `GET` right after the spawn, before the process goes Idle.
    pub warmup: Option<WorkerWarmupConfig>,
    /// What the processes get, from [`Self::env_sources`].
    pub env: std::collections::HashMap<String, String>,
    /// (EDG-60) Where each value of `env` comes from.
    pub env_sources: EnvSources,
    pub env_prefix: Vec<String>,
    pub public_env: Vec<String>,
    pub allow_net: Option<Vec<String>>,
    /// Egress guard settings (EDG-38): present only when the manifest
    /// declares `egress.enabled: true`; every default is resolved here, so
    /// the guard (S2) never sees an unset field.
    pub egress: Option<EgressSettings>,
    /// Host-held SSE settings (EDG-55): present whenever the manifest
    /// declares `sse`; every default is resolved here.
    pub sse: Option<SseSettings>,
    /// App secret names (EDG-38), from the manifest `secrets`; the values
    /// are injected from the EdgeR vault into the worker's `env` at spawn.
    pub secrets: Vec<String>,
    /// (EDG-66) `secretVersions` of the manifest.
    pub secret_versions: std::collections::BTreeMap<String, u32>,
    /// (EDG-152) The secrets that a version on workerd asks for, from the
    /// manifest or from its wrangler configuration; always empty for the other
    /// engines. Only to know what a process got: the start of one reads the
    /// files again and judges them against `secrets`, the declared ones.
    pub workerd_secrets: Vec<String>,
    /// (EDG-165) Where a version on workerd has its wrangler configuration, as
    /// the manifest declares it; `None` is the root of the version.
    pub wrangler_config: Option<String>,
    /// (EDG-153) What a version on workerd keeps, from its wrangler
    /// configuration; nothing for the other engines. Only to know which versions
    /// need a process or a floor: the start of one reads the files again.
    pub workerd_data: WorkerdDataUse,
    pub ttl_ms: u64,
    /// Optional maximum response-stream body duration; `Some(0)` disables it.
    pub stream_max_duration_ms: Option<u64>,
    pub timeout_ms: u64,
    pub idle_timeout_ms: u64,
    /// Grace budget (ms) for the beforeunload/waitUntil drain on graceful shutdown.
    pub shutdown_grace_ms: u64,
    pub max_requests: u32,
    pub concurrency: usize,
    pub min_processes: usize,
    pub max_processes: usize,
    /// Consecutive spawn/ready failures before opening the worker circuit.
    pub circuit_breaker_failures: u32,
    /// Circuit-breaker failure window and cooldown duration.
    pub cooldown_ms: u64,
    pub isolation: WorkerIsolation,
    /// Maximum persistent-worker requests waiting after all processes are busy.
    pub queue_limit: usize,
    /// Maximum time a persistent-worker request can wait for a process slot.
    pub queue_timeout_ms: u64,
    pub max_body_size_bytes: Option<u64>,
    pub low_memory: bool,
    /// (EDG-222) How many versions of the app stay; `None` follows the
    /// installation, and zero keeps them all.
    pub keep_versions: Option<u32>,
    /// Hard RSS cap (MB); process killed above it. Falls back to a low/normal default.
    pub memory_mb: Option<u32>,
    /// Soft RSS threshold (MB) for preventive recycle. Below `memory_mb`.
    pub rss_soft_mb: Option<u32>,
    /// Soft CPU-time budget (ms) for preventive recycle.
    pub cpu_soft_ms: Option<u64>,
    /// Hard CPU-time budget (ms); process killed above it.
    pub cpu_hard_ms: Option<u64>,
    /// Per-worker admission ceiling in requests/second (0/None = unlimited).
    pub rate_limit_rps: Option<u32>,
    pub auto_install: bool,
    pub deno_cache_mode: DenoCacheMode,
    /// Bind a genuine node:http server to a private Unix socket for frameworks
    /// that require complete IncomingMessage/ServerResponse semantics.
    pub node_http_proxy: bool,
    pub inject_base: bool,
    pub cron: Vec<crate::manifest::CronJob>,
    pub kind: Option<ExecutionKind>,
    pub fullstack: Option<FullstackConfig>,
}

impl WorkerConfig {
    /// (EDG-60) `settings` is what EdgeR keeps next to the files of the version.
    pub fn set_env(&mut self, settings: EnvSettings) {
        self.env_sources.settings = settings;
        self.env = self.env_sources.effective(&self.secrets);
    }
}

/// (EDG-153) Why a version on workerd needs the data folder of its app.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerdDataUse {
    /// A database, a store, a Durable Object or a queue.
    pub stores: bool,
    /// A Durable Object, whose alarm may fire, or the consumer of a queue.
    pub wakes: bool,
    /// `triggers.crons`: workerd keeps in the folder which ones already ran.
    pub crons: bool,
}

impl WorkerdDataUse {
    /// Whether a process of the version opens the folder. `crons` is
    /// `EDGER_CRON_ENABLED`.
    pub fn opens_folder(self, crons: bool) -> bool {
        self.stores || (crons && self.crons)
    }

    /// Whether the app has something to do without a visit, and so needs a
    /// process that never leaves.
    pub fn needs_process(self, crons: bool) -> bool {
        self.wakes || (crons && self.crons)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerHealthCheckConfig {
    pub path: String,
    pub method: String,
    pub mode: WorkerHealthCheckMode,
    pub timeout_ms: u64,
}

/// Normalized egress guard settings (EDG-38), present in the `WorkerConfig`
/// only when the manifest declares `egress.enabled: true`. With `egress`
/// absent or `enabled: false` the field is `None` and every other egress
/// manifest field is ignored. Invalid values are rejected earlier by the
/// manifest validation; the fallbacks below only apply when a field is
/// simply absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressSettings {
    /// Destination ports allowed by the guard.
    pub ports: Vec<u16>,
    /// Time to establish the outbound connection.
    pub connect_timeout_ms: u64,
    /// Time until the response headers arrive.
    pub headers_timeout_ms: u64,
    /// Time without body bytes before the guard cuts the stream (SSE).
    pub idle_timeout_ms: u64,
    /// Total time for the whole response, head to end.
    pub total_timeout_ms: u64,
    /// Response body cap in bytes.
    pub max_response_bytes: u64,
    /// Simultaneous outbound calls per worker version.
    pub max_concurrent: u32,
}

/// Normalized host-held SSE settings (EDG-55), present in the `WorkerConfig`
/// whenever the manifest declares `sse`. The manifest validation rejected
/// every invalid value earlier; the fallbacks only cover absent fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseSettings {
    /// Maximum simultaneous subscribers of this app (the host ceiling is
    /// applied by the broker, not here).
    pub max_connections: u32,
    /// Routes that accept `publish` directives.
    pub publish: Vec<SseRoutePattern>,
    /// Routes that open a subscription.
    pub subscribe: Vec<SseRoutePattern>,
    /// Subscription lifetime before the client is told to reconnect.
    pub ttl_ms: u64,
}

/// Why an SSE route was refused. The messages are static and never echo the
/// input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseRoutePatternError {
    /// Empty route, or one that does not start with `/`.
    NotAbsolute,
    /// Control character (including DEL).
    ControlCharacter,
    /// One of `%`, `?`, `#`.
    ForbiddenCharacter,
    /// `*` anywhere but the final `/*`.
    MisplacedWildcard,
    /// A `:param` segment.
    ParamSegment,
}

impl SseRoutePatternError {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotAbsolute => "sse routes must start with /",
            Self::ControlCharacter => "sse routes must not contain control characters",
            Self::ForbiddenCharacter => "sse routes must not contain %, ? or #",
            Self::MisplacedWildcard => "sse routes may use * only as the final /* segment",
            Self::ParamSegment => "sse routes must not use :param segments",
        }
    }
}

/// A worker-relative SSE route (EDG-55). Without `*` it matches by equality;
/// a final `/*` matches by whole segments (`/a/*` matches `/a/b` and
/// `/a/b/c`, never `/a`, `/a/` or `/ab`). The path is compared as received,
/// without percent-decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseRoutePattern {
    /// Literal route, or for a wildcard the prefix including its final `/`.
    base: String,
    wildcard: bool,
}

impl SseRoutePattern {
    pub fn parse(input: &str) -> Result<Self, SseRoutePatternError> {
        if !input.starts_with('/') {
            return Err(SseRoutePatternError::NotAbsolute);
        }
        if input.chars().any(char::is_control) {
            return Err(SseRoutePatternError::ControlCharacter);
        }
        if input.contains(['%', '?', '#']) {
            return Err(SseRoutePatternError::ForbiddenCharacter);
        }
        let (literal, wildcard) = match input.strip_suffix("/*") {
            Some(head) => (head, true),
            None => (input, false),
        };
        if literal.contains('*') {
            return Err(SseRoutePatternError::MisplacedWildcard);
        }
        if literal.split('/').any(|segment| segment.starts_with(':')) {
            return Err(SseRoutePatternError::ParamSegment);
        }
        let base = if wildcard {
            format!("{literal}/")
        } else {
            literal.to_string()
        };
        Ok(Self { base, wildcard })
    }

    /// Pure match of an already worker-relative, still percent-encoded path.
    pub fn matches(&self, path: &str) -> bool {
        if self.wildcard {
            path.len() > self.base.len() && path.starts_with(&self.base)
        } else {
            path == self.base
        }
    }

    /// Whether every path this route can match lies under `prefix` (a
    /// canonical API prefix such as `/api`), by whole segments.
    pub fn is_under(&self, prefix: &str) -> bool {
        let literal = if self.wildcard {
            &self.base[..self.base.len() - 1]
        } else {
            self.base.as_str()
        };
        literal == prefix
            || literal
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    /// The route as written in the manifest.
    pub fn to_route_string(&self) -> String {
        if self.wildcard {
            format!("{}*", self.base)
        } else {
            self.base.clone()
        }
    }
}

/// Normalized opt-in process warmup (EDG-15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerWarmupConfig {
    pub path: String,
    /// Wall-clock budget of the warmup dispatch; applied by the isolate.
    /// Absent or unparseable `timeout` normalizes to the 10 s default.
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullstackConfig {
    pub adapter: String,
    pub ssr_entrypoint: Option<String>,
    pub client_dir: Option<String>,
    pub asset_prefixes: Vec<String>,
    pub base_path: FullstackBasePath,
    /// Normalized WASM backend (EDG-53); `Some` only for `adapter: wasm`
    /// with a complete `wasmBackend` manifest object.
    pub wasm_backend: Option<WasmBackendConfig>,
}

/// Normalized `wasmBackend` of a fullstack SPA (EDG-53). Values come from a
/// manifest that already passed `validate_worker_manifest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmBackendConfig {
    pub entrypoint: String,
    pub api_prefix: String,
}

impl WasmBackendConfig {
    /// Pure per-segment API predicate over a request *pathname* (no query):
    /// `/api` and `/api/...` match, `/apix` does not.
    pub fn is_api_path(&self, path: &str) -> bool {
        self.strip_api_prefix(path).is_some()
    }

    /// Pathname handed to the WASM handler: the prefix is removed and `/api`
    /// becomes `/`. `None` when `path` is outside the API prefix. Query and
    /// other request fields are the caller's; no HTTP parsing happens here.
    pub fn strip_api_prefix<'a>(&self, path: &'a str) -> Option<&'a str> {
        let rest = path.strip_prefix(self.api_prefix.as_str())?;
        if rest.is_empty() {
            Some("/")
        } else if rest.starts_with('/') {
            Some(rest)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FullstackBasePath {
    Auto,
    Fixed(String),
}

/// Parse a duration manifest field to milliseconds (Buntime `parseDurationToMs`):
/// a non-negative integer is seconds, a string goes through
/// `parse_duration_string_to_ms`. Floats, booleans, nulls, negative numbers,
/// sequences and mappings are accepted by the manifest and yield `None`
/// (the field's default applies).
pub fn parse_duration_to_ms(value: &DurationValue) -> Option<u64> {
    match value {
        // (EDG-36) checked: a value whose millisecond form does not fit
        // `u64` is invalid (`None`), not a wrap (release) or a panic (debug).
        DurationValue::Number(n) => n.as_u64().and_then(|secs| secs.checked_mul(1000)),
        DurationValue::String(s) => parse_duration_string_to_ms(s),
        _ => None,
    }
}

/// Parse duration text like `30s`, `5m`, `1h` to milliseconds. A value whose
/// millisecond form does not fit `u64` yields `None` (invalid), not a
/// wrapped value or a panic (EDG-36).
pub fn parse_duration_string_to_ms(input: &str) -> Option<u64> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(secs) = input.parse::<u64>() {
        return secs.checked_mul(1000);
    }
    if let Some(stripped) = input.strip_suffix("ms") {
        return stripped.parse().ok();
    }
    // By suffix and not by position: the last character may take more than one
    // byte (EDG-140).
    let (number, unit_ms) = [('s', 1_000), ('m', 60_000), ('h', 3_600_000)]
        .into_iter()
        .find_map(|(unit, unit_ms)| Some((input.strip_suffix(unit)?, unit_ms)))?;
    // (EDG-36) checked: an overflow yields `None` (the field's default
    // applies), never a wrap or a panic.
    number.parse::<u64>().ok()?.checked_mul(unit_ms)
}

/// Parse size string like `10mb` to bytes (Buntime `parseSizeToBytes`). A
/// value whose byte form does not fit `u64` yields `None` (invalid), not a
/// wrapped value or a panic (EDG-38, same treatment as the EDG-36
/// durations).
pub fn parse_size_to_bytes(input: &str) -> Option<u64> {
    let input = input.trim().to_ascii_lowercase();
    if input.is_empty() {
        return None;
    }
    if let Ok(n) = input.parse::<u64>() {
        return Some(n);
    }
    const UNITS: [(&str, u64); 4] = [
        ("kb", 1024),
        ("mb", 1024 * 1024),
        ("gb", 1024 * 1024 * 1024),
        ("b", 1),
    ];
    for (suffix, mult) in UNITS {
        if let Some(num) = input.strip_suffix(suffix) {
            let n: u64 = num.trim().parse().ok()?;
            // (EDG-38) checked: a size whose byte form does not fit `u64`
            // is invalid (`None`), not a wrap (release) or a panic (debug).
            return n.checked_mul(mult);
        }
    }
    None
}

/// A value a manifest declares and the normalization cannot use, so the default
/// of the field, or the inferred kind, takes its place (EDG-140).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredValue {
    /// Name of the field in the manifest, such as `warmup.timeout`.
    pub field: &'static str,
    /// What was declared, whole: shorten and escape it before showing it.
    pub value: String,
    /// What the field takes.
    pub expected: String,
}

/// The `kind`, durations, sizes and names of variables and secrets of `manifest`
/// that `parse_worker_config` or the start of the process ignores. The ones that `validate_worker_manifest` refuses (`healthCheck`,
/// `sse`, `egress`) and an absent or `null` field are not here. An install
/// refuses these values; a version already on disk loads without them.
pub fn ignored_manifest_values(manifest: &WorkerManifest) -> Vec<IgnoredValue> {
    let mut ignored = Vec::new();
    if let Some(kind) = manifest.kind.as_deref() {
        // Never a known value, but its app is static when the entrypoint is a
        // page, so ignoring it changes nothing. With another entrypoint it is
        // ignored: the app runs that file, and must never serve it as a page.
        let static_spa = kind.trim().eq_ignore_ascii_case("static-spa")
            && matches!(
                infer_execution_kind(manifest),
                ExecutionKind::StaticSpa { .. }
            );
        if ExecutionKind::from_manifest_kind(kind).is_none() && !static_spa {
            ignored.push(IgnoredValue {
                field: "kind",
                value: kind.to_owned(),
                expected: format!("one of: {}", ACCEPTED_KINDS.join(", ")),
            });
        }
    }
    let warmup_timeout = manifest
        .warmup
        .as_ref()
        .and_then(|warmup| warmup.timeout.as_ref());
    for (field, value) in [
        ("timeout", manifest.timeout.as_ref()),
        ("idleTimeout", manifest.idle_timeout.as_ref()),
        ("warmup.timeout", warmup_timeout),
    ] {
        if let Some(value) = value.filter(|value| parse_duration_string_to_ms(value).is_none()) {
            ignored.push(ignored_duration(field, value.clone()));
        }
    }
    for (field, value) in [
        ("ttl", &manifest.ttl),
        ("streamTimeout", &manifest.stream_timeout),
        ("shutdownGrace", &manifest.shutdown_grace),
        ("cooldown", &manifest.cooldown),
        ("queueTimeout", &manifest.queue_timeout),
    ] {
        let Some(value) = value.as_ref() else {
            continue;
        };
        if matches!(value, DurationValue::Null) || parse_duration_to_ms(value).is_some() {
            continue;
        }
        let declared = match value {
            DurationValue::Number(number) => number.to_string(),
            DurationValue::String(text) => text.clone(),
            DurationValue::Bool(flag) => flag.to_string(),
            DurationValue::Null => continue,
            DurationValue::Sequence(_) => "a list".into(),
            DurationValue::Mapping(_) => "a map".into(),
        };
        ignored.push(ignored_duration(field, declared));
    }
    if let Some(size) = manifest.max_body_size.as_ref() {
        if parse_size_to_bytes(size).is_none() {
            ignored.push(IgnoredValue {
                field: "maxBodySize",
                value: size.clone(),
                expected: "a whole number of bytes, or one with b, kb, mb or gb, such as 10mb"
                    .into(),
            });
        }
    }
    let env = manifest.env.iter().flat_map(|env| env.keys());
    let secrets = manifest.secrets.iter().flatten();
    let names = env.map(|name| ("env", name));
    let names = names.chain(secrets.map(|name| ("secrets", name)));
    let mut reserved: Vec<_> = names
        .filter(|(_, name)| is_process_env_name(name))
        .collect();
    reserved.sort();
    ignored.extend(reserved.into_iter().map(|(field, name)| IgnoredValue {
        field,
        value: name.clone(),
        expected:
            "only names that neither the system nor Deno reads for itself (LD_, DENO_)".into(),
    }));
    ignored
}

fn ignored_duration(field: &'static str, value: String) -> IgnoredValue {
    IgnoredValue {
        field,
        value,
        expected: "a whole number of seconds, or one with ms, s, m or h, such as 500ms or 30s"
            .into(),
    }
}

/// Infer execution kind from manifest fields (Buntime getEntrypoint + wrapper rules).
pub fn infer_execution_kind(manifest: &WorkerManifest) -> ExecutionKind {
    if let Some(ref kind) = manifest.kind {
        if let Some(parsed) =
            ExecutionKind::from_manifest_kind_with_adapter(kind, manifest.adapter.as_deref())
        {
            return match parsed {
                ExecutionKind::WasmModule { entry: None } => ExecutionKind::WasmModule {
                    entry: manifest.entrypoint.clone(),
                },
                ExecutionKind::StaticSpa { .. } => ExecutionKind::StaticSpa {
                    inject_base: manifest.inject_base.unwrap_or(true),
                },
                other => other,
            };
        }
    }
    if let Some(ref entry) = manifest.entrypoint {
        if entry.ends_with(".html") {
            return ExecutionKind::StaticSpa {
                inject_base: manifest.inject_base.unwrap_or(true),
            };
        }
        if entry.ends_with(".wasm") || entry.ends_with(".wat") {
            return ExecutionKind::WasmModule {
                entry: Some(entry.clone()),
            };
        }
    }
    ExecutionKind::FetchHandler
}

pub fn fullstack_config_from_manifest(manifest: &WorkerManifest) -> Option<FullstackConfig> {
    let kind = manifest.kind.as_deref()?;
    let is_fullstack = matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "ssr" | "fullstack"
    );
    if !is_fullstack {
        return None;
    }

    let adapter = manifest
        .adapter
        .as_deref()
        .and_then(normalize_fullstack_adapter)
        .unwrap_or("")
        .to_string();
    let asset_prefixes = if manifest.asset_prefixes.is_empty() {
        default_fullstack_asset_prefixes(&adapter, manifest.client_dir.is_some())
    } else {
        manifest
            .asset_prefixes
            .iter()
            .filter_map(|prefix| normalize_asset_prefix(prefix))
            .collect()
    };

    // The WASM adapter keeps its backend in `wasmBackend`; the top-level
    // `entrypoint`/`ssrEntrypoint` are never converted into an SSR JS entry.
    let is_wasm = adapter == WASM_FULLSTACK_ADAPTER;
    let wasm_backend = if is_wasm {
        manifest.wasm_backend.as_ref().and_then(|backend| {
            Some(WasmBackendConfig {
                entrypoint: backend.entrypoint.clone()?,
                api_prefix: backend.api_prefix.clone()?,
            })
        })
    } else {
        None
    };

    Some(FullstackConfig {
        adapter,
        ssr_entrypoint: if is_wasm {
            None
        } else {
            manifest
                .ssr_entrypoint
                .clone()
                .or_else(|| manifest.entrypoint.clone())
        },
        client_dir: manifest.client_dir.clone(),
        asset_prefixes,
        base_path: normalize_fullstack_base_path(manifest.base_path.as_deref()),
        wasm_backend,
    })
}

fn default_fullstack_asset_prefixes(adapter: &str, has_client_dir: bool) -> Vec<String> {
    match adapter {
        "astro" if has_client_dir => ["/_astro/", "/favicon.ico", "/robots.txt"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "lume" if has_client_dir => vec!["/".to_string()],
        "nuxt" if has_client_dir => ["/_nuxt/", "/favicon.ico", "/robots.txt"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "solidstart" if has_client_dir => ["/_build/", "/favicon.ico", "/robots.txt"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "remix" if has_client_dir => ["/assets/", "/favicon.ico", "/robots.txt"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "tanstack" => [
            "/assets/",
            "/favicon.ico",
            "/logo192.png",
            "/logo512.png",
            "/manifest.json",
            "/robots.txt",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        "hono" if has_client_dir => ["/assets/", "/favicon.ico", "/manifest.json", "/robots.txt"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn normalize_asset_prefix(prefix: &str) -> Option<String> {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefixed = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    if prefixed == "/" {
        Some(prefixed)
    } else {
        Some(prefixed.trim_end_matches('/').to_string())
    }
}

fn normalize_fullstack_base_path(value: Option<&str>) -> FullstackBasePath {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return FullstackBasePath::Auto;
    };
    if value.eq_ignore_ascii_case("auto") {
        return FullstackBasePath::Auto;
    }
    let normalized = if value == "/" {
        "/".to_string()
    } else {
        format!("/{}", value.trim_matches('/'))
    };
    FullstackBasePath::Fixed(normalized)
}

/// Explicit JS/TS and SPA workers default to a sliding TTL (persistent) instead
/// of ephemeral. A StaticSpa is a pure file server; a FetchHandler/RoutesTable
/// is backed by a persistent Deno process (Epic 15) whose whole value is being
/// reused across requests. Bare legacy manifests without `ttl`, `kind`, or an
/// `entrypoint` stay ephemeral because the parser cannot prove they should use
/// the warm process path.
const WARM_WORKER_DEFAULT_TTL_MS: u64 = 300_000;
/// Default warmup (EDG-15) dispatch budget when the manifest `warmup`
/// timeout is absent or does not parse.
const DEFAULT_WARMUP_TIMEOUT_MS: u64 = 10_000;
/// Small non-zero queue depth preserves 18.A's default "wait briefly" behavior
/// while bounding memory and surfacing overload under sustained saturation.
const DEFAULT_WORKER_QUEUE_LIMIT: usize = 8;
/// Short persistent-worker queue wait before reporting capacity timeout.
const DEFAULT_WORKER_QUEUE_TIMEOUT_MS: u64 = 1_000;
const DEFAULT_CIRCUIT_BREAKER_FAILURES: u32 = 3;
const DEFAULT_CIRCUIT_BREAKER_COOLDOWN_MS: u64 = 30_000;
/// Default request body cap when a worker manifest does not override it.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

// Egress guard defaults (EDG-38): HTTPS only; connect 5 s; headers and idle
// 30 s; total 5 min; 100 MiB response cap; 8 concurrent calls per worker
// version.
pub const DEFAULT_EGRESS_PORTS: [u16; 1] = [443];
pub const DEFAULT_EGRESS_CONNECT_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_EGRESS_HEADERS_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_EGRESS_IDLE_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_EGRESS_TOTAL_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_EGRESS_MAX_RESPONSE_BYTES: u64 = 100 * 1024 * 1024;
pub const DEFAULT_EGRESS_MAX_CONCURRENT: u32 = 8;

/// Normalize the manifest `egress` field: `Some` only when
/// `enabled: true`; absent fields resolve to the guard defaults (invalid
/// values are rejected by the manifest validation before this runs).
fn normalize_egress(manifest: &EgressManifest) -> Option<EgressSettings> {
    if !manifest.enabled.unwrap_or(false) {
        return None;
    }
    Some(EgressSettings {
        ports: manifest
            .ports
            .clone()
            .unwrap_or_else(|| DEFAULT_EGRESS_PORTS.to_vec()),
        connect_timeout_ms: manifest
            .connect_timeout
            .as_deref()
            .and_then(parse_duration_string_to_ms)
            .unwrap_or(DEFAULT_EGRESS_CONNECT_TIMEOUT_MS),
        headers_timeout_ms: manifest
            .headers_timeout
            .as_deref()
            .and_then(parse_duration_string_to_ms)
            .unwrap_or(DEFAULT_EGRESS_HEADERS_TIMEOUT_MS),
        idle_timeout_ms: manifest
            .idle_timeout
            .as_deref()
            .and_then(parse_duration_string_to_ms)
            .unwrap_or(DEFAULT_EGRESS_IDLE_TIMEOUT_MS),
        total_timeout_ms: manifest
            .total_timeout
            .as_deref()
            .and_then(parse_duration_string_to_ms)
            .unwrap_or(DEFAULT_EGRESS_TOTAL_TIMEOUT_MS),
        max_response_bytes: manifest
            .max_response_bytes
            .as_deref()
            .and_then(parse_size_to_bytes)
            .unwrap_or(DEFAULT_EGRESS_MAX_RESPONSE_BYTES),
        max_concurrent: manifest
            .max_concurrent
            .unwrap_or(DEFAULT_EGRESS_MAX_CONCURRENT),
    })
}

// SSE defaults (EDG-55): 5 min subscription lifetime, 256 subscribers per app.
pub const DEFAULT_SSE_TTL_MS: u64 = 300_000;
pub const DEFAULT_SSE_MAX_CONNECTIONS: u32 = 256;

/// Normalize the manifest `sse` field: present whenever declared; absent
/// fields resolve to the defaults (invalid values are rejected by the
/// manifest validation before this runs, so an unparseable route is dropped
/// here only defensively).
fn normalize_sse(manifest: &SseManifest) -> SseSettings {
    let routes = |list: &[String]| {
        list.iter()
            .filter_map(|route| SseRoutePattern::parse(route).ok())
            .collect::<Vec<_>>()
    };
    SseSettings {
        max_connections: manifest
            .max_connections
            .unwrap_or(DEFAULT_SSE_MAX_CONNECTIONS),
        publish: routes(&manifest.publish),
        subscribe: routes(&manifest.subscribe),
        ttl_ms: manifest
            .ttl
            .as_ref()
            .and_then(parse_duration_to_ms)
            .unwrap_or(DEFAULT_SSE_TTL_MS),
    }
}

pub fn effective_max_body_size_bytes(config: &WorkerConfig) -> u64 {
    config.max_body_size_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES)
}

pub fn effective_max_body_size_bytes_usize(config: &WorkerConfig) -> usize {
    usize::try_from(effective_max_body_size_bytes(config)).unwrap_or(usize::MAX)
}

fn normalize_allow_net(hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .flat_map(|host| host.split(','))
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_string)
        .collect()
}

/// Host aliases a manifest declares for vhost routing, filtered to the
/// entries the index's vhost normalization would keep (EDG-27): an entry
/// that normalizes to empty (blank, or only a port / trailing DNS dot) owns
/// no host and is dropped, so `hosts: [""]` behaves like no `hosts` at all.
fn declared_host_aliases(manifest: &WorkerManifest) -> Vec<String> {
    manifest
        .hosts
        .iter()
        .filter(|host| !normalized_host_is_empty(host.as_str()))
        .cloned()
        .collect()
}

/// Emptiness mirror of the vhost alias normalization (the port is stripped
/// before the trailing DNS dot): `""`, `"."` and `".:443"` own no host.
fn normalized_host_is_empty(host: &str) -> bool {
    let trimmed = host.trim();
    let without_port = match trimmed.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            name
        }
        _ => trimmed,
    };
    without_port.trim_end_matches('.').is_empty()
}

/// Normalize manifest into runtime `WorkerConfig`.
pub fn parse_worker_config(manifest: &WorkerManifest) -> WorkerConfig {
    let kind = infer_execution_kind(manifest);
    let has_explicit_runtime = manifest.kind.is_some() || manifest.entrypoint.is_some();
    let default_ttl_ms = if has_explicit_runtime
        && matches!(
            kind,
            ExecutionKind::StaticSpa { .. }
                | ExecutionKind::FetchHandler
                | ExecutionKind::RoutesTable
                | ExecutionKind::Fullstack { .. }
        ) {
        WARM_WORKER_DEFAULT_TTL_MS
    } else {
        0
    };
    let ttl_ms = manifest
        .ttl
        .as_ref()
        .and_then(parse_duration_to_ms)
        .unwrap_or(default_ttl_ms);
    let stream_max_duration_ms = manifest
        .stream_timeout
        .as_ref()
        .and_then(parse_duration_to_ms);

    let timeout_ms = manifest
        .timeout
        .as_ref()
        .and_then(|s| parse_duration_string_to_ms(s))
        .unwrap_or(30_000);

    let idle_timeout_ms = manifest
        .idle_timeout
        .as_ref()
        .and_then(|s| parse_duration_string_to_ms(s))
        .unwrap_or(60_000);

    // Grace budget for the graceful shutdown drain (beforeunload + waitUntil).
    // Default 0 = fire beforeunload but do not wait for async waitUntil work
    // (opt-in via manifest `shutdownGrace`), keeping recycle latency unchanged.
    let shutdown_grace_ms = manifest
        .shutdown_grace
        .as_ref()
        .and_then(parse_duration_to_ms)
        .unwrap_or(0);

    let max_body_size_bytes = manifest
        .max_body_size
        .as_ref()
        .and_then(|s| parse_size_to_bytes(s));

    let max_processes = manifest
        .max_processes
        .or(manifest.concurrency)
        .unwrap_or(1)
        .max(1);
    let concurrency = manifest
        .concurrency
        .unwrap_or(max_processes)
        .clamp(1, max_processes);
    let min_processes = manifest.min_processes.unwrap_or(0).min(max_processes);
    let queue_timeout_ms = manifest
        .queue_timeout
        .as_ref()
        .and_then(parse_duration_to_ms)
        .unwrap_or(DEFAULT_WORKER_QUEUE_TIMEOUT_MS);
    let cooldown_ms = manifest
        .cooldown
        .as_ref()
        .and_then(parse_duration_to_ms)
        .unwrap_or(DEFAULT_CIRCUIT_BREAKER_COOLDOWN_MS);
    let isolation = manifest.isolation.unwrap_or_default();
    let max_requests = if isolation == WorkerIsolation::Oneshot {
        1
    } else {
        manifest.max_requests.unwrap_or(0)
    };

    let fullstack = fullstack_config_from_manifest(manifest);
    // Fullstack workers declare their SSR module via `ssrEntrypoint`, not the
    // top-level `entrypoint`. The process backend spawns eagerly (Supervisor::spawn
    // → Isolate::prepare) using this raw config BEFORE the per-request fullstack
    // transform (`prepare_fullstack_request`) wires the entrypoint, so mirror the
    // SSR entrypoint here — otherwise the Deno process spawns with no entrypoint and
    // fails resolution with UDS_ENTRYPOINT_MISSING before ever serving a request.
    let entrypoint = manifest
        .entrypoint
        .clone()
        .or_else(|| fullstack.as_ref().and_then(|f| f.ssr_entrypoint.clone()));

    let env = manifest.env.iter().flatten();
    let env_sources = EnvSources {
        manifest: env
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        settings: EnvSettings::default(),
    };
    WorkerConfig {
        enabled: manifest.enabled.unwrap_or(true),
        visibility: manifest.visibility,
        log_path: manifest.log_path,
        hosts: declared_host_aliases(manifest),
        name_route: manifest.name_route,
        worker_dir: None,
        entrypoint,
        release_command: manifest.release.clone(),
        health_check: manifest
            .health_check
            .as_ref()
            .map(|check| WorkerHealthCheckConfig {
                path: check.path.clone(),
                method: check
                    .method
                    .clone()
                    .unwrap_or_else(|| "GET".into())
                    .to_ascii_uppercase(),
                mode: check.mode,
                timeout_ms: check
                    .timeout
                    .as_deref()
                    .and_then(parse_duration_string_to_ms)
                    .unwrap_or(2_000),
            }),
        warmup: manifest.warmup.as_ref().map(|warmup| WorkerWarmupConfig {
            path: warmup.path.clone(),
            timeout_ms: warmup
                .timeout
                .as_deref()
                .and_then(parse_duration_string_to_ms)
                .unwrap_or(DEFAULT_WARMUP_TIMEOUT_MS),
        }),
        env: env_sources.effective(manifest.secrets.as_deref().unwrap_or_default()),
        env_sources,
        env_prefix: manifest.env_prefix.clone(),
        public_env: manifest.public_env.clone(),
        allow_net: manifest
            .allow_net
            .as_deref()
            .map(normalize_allow_net)
            .or_else(|| manifest.allow_net.as_ref().map(|_| Vec::new())),
        egress: manifest.egress.as_ref().and_then(normalize_egress),
        sse: manifest.sse.as_ref().map(normalize_sse),
        secrets: manifest.secrets.clone().unwrap_or_default(),
        secret_versions: manifest.secret_versions.clone().unwrap_or_default(),
        workerd_secrets: Vec::new(),
        wrangler_config: manifest.wrangler_config.clone(),
        workerd_data: WorkerdDataUse::default(),
        ttl_ms,
        stream_max_duration_ms,
        timeout_ms,
        idle_timeout_ms,
        shutdown_grace_ms,
        max_requests,
        concurrency,
        min_processes,
        max_processes,
        circuit_breaker_failures: manifest
            .circuit_breaker_failures
            .unwrap_or(DEFAULT_CIRCUIT_BREAKER_FAILURES),
        cooldown_ms,
        isolation,
        queue_limit: manifest.queue_limit.unwrap_or(DEFAULT_WORKER_QUEUE_LIMIT),
        queue_timeout_ms,
        max_body_size_bytes,
        low_memory: manifest.low_memory.unwrap_or(false),
        keep_versions: manifest.keep_versions,
        memory_mb: manifest.memory_mb,
        rss_soft_mb: manifest.rss_soft_mb,
        cpu_soft_ms: manifest.cpu_soft_ms,
        cpu_hard_ms: manifest.cpu_hard_ms,
        rate_limit_rps: manifest.rate_limit_rps,
        auto_install: manifest.auto_install.unwrap_or(false),
        deno_cache_mode: manifest.deno_cache_mode.unwrap_or_default(),
        node_http_proxy: manifest.node_http_proxy,
        inject_base: manifest.inject_base.unwrap_or(true),
        cron: manifest.cron.clone().unwrap_or_default(),
        kind: Some(kind),
        fullstack,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // (EDG-140) The list that a refusal shows is the list that is accepted.
    #[test]
    fn every_accepted_kind_is_known_and_declares_nothing_ignored() {
        for kind in ACCEPTED_KINDS {
            assert!(ExecutionKind::from_manifest_kind(kind).is_some(), "{kind}");
            let manifest = WorkerManifest {
                kind: Some(kind.into()),
                ..Default::default()
            };
            assert_eq!(ignored_manifest_values(&manifest), [], "{kind}");
        }
        assert_eq!(ignored_manifest_values(&WorkerManifest::default()), []);
    }

    // It was never a known value: the entrypoint decides, as before.
    #[test]
    fn static_spa_is_static_only_when_the_entrypoint_is_a_page() {
        for (kind, entrypoint, is_static) in [
            ("static-spa", "index.html", true),
            (" Static-SPA ", "app/main.html", true),
            ("static-spa", "index.ts", false),
            ("static-spa", "index.wasm", false),
            ("static_spa", "index.html", false),
        ] {
            let manifest = WorkerManifest {
                kind: Some(kind.into()),
                entrypoint: Some(entrypoint.into()),
                ..Default::default()
            };
            let ignored = ignored_manifest_values(&manifest);
            assert_eq!(ignored.is_empty(), is_static, "{kind} {entrypoint}");
            assert_eq!(
                matches!(
                    infer_execution_kind(&manifest),
                    ExecutionKind::StaticSpa { .. }
                ),
                entrypoint.ends_with(".html"),
                "{kind} {entrypoint}"
            );
        }
    }

    #[test]
    fn a_duration_or_size_that_ends_in_a_wide_character_is_not_accepted() {
        for text in [
            "30\u{e9}",
            "30\u{20ac}",
            "\u{20ac}",
            "30s\u{1f600}",
            "30\u{ff53}",
        ] {
            assert_eq!(parse_duration_string_to_ms(text), None, "{text}");
            assert_eq!(parse_size_to_bytes(text), None, "{text}");
        }
    }

    #[test]
    fn a_name_that_is_of_the_process_is_reported_and_the_app_does_not_get_it() {
        let env = ["LD_PRELOAD", "DENO_V8_FLAGS", "DENO_ENV", "PORT_X"];
        let manifest = WorkerManifest {
            env: Some(env.map(|name| (name.into(), "x".into())).into()),
            secrets: Some(vec!["LD_AUDIT".into(), "KEY".into()]),
            ..Default::default()
        };
        let ignored = ignored_manifest_values(&manifest);
        let ignored: Vec<_> = ignored.iter().map(|it| (it.field, &*it.value)).collect();
        assert_eq!(
            ignored,
            [
                ("env", "DENO_V8_FLAGS"),
                ("env", "LD_PRELOAD"),
                ("secrets", "LD_AUDIT")
            ]
        );
        let mut env: Vec<_> = parse_worker_config(&manifest).env.into_keys().collect();
        env.sort();
        assert_eq!(env, ["DENO_ENV", "PORT_X"]);
    }

    #[test]
    fn a_null_duration_is_absent_and_a_whole_value_is_reported() {
        let long = "x".repeat(1_000);
        let manifest = WorkerManifest {
            ttl: Some(DurationValue::Null),
            cooldown: Some(DurationValue::String(long.clone())),
            ..Default::default()
        };
        let ignored = ignored_manifest_values(&manifest);
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert_eq!((ignored[0].field, &ignored[0].value), ("cooldown", &long));
    }

    /// (EDG-36) a duration string whose millisecond value overflows `u64`
    /// is invalid (`None`) — not a panic (debug) nor a wrapped value
    /// (release). Each input overflows on its own unit path.
    #[test]
    fn duration_strings_beyond_u64_millis_are_invalid() {
        // 18446744073709552 s (and bare seconds) = u64::MAX / 1000 + 1 s:
        // `secs * 1000` overflows.
        assert_eq!(parse_duration_string_to_ms("18446744073709552s"), None);
        assert_eq!(parse_duration_string_to_ms("18446744073709552"), None);
        // 307445734561826 * 60 already overflows `u64` (the `m` path).
        assert_eq!(parse_duration_string_to_ms("307445734561826m"), None);
        // 5124095576030432 * 60 overflows on the first `h` step.
        assert_eq!(parse_duration_string_to_ms("5124095576030432h"), None);
    }

    /// (EDG-36) the boundary values that still fit keep parsing to the
    /// exact millisecond value (no off-by-one at the `u64` edge).
    #[test]
    fn duration_strings_at_the_u64_boundary_still_parse() {
        let secs = u64::MAX / 1000;
        let expected = secs * 1000;
        assert_eq!(
            parse_duration_string_to_ms(&format!("{secs}s")),
            Some(expected)
        );
        assert_eq!(
            parse_duration_string_to_ms(&format!("{secs}")),
            Some(expected)
        );
        let minutes = u64::MAX / 60 / 1000;
        assert_eq!(
            parse_duration_string_to_ms(&format!("{minutes}m")),
            Some(minutes * 60 * 1000)
        );
        let hours = u64::MAX / 60 / 60 / 1000;
        assert_eq!(
            parse_duration_string_to_ms(&format!("{hours}h")),
            Some(hours * 60 * 60 * 1000)
        );
    }

    /// (EDG-36) the `DurationValue::Number` seconds form is checked too:
    /// `u64::MAX / 1000 + 1` seconds is invalid; the boundary fits.
    #[test]
    fn duration_numbers_beyond_u64_millis_are_invalid() {
        let overflow = DurationValue::Number(serde_json::Number::from(u64::MAX / 1000 + 1));
        assert_eq!(parse_duration_to_ms(&overflow), None);
        let edge = u64::MAX / 1000;
        let boundary = DurationValue::Number(serde_json::Number::from(edge));
        assert_eq!(parse_duration_to_ms(&boundary), Some(edge * 1000));
    }

    // --- (EDG-38) egress and secrets normalization ----------------------------------------------------

    fn egress_manifest(egress: crate::manifest::EgressManifest) -> WorkerManifest {
        WorkerManifest {
            name: "egress-normalize".into(),
            version: Some("1.0.0".into()),
            entrypoint: Some("index.ts".into()),
            allow_net: Some(vec!["api.example.test:443".into()]),
            egress: Some(egress),
            ..Default::default()
        }
    }

    /// (EDG-38) `egress.enabled: true` with no other field resolves every
    /// value to the guard defaults; `enabled: false` and an absent `egress`
    /// both normalize to `None`.
    #[test]
    fn egress_enabled_normalizes_to_the_defaults() {
        let config = parse_worker_config(&egress_manifest(crate::manifest::EgressManifest {
            enabled: Some(true),
            ..Default::default()
        }));
        assert_eq!(
            config.egress,
            Some(EgressSettings {
                ports: vec![443],
                connect_timeout_ms: 5_000,
                headers_timeout_ms: 30_000,
                idle_timeout_ms: 30_000,
                total_timeout_ms: 300_000,
                max_response_bytes: 100 * 1024 * 1024,
                max_concurrent: 8,
            })
        );

        let disabled = parse_worker_config(&egress_manifest(crate::manifest::EgressManifest {
            enabled: Some(false),
            ports: Some(vec![8443]),
            connect_timeout: Some("1s".into()),
            max_concurrent: Some(1),
            ..Default::default()
        }));
        assert_eq!(disabled.egress, None, "enabled: false ignores the rest");

        let absent = parse_worker_config(&WorkerManifest {
            name: "plain".into(),
            ..Default::default()
        });
        assert_eq!(absent.egress, None);
    }

    /// (EDG-38) the present egress fields override the defaults.
    #[test]
    fn egress_present_fields_override_the_defaults() {
        let config = parse_worker_config(&egress_manifest(crate::manifest::EgressManifest {
            enabled: Some(true),
            ports: Some(vec![443, 8443]),
            connect_timeout: Some("10s".into()),
            headers_timeout: Some("1m".into()),
            idle_timeout: Some("45s".into()),
            total_timeout: Some("10m".into()),
            max_response_bytes: Some("1gb".into()),
            max_concurrent: Some(16),
        }));
        assert_eq!(
            config.egress,
            Some(EgressSettings {
                ports: vec![443, 8443],
                connect_timeout_ms: 10_000,
                headers_timeout_ms: 60_000,
                idle_timeout_ms: 45_000,
                total_timeout_ms: 600_000,
                max_response_bytes: 1024 * 1024 * 1024,
                max_concurrent: 16,
            })
        );
    }

    /// (EDG-38) `secrets` normalize to the `WorkerConfig` list (empty when
    /// absent).
    #[test]
    fn secrets_normalize_into_the_config() {
        let config = parse_worker_config(&WorkerManifest {
            name: "secrets-normalize".into(),
            secrets: Some(vec!["BYOK_MASTER_KEY".into(), "OTHER".into()]),
            ..Default::default()
        });
        assert_eq!(config.secrets, vec!["BYOK_MASTER_KEY", "OTHER"]);
        assert_eq!(
            parse_worker_config(&WorkerManifest::default()).secrets,
            Vec::<String>::new()
        );
    }

    /// (EDG-38) a manifest without `egress` and without `secrets` normalizes
    /// to the same `WorkerConfig` as before this slice: the new fields are
    /// `None` / empty and every pre-existing field keeps its value.
    #[test]
    fn a_manifest_without_egress_and_secrets_is_unchanged() {
        let manifest: WorkerManifest = serde_saphyr::from_str_with_options(
            r#"
name: legacy
version: "1.0.0"
entrypoint: index.ts
timeout: 45s
idleTimeout: 90s
maxBodySize: 8mb
ttl: 5m
env:
  PLAIN: keep
"#,
            serde_saphyr::options! {
                strict_booleans: true,
                merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
                duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
                with_snippet: false,
            },
        )
        .expect("the yaml parses");
        let config = parse_worker_config(&manifest);
        assert_eq!(config.egress, None);
        assert_eq!(config.secrets, Vec::<String>::new());
        // Spot-check that the pre-existing normalization is untouched.
        assert!(config.enabled);
        assert_eq!(config.ttl_ms, 300_000);
        assert_eq!(config.timeout_ms, 45_000);
        assert_eq!(config.idle_timeout_ms, 90_000);
        assert_eq!(config.max_body_size_bytes, Some(8 * 1024 * 1024));
        assert_eq!(config.env.get("PLAIN"), Some(&"keep".into()));
        assert_eq!(config.allow_net, None);
    }

    /// (EDG-38) a size whose byte form does not fit `u64` is `None`
    /// (checked multiplication), not a panic (debug) or a wrap (release);
    /// the largest value that still fits per unit parses.
    #[test]
    fn a_size_above_u64_is_none() {
        assert_eq!(
            parse_size_to_bytes("17179869184gb"),
            None,
            "2^34 * 2^30 overflows u64"
        );
        assert_eq!(parse_size_to_bytes("17592186044417mb"), None);
        assert_eq!(parse_size_to_bytes("18014398509481985kb"), None);
        // The largest values that still fit, per unit and bare.
        assert_eq!(
            parse_size_to_bytes("17179869183gb"),
            Some(17179869183 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            parse_size_to_bytes("17592186044415mb"),
            Some(17592186044415 * 1024 * 1024)
        );
        assert_eq!(
            parse_size_to_bytes("18014398509481983kb"),
            Some(18014398509481983 * 1024)
        );
        assert_eq!(parse_size_to_bytes("18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_size_to_bytes("18446744073709551615b"), Some(u64::MAX));
    }
}

#[cfg(test)]
mod wasm_backend_config_tests {
    use super::*;

    fn parse(yaml: &str) -> WorkerManifest {
        serde_saphyr::from_str_with_options(
            yaml,
            serde_saphyr::options! {
                strict_booleans: true,
                merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
                duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
                with_snippet: false,
            },
        )
        .expect("the yaml parses")
    }

    const WASM_YAML: &str = r#"
name: spa-wasm
version: "1.0.0"
kind: fullstack
adapter: wasm
clientDir: dist
wasmBackend:
  entrypoint: backend/index.wasm
  apiPrefix: /rpc/v1
"#;

    fn backend(prefix: &str) -> WasmBackendConfig {
        WasmBackendConfig {
            entrypoint: "backend/index.wasm".into(),
            api_prefix: prefix.into(),
        }
    }

    #[test]
    fn yaml_manifest_normalizes_to_fullstack_wasm_with_custom_prefix() {
        let manifest = parse(WASM_YAML);
        crate::worker_ref::validate_worker_manifest(&manifest).expect("valid");
        let config = parse_worker_config(&manifest);
        assert_eq!(
            config.kind,
            Some(ExecutionKind::Fullstack {
                adapter: "wasm".into()
            })
        );
        let fullstack = config.fullstack.expect("fullstack config");
        assert_eq!(fullstack.adapter, "wasm");
        assert_eq!(fullstack.client_dir.as_deref(), Some("dist"));
        assert_eq!(fullstack.wasm_backend, Some(backend("/rpc/v1")));
        assert_eq!(fullstack.ssr_entrypoint, None);
        assert!(fullstack.asset_prefixes.is_empty());
        // The nested entrypoint is not turned into a JS/SSR entrypoint.
        assert_eq!(config.entrypoint, None);
        assert!(!config.kind.expect("kind").uses_process_backend());
    }

    #[test]
    fn top_level_entrypoints_are_not_inferred_as_the_wasm_backend() {
        let manifest = parse(
            r#"
name: spa-wasm
kind: fullstack
adapter: wasm
clientDir: dist
entrypoint: index.html
ssrEntrypoint: server/entry.js
wasmBackend:
  entrypoint: backend/index.wasm
  apiPrefix: /api
"#,
        );
        let fullstack = fullstack_config_from_manifest(&manifest).expect("fullstack");
        assert_eq!(fullstack.ssr_entrypoint, None);
        assert_eq!(
            fullstack
                .wasm_backend
                .as_ref()
                .map(|b| b.entrypoint.as_str()),
            Some("backend/index.wasm")
        );
    }

    #[test]
    fn manifest_serde_round_trip_keeps_the_wasm_backend_camel_case() {
        let manifest = parse(WASM_YAML);
        let json = serde_json::to_value(&manifest).expect("serialize");
        assert_eq!(
            json["wasmBackend"],
            serde_json::json!({"entrypoint": "backend/index.wasm", "apiPrefix": "/rpc/v1"})
        );
        let back: WorkerManifest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, manifest);
    }

    #[test]
    fn unknown_wasm_backend_field_is_a_parse_error() {
        let result: Result<WorkerManifest, _> = serde_json::from_str(
            r#"{"name":"x","wasmBackend":{"entrypoint":"a.wasm","apiPrefix":"/api","extra":1}}"#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn js_fullstack_and_absent_wasm_backend_are_unchanged() {
        let manifest = parse(
            r#"
name: next-app
kind: fullstack
adapter: nextjs
ssrEntrypoint: server.js
clientDir: static
"#,
        );
        crate::worker_ref::validate_worker_manifest(&manifest).expect("valid");
        let fullstack = fullstack_config_from_manifest(&manifest).expect("fullstack");
        assert_eq!(fullstack.adapter, "nextjs");
        assert_eq!(fullstack.ssr_entrypoint.as_deref(), Some("server.js"));
        assert_eq!(fullstack.wasm_backend, None);
        let config = parse_worker_config(&manifest);
        assert_eq!(config.entrypoint.as_deref(), Some("server.js"));
        assert!(config.kind.expect("kind").uses_process_backend());
    }

    #[test]
    fn api_prefix_matches_by_segment_not_by_string_prefix() {
        let api = backend("/api");
        assert!(api.is_api_path("/api"));
        assert!(api.is_api_path("/api/"));
        assert!(api.is_api_path("/api/users/1"));
        assert!(!api.is_api_path("/apix"));
        assert!(!api.is_api_path("/apix/users"));
        assert!(!api.is_api_path("/ap"));
        assert!(!api.is_api_path("/"));
        assert!(!api.is_api_path("/other/api"));
        assert!(!api.is_api_path("api"));
        let rpc = backend("/rpc/v1");
        assert!(rpc.is_api_path("/rpc/v1/x"));
        assert!(!rpc.is_api_path("/rpc"));
        assert!(!rpc.is_api_path("/rpc/v10"));
    }

    #[test]
    fn api_prefix_is_stripped_for_the_wasm_handler() {
        let api = backend("/api");
        assert_eq!(api.strip_api_prefix("/api"), Some("/"));
        assert_eq!(api.strip_api_prefix("/api/"), Some("/"));
        assert_eq!(api.strip_api_prefix("/api/users/1"), Some("/users/1"));
        assert_eq!(api.strip_api_prefix("/apix"), None);
        assert_eq!(api.strip_api_prefix("/static/app.js"), None);
        assert_eq!(backend("/rpc/v1").strip_api_prefix("/rpc/v1/a"), Some("/a"));
    }
}

#[cfg(test)]
mod sse_tests {
    use super::*;

    fn pattern(input: &str) -> SseRoutePattern {
        SseRoutePattern::parse(input).expect("valid sse route")
    }

    #[test]
    fn exact_route_matches_only_the_same_path() {
        let route = pattern("/api/events");
        assert!(route.matches("/api/events"));
        assert!(!route.matches("/api/events/"));
        assert!(!route.matches("/api/events/x"));
        assert!(!route.matches("/api/event"));
        assert!(!route.matches("/API/events"));
        assert!(!route.matches("/api/events?x=1"));
        assert!(pattern("/").matches("/"));
        assert!(!pattern("/").matches("/a"));
    }

    #[test]
    fn wildcard_route_matches_by_whole_segments() {
        let route = pattern("/a/*");
        assert!(route.matches("/a/b"));
        assert!(route.matches("/a/b/c"));
        assert!(route.matches("/a/b/"));
        assert!(!route.matches("/a"));
        assert!(!route.matches("/a/"));
        assert!(!route.matches("/ab"));
        assert!(!route.matches("/ab/c"));
        assert!(!route.matches("/b/a/c"));
        let root = pattern("/*");
        assert!(root.matches("/x"));
        assert!(root.matches("/x/y"));
        assert!(!root.matches("/"));
    }

    #[test]
    fn routes_are_matched_without_percent_decoding() {
        let route = pattern("/a/b");
        assert!(!route.matches("/a%2Fb"));
        assert!(!route.matches("/%61/b"));
        assert!(!pattern("/a/*").matches("/a%2Fb"));
    }

    #[test]
    fn every_invalid_route_form_is_refused_with_a_static_message() {
        let cases: [(&str, SseRoutePatternError); 16] = [
            ("", SseRoutePatternError::NotAbsolute),
            ("api", SseRoutePatternError::NotAbsolute),
            (" /api", SseRoutePatternError::NotAbsolute),
            ("/a\nb", SseRoutePatternError::ControlCharacter),
            ("/a\0b", SseRoutePatternError::ControlCharacter),
            ("/a\u{7f}b", SseRoutePatternError::ControlCharacter),
            ("/a\tb", SseRoutePatternError::ControlCharacter),
            ("/a%2Fb", SseRoutePatternError::ForbiddenCharacter),
            ("/a?x=1", SseRoutePatternError::ForbiddenCharacter),
            ("/a#frag", SseRoutePatternError::ForbiddenCharacter),
            ("*", SseRoutePatternError::NotAbsolute),
            ("/a*", SseRoutePatternError::MisplacedWildcard),
            ("/a/*/b", SseRoutePatternError::MisplacedWildcard),
            ("/a/**", SseRoutePatternError::MisplacedWildcard),
            ("/*/a", SseRoutePatternError::MisplacedWildcard),
            ("/a/:id", SseRoutePatternError::ParamSegment),
        ];
        for (input, expected) in cases {
            let error = SseRoutePattern::parse(input).expect_err(input);
            assert_eq!(error, expected, "{input:?}");
        }
        assert_eq!(
            SseRoutePattern::parse("/:id/*").expect_err("param before wildcard"),
            SseRoutePatternError::ParamSegment
        );
    }

    #[test]
    fn route_is_under_an_api_prefix_by_segment() {
        assert!(pattern("/api").is_under("/api"));
        assert!(pattern("/api/events").is_under("/api"));
        assert!(pattern("/api/*").is_under("/api"));
        assert!(pattern("/rpc/v1/x").is_under("/rpc/v1"));
        assert!(!pattern("/apix").is_under("/api"));
        assert!(!pattern("/apix/*").is_under("/api"));
        assert!(!pattern("/events").is_under("/api"));
        assert!(!pattern("/ap/*").is_under("/api"));
        assert!(!pattern("/api").is_under("/api/v1"));
        assert!(!pattern("/*").is_under("/api"));
    }

    #[test]
    fn route_round_trips_to_its_manifest_form() {
        assert_eq!(pattern("/a/b").to_route_string(), "/a/b");
        assert_eq!(pattern("/a/*").to_route_string(), "/a/*");
        assert_eq!(pattern("/*").to_route_string(), "/*");
    }

    fn manifest(yaml: &str) -> WorkerManifest {
        serde_saphyr::from_str(yaml).expect("the manifest yaml parses")
    }

    #[test]
    fn manifest_without_sse_has_no_sse_settings() {
        let config = parse_worker_config(&manifest("name: plain\nentrypoint: index.ts\n"));
        assert_eq!(config.sse, None);
    }

    #[test]
    fn sse_defaults_resolve_in_the_normalized_config() {
        let config = parse_worker_config(&manifest(
            "name: hub\nentrypoint: index.ts\nsse:\n  subscribe: [\"/api/events\"]\n",
        ));
        assert_eq!(
            config.sse,
            Some(SseSettings {
                max_connections: 256,
                publish: vec![],
                subscribe: vec![pattern("/api/events")],
                ttl_ms: 300_000,
            })
        );
    }

    #[test]
    fn sse_present_fields_override_the_defaults() {
        let config = parse_worker_config(&manifest(
            "name: hub\nentrypoint: index.ts\nsse:\n  subscribe: [\"/s\"]\n  publish: [\"/api/rooms/*\", \"/p\"]\n  ttl: 90s\n  maxConnections: 12\n",
        ));
        let sse = config.sse.expect("sse");
        assert_eq!(sse.subscribe, vec![pattern("/s")]);
        assert_eq!(sse.publish, vec![pattern("/api/rooms/*"), pattern("/p")]);
        assert_eq!(sse.ttl_ms, 90_000);
        assert_eq!(sse.max_connections, 12);
    }

    #[test]
    fn sse_ttl_accepts_the_same_forms_as_the_worker_ttl() {
        for (ttl, expected) in [
            ("30", 30_000),
            ("5s", 5_000),
            ("2m", 120_000),
            ("1h", 3_600_000),
        ] {
            let config = parse_worker_config(&manifest(&format!(
                "name: hub\nentrypoint: index.ts\nsse:\n  subscribe: [\"/s\"]\n  ttl: {ttl}\n"
            )));
            assert_eq!(config.sse.expect("sse").ttl_ms, expected, "{ttl}");
        }
    }
}
