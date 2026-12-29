//! Tracing subscriber setup for the edger binary.

#[cfg(feature = "otel")]
use std::fmt;
use tracing_subscriber::EnvFilter;

use crate::log_writer::{self, stderr_line};

/// `edger` is the target of the binary itself, and a directive also takes every
/// target that starts with it: all the crates and `edger.dispatch`. The two that
/// are off write one line per failed request, or repeat an operational event.
const DEFAULT_FILTER: &str = "edger=info,edger_orchestrator=info,edger_worker=info,\
     edger_isolation=info,edger.dispatch=info,edger.operational=off,edger.stream=off";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracingInitConfig {
    pub env_filter: String,
    pub otel_enabled: bool,
    pub otel_required: bool,
    pub otel_exporter_otlp_endpoint: Option<String>,
    pub otel_exporter_otlp_protocol: String,
    pub otel_traces_sampler: Option<String>,
    pub otel_traces_sampler_arg: Option<String>,
}

impl TracingInitConfig {
    fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Self {
        let env_filter = lookup("EDGER_LOG")
            .or_else(|| lookup("RUST_LOG"))
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_FILTER.into());
        let endpoint =
            lookup("OTEL_EXPORTER_OTLP_ENDPOINT").filter(|value| !value.trim().is_empty());
        let enabled = env_flag(lookup("EDGER_OTEL_ENABLED").as_deref(), endpoint.is_some());
        Self {
            env_filter,
            otel_enabled: enabled,
            otel_required: env_flag(lookup("EDGER_OTEL_REQUIRED").as_deref(), false),
            otel_exporter_otlp_endpoint: endpoint,
            otel_exporter_otlp_protocol: lookup("OTEL_EXPORTER_OTLP_PROTOCOL")
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "grpc".into()),
            otel_traces_sampler: lookup("OTEL_TRACES_SAMPLER")
                .filter(|value| !value.trim().is_empty()),
            otel_traces_sampler_arg: lookup("OTEL_TRACES_SAMPLER_ARG")
                .filter(|value| !value.trim().is_empty()),
        }
    }
}

fn env_flag(value: Option<&str>, default: bool) -> bool {
    value
        .map(str::trim)
        .map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(default)
}

pub struct TracingGuard {
    pub config: TracingInitConfig,
    #[cfg(feature = "otel")]
    provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    #[cfg(feature = "otel")]
    logger_provider: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
}

impl Drop for TracingGuard {
    fn drop(&mut self) {
        #[cfg(feature = "otel")]
        if let Some(provider) = self.provider.take() {
            if let Err(error) = provider.shutdown() {
                stderr_line(&format!(
                    "OTEL tracer shutdown did not complete cleanly: {error}"
                ));
            }
        }
        #[cfg(feature = "otel")]
        if let Some(provider) = self.logger_provider.take() {
            if let Err(error) = provider.shutdown() {
                stderr_line(&format!(
                    "OTEL logger shutdown did not complete cleanly: {error}"
                ));
            }
        }
    }
}

pub fn init_tracing_from_env() -> anyhow::Result<TracingGuard> {
    let config = TracingInitConfig::from_env();

    #[cfg(feature = "otel")]
    if config.otel_enabled {
        match init_otel_subscriber(&config) {
            Ok((provider, logger_provider)) => {
                return Ok(TracingGuard {
                    config,
                    provider: Some(provider),
                    logger_provider: Some(logger_provider),
                });
            }
            Err(error) if config.otel_required => return Err(error),
            Err(error) => {
                stderr_line(&format!(
                    "OTEL initialization failed; continuing with local tracing: {error}"
                ));
            }
        }
    }

    #[cfg(not(feature = "otel"))]
    if config.otel_enabled {
        if config.otel_required {
            anyhow::bail!(
                "OTEL is required but this EdgeR build does not include the `otel` feature"
            );
        }
        stderr_line("OTEL configuration detected; continuing locally because this build excludes the `otel` feature");
    }

    init_local_subscriber(&config)?;

    Ok(TracingGuard {
        config,
        #[cfg(feature = "otel")]
        provider: None,
        #[cfg(feature = "otel")]
        logger_provider: None,
    })
}

/// The log of the guardian (EDG-164): only the standard output.
pub fn init_local_tracing_from_env() -> anyhow::Result<()> {
    init_local_subscriber(&TracingInitConfig::from_env())
}

fn init_local_subscriber(config: &TracingInitConfig) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&config.env_filter)?)
        .with_writer(log_writer::stdout_writer()?)
        .try_init()
        .map_err(|err| anyhow::anyhow!("failed to initialize tracing subscriber: {err}"))
}

/// (EDG-64) Last barrier on the OTLP export: a span's name, its
/// attributes and its events' attributes are redacted before the inner
/// batch processor sees them. `SpanProcessor::on_end` receives the
/// `SpanData` by value, so the SDK lets this change it.
#[cfg(feature = "otel")]
struct RedactingSpanProcessor {
    inner: Box<dyn opentelemetry_sdk::trace::SpanProcessor>,
}

#[cfg(feature = "otel")]
impl RedactingSpanProcessor {
    fn new(inner: impl opentelemetry_sdk::trace::SpanProcessor + 'static) -> Self {
        Self {
            inner: Box::new(inner),
        }
    }
}

#[cfg(feature = "otel")]
impl fmt::Debug for RedactingSpanProcessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactingSpanProcessor")
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "otel")]
impl opentelemetry_sdk::trace::SpanProcessor for RedactingSpanProcessor {
    fn on_start(&self, span: &mut opentelemetry_sdk::trace::Span, cx: &opentelemetry::Context) {
        self.inner.on_start(span, cx);
    }

    fn on_end(&self, mut span: opentelemetry_sdk::trace::SpanData) {
        span.name = crate::known_secrets::redact(&span.name).into_owned().into();
        // The field `error` of an event becomes the status of its span.
        if let opentelemetry::trace::Status::Error { description } = &mut span.status {
            *description = crate::known_secrets::redact(description)
                .into_owned()
                .into();
        }
        for pair in span.attributes.iter_mut() {
            redact_key_value(&mut pair.value);
        }
        for event in span.events.events.iter_mut() {
            event.name = crate::known_secrets::redact(&event.name)
                .into_owned()
                .into();
            for pair in event.attributes.iter_mut() {
                redact_key_value(&mut pair.value);
            }
        }
        self.inner.on_end(span);
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }
}

#[cfg(feature = "otel")]
fn redact_key_value(value: &mut opentelemetry::Value) {
    use opentelemetry::{Value, Value::String as StringValueKind};
    match value {
        StringValueKind(text) => {
            *text = crate::known_secrets::redact(text.as_str())
                .into_owned()
                .into();
        }
        Value::Array(opentelemetry::Array::String(values)) => {
            for text in values.iter_mut() {
                *text = crate::known_secrets::redact(text.as_str())
                    .into_owned()
                    .into();
            }
        }
        _ => {}
    }
}

/// (EDG-64) Last barrier on the OTLP log export, for the body and the
/// attributes of a record. The SDK has no way to change an attribute, so a
/// record with a known secret in one is written again on a blank one.
#[cfg(feature = "otel")]
struct RedactingLogProcessor {
    inner: Box<dyn opentelemetry_sdk::logs::LogProcessor>,
    blank: opentelemetry_sdk::logs::SdkLogRecord,
}

#[cfg(feature = "otel")]
impl RedactingLogProcessor {
    fn new(inner: impl opentelemetry_sdk::logs::LogProcessor + 'static) -> Self {
        use opentelemetry::logs::{Logger as _, LoggerProvider as _};
        let provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder().build();
        Self {
            inner: Box::new(inner),
            blank: provider.logger("blank").create_log_record(),
        }
    }

    /// `data` with other attributes, on a blank record.
    fn with_attributes(
        &self,
        data: &opentelemetry_sdk::logs::SdkLogRecord,
        attributes: Vec<(opentelemetry::Key, opentelemetry::logs::AnyValue)>,
    ) -> opentelemetry_sdk::logs::SdkLogRecord {
        use opentelemetry::logs::LogRecord as _;
        let mut record = self.blank.clone();
        if let Some(name) = data.event_name() {
            record.set_event_name(name);
        }
        if let Some(target) = data.target() {
            record.set_target(target.clone());
        }
        if let Some(at) = data.timestamp() {
            record.set_timestamp(at);
        }
        if let Some(at) = data.observed_timestamp() {
            record.set_observed_timestamp(at);
        }
        if let Some(text) = data.severity_text() {
            record.set_severity_text(text);
        }
        if let Some(number) = data.severity_number() {
            record.set_severity_number(number);
        }
        if let Some(body) = data.body() {
            record.set_body(body.clone());
        }
        if let Some(trace) = data.trace_context() {
            record.set_trace_context(trace.trace_id, trace.span_id, trace.trace_flags);
        }
        record.add_attributes(attributes);
        record
    }
}

#[cfg(feature = "otel")]
impl fmt::Debug for RedactingLogProcessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactingLogProcessor")
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "otel")]
impl opentelemetry_sdk::logs::LogProcessor for RedactingLogProcessor {
    fn emit(
        &self,
        data: &mut opentelemetry_sdk::logs::SdkLogRecord,
        instrumentation: &opentelemetry::InstrumentationScope,
    ) {
        use opentelemetry::logs::LogRecord as _;
        if let Some(body) = data.body().cloned() {
            data.set_body(redact_any_value(body));
        }
        let attributes: Vec<_> = data
            .attributes_iter()
            .map(|(key, value)| (key.clone(), redact_any_value(value.clone())))
            .collect();
        if !data
            .attributes_iter()
            .map(|(_, value)| value)
            .eq(attributes.iter().map(|(_, value)| value))
        {
            *data = self.with_attributes(data, attributes);
        }
        self.inner.emit(data, instrumentation);
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }
}

#[cfg(feature = "otel")]
fn redact_any_value(value: opentelemetry::logs::AnyValue) -> opentelemetry::logs::AnyValue {
    use opentelemetry::logs::AnyValue;
    match value {
        AnyValue::String(text) => AnyValue::String(
            crate::known_secrets::redact(text.as_str())
                .into_owned()
                .into(),
        ),
        AnyValue::Bytes(bytes) => AnyValue::Bytes(Box::new(
            crate::known_secrets::redact_bytes(&bytes).into_owned(),
        )),
        AnyValue::ListAny(items) => AnyValue::ListAny(Box::new(
            items
                .iter()
                .map(|item| redact_any_value(item.clone()))
                .collect(),
        )),
        AnyValue::Map(entries) => AnyValue::Map(Box::new(
            entries
                .into_iter()
                .map(|(key, item)| (key, redact_any_value(item)))
                .collect(),
        )),
        other => other,
    }
}

#[cfg(feature = "otel")]
fn init_otel_subscriber(
    config: &TracingInitConfig,
) -> anyhow::Result<(
    opentelemetry_sdk::trace::SdkTracerProvider,
    opentelemetry_sdk::logs::SdkLoggerProvider,
)> {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry::KeyValue;
    use opentelemetry_otlp::{Protocol, WithExportConfig};
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );

    let endpoint = config
        .otel_exporter_otlp_endpoint
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!("OTEL_EXPORTER_OTLP_ENDPOINT is required when OTEL is enabled")
        })?;
    let trace_exporter = match config.otel_exporter_otlp_protocol.as_str() {
        "grpc" => opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .build()?,
        "http/protobuf" => {
            let traces_endpoint = if endpoint.trim_end_matches('/').ends_with("/v1/traces") {
                endpoint.to_string()
            } else {
                format!("{}/v1/traces", endpoint.trim_end_matches('/'))
            };
            opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(traces_endpoint)
                .build()?
        }
        protocol => anyhow::bail!("unsupported OTLP protocol: {protocol}"),
    };
    let batch =
        opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor::builder(
            trace_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .with_batch_config(
            opentelemetry_sdk::trace::BatchConfigBuilder::default()
                .with_max_queue_size(2_048)
                .with_max_export_batch_size(512)
                .with_max_export_timeout(std::time::Duration::from_secs(5))
                .build(),
        )
        .build();
    let batch = RedactingSpanProcessor::new(batch);
    let resource = opentelemetry_sdk::Resource::builder()
        .with_service_name("edger")
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_span_processor(batch)
        .with_sampler(build_sampler(config)?)
        .with_resource(resource.clone())
        .build();
    let log_exporter = match config.otel_exporter_otlp_protocol.as_str() {
        "grpc" => opentelemetry_otlp::LogExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .build()?,
        "http/protobuf" => {
            let logs_endpoint = if endpoint.trim_end_matches('/').ends_with("/v1/logs") {
                endpoint.to_string()
            } else {
                format!("{}/v1/logs", endpoint.trim_end_matches('/'))
            };
            opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(logs_endpoint)
                .build()?
        }
        protocol => anyhow::bail!("unsupported OTLP protocol: {protocol}"),
    };
    let log_batch =
        opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor::builder(
            log_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .build();
    let log_batch = RedactingLogProcessor::new(log_batch);
    let logger_provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_log_processor(log_batch)
        .with_resource(resource)
        .build();
    let tracer = provider.tracer("edger-orchestrator");
    tracing_subscriber::registry()
        .with(EnvFilter::try_new(&config.env_filter)?)
        .with(tracing_subscriber::fmt::layer().with_writer(log_writer::stdout_writer()?))
        .with(
            opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(
                &logger_provider,
            ),
        )
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .try_init()
        .map_err(|error| {
            anyhow::anyhow!("failed to initialize OTEL tracing subscriber: {error}")
        })?;
    Ok((provider, logger_provider))
}

#[cfg(feature = "otel")]
fn build_sampler(config: &TracingInitConfig) -> anyhow::Result<opentelemetry_sdk::trace::Sampler> {
    use opentelemetry_sdk::trace::Sampler;

    let sampler = config
        .otel_traces_sampler
        .as_deref()
        .unwrap_or("parentbased_always_on")
        .trim()
        .to_ascii_lowercase();
    let ratio = || -> anyhow::Result<f64> {
        let value = config
            .otel_traces_sampler_arg
            .as_deref()
            .unwrap_or("1.0")
            .parse::<f64>()?;
        if !(0.0..=1.0).contains(&value) {
            anyhow::bail!("OTEL_TRACES_SAMPLER_ARG must be between 0 and 1")
        }
        Ok(value)
    };

    match sampler.as_str() {
        "always_on" => Ok(Sampler::AlwaysOn),
        "always_off" => Ok(Sampler::AlwaysOff),
        "traceidratio" => Ok(Sampler::TraceIdRatioBased(ratio()?)),
        "parentbased_always_on" => Ok(Sampler::ParentBased(Box::new(Sampler::AlwaysOn))),
        "parentbased_always_off" => Ok(Sampler::ParentBased(Box::new(Sampler::AlwaysOff))),
        "parentbased_traceidratio" => Ok(Sampler::ParentBased(Box::new(
            Sampler::TraceIdRatioBased(ratio()?),
        ))),
        value => anyhow::bail!("unsupported OTEL traces sampler: {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn tracing_config_prefers_edger_log_over_rust_log_and_reads_otel_env() {
        let values = HashMap::from([
            ("EDGER_LOG", "edger_orchestrator=debug"),
            ("RUST_LOG", "warn"),
            ("EDGER_OTEL_ENABLED", "true"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4317"),
            ("OTEL_TRACES_SAMPLER", "always_on"),
        ]);
        let config =
            TracingInitConfig::from_lookup(|name| values.get(name).map(|value| value.to_string()));
        assert_eq!(config.env_filter, "edger_orchestrator=debug");
        assert!(config.otel_enabled);
        assert_eq!(
            config.otel_exporter_otlp_endpoint.as_deref(),
            Some("http://127.0.0.1:4317")
        );
        assert_eq!(config.otel_traces_sampler.as_deref(), Some("always_on"));
    }

    #[test]
    fn the_default_filter_shows_the_messages_of_the_binary() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<u8>>>);
        impl Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let lines = Lines::default();
        let writer = lines.clone();
        let filter = TracingInitConfig::from_lookup(|_| None).env_filter;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::try_new(filter).unwrap())
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "edger", "binary-warn");
            tracing::info!(target: "edger", "binary-info");
            tracing::debug!(target: "edger", "binary-debug");
            tracing::info!(target: "edger_worker::pool", "crate-info");
            tracing::info!(target: "edger.dispatch", "dispatch-info");
            tracing::warn!(target: "edger.operational", "operational-warn");
            tracing::info!(target: "edger.stream", "stream-info");
            tracing::warn!(target: "hyper", "dependency-warn");
        });
        let log = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        for shown in ["binary-warn", "binary-info", "crate-info", "dispatch-info"] {
            assert!(log.contains(shown), "{shown} is missing: {log}");
        }
        assert_eq!(log.lines().count(), 4, "{log}");
    }

    #[test]
    fn tracing_config_has_safe_default_filter_and_otel_off() {
        let config = TracingInitConfig::from_lookup(|_| None);
        assert!(config.env_filter.contains("edger_orchestrator=info"));
        // The per-request dispatch log uses its own target and must be on by default.
        assert!(config.env_filter.contains("edger.dispatch=info"));
        assert!(!config.otel_enabled);
        assert!(config.otel_exporter_otlp_endpoint.is_none());
    }

    #[test]
    fn explicit_false_keeps_otel_off_even_when_endpoint_exists() {
        let config = TracingInitConfig::from_lookup(|name| match name {
            "EDGER_OTEL_ENABLED" => Some("false".into()),
            "OTEL_EXPORTER_OTLP_ENDPOINT" => Some("http://collector:4317".into()),
            _ => None,
        });
        assert!(!config.otel_enabled);
    }

    #[cfg(feature = "otel")]
    #[test]
    fn otel_sampler_rejects_invalid_names_and_ratios() {
        let invalid_name = TracingInitConfig::from_lookup(|name| match name {
            "OTEL_TRACES_SAMPLER" => Some("not-a-sampler".into()),
            _ => None,
        });
        assert!(build_sampler(&invalid_name).is_err());

        let invalid_ratio = TracingInitConfig::from_lookup(|name| match name {
            "OTEL_TRACES_SAMPLER" => Some("parentbased_traceidratio".into()),
            "OTEL_TRACES_SAMPLER_ARG" => Some("1.5".into()),
            _ => None,
        });
        assert!(build_sampler(&invalid_ratio).is_err());
    }

    #[cfg(feature = "otel")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn otel_feature_exports_a_batched_trace_to_http_protobuf() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind receiver");
        let endpoint = format!(
            "http://{}",
            listener.local_addr().expect("receiver address")
        );
        let (sender, receiver) = mpsc::channel();
        // The subscriber is of the whole process, so the tests that run at the
        // same time export here too, also during the shutdown: this one answers
        // until the process ends.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept OTLP request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 8192];
                loop {
                    let read = stream.read(&mut chunk).expect("read OTLP request");
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                    let Some(header_end) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::trim)
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                let _ = sender.send(bytes);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .expect("write OTLP response");
            }
        });

        let config = TracingInitConfig::from_lookup(|name| match name {
            "EDGER_OTEL_ENABLED" => Some("true".into()),
            "OTEL_EXPORTER_OTLP_ENDPOINT" => Some(endpoint.clone()),
            "OTEL_EXPORTER_OTLP_PROTOCOL" => Some("http/protobuf".into()),
            _ => None,
        });
        let (provider, logger_provider) =
            init_otel_subscriber(&config).expect("initialize OTLP exporter");
        tracing::info_span!(
            "worker.dispatch",
            worker.name = "otel-fixture",
            worker.version = "1.0.0",
            request_id = "otel-request"
        )
        .in_scope(|| tracing::info!(outcome = "ok", "dispatch completed"));
        crate::observability::OperationalStore::default().record(
            crate::observability::OperationalEventInput {
                source: crate::observability::OperationalEventSource::Runtime,
                kind: "request.completed".into(),
                level: crate::observability::OperationalEventLevel::Error,
                namespace: Some("default".into()),
                worker: Some("otel-fixture".into()),
                version: Some("1.0.0".into()),
                process_id: Some("process-1".into()),
                request_id: Some("otel-request".into()),
                trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736".into()),
                outcome: Some("error".into()),
                status: Some(500),
                duration_ms: Some(12),
                timeout_ms: None,
                code: Some("WORKER_ERROR".into()),
                message: Some("authorization=secret-value /Users/private/source.ts".into()),
                truncated: Some(false),
                dropped_count: None,
                method: None,
                path: None,
                content_type: None,
            },
        );
        // EDG-64: a value known to the redactor is replaced at record
        // time, before the event reaches the OTLP bridge.
        crate::known_secrets::register_known_secret("otel-canary-8c52-tt");
        crate::observability::OperationalStore::default().record(
            crate::observability::OperationalEventInput {
                source: crate::observability::OperationalEventSource::Console,
                kind: "console".into(),
                level: crate::observability::OperationalEventLevel::Info,
                namespace: Some("default".into()),
                worker: Some("otel-fixture".into()),
                version: Some("1.0.0".into()),
                process_id: Some("process-1".into()),
                request_id: Some("otel-request".into()),
                trace_id: None,
                outcome: None,
                status: None,
                duration_ms: None,
                timeout_ms: None,
                code: None,
                message: Some("plain otel-canary-8c52-tt tail".into()),
                truncated: Some(false),
                dropped_count: None,
                method: None,
                path: None,
                content_type: None,
            },
        );
        provider.force_flush().expect("flush OTLP trace");
        logger_provider.force_flush().expect("flush OTLP logs");

        // A flush ends after the answer, which goes out after the send.
        let requests = receiver.try_iter().collect::<Vec<_>>();
        assert!(requests
            .iter()
            .any(|request| request.starts_with(b"POST /v1/traces HTTP/1.1")));
        assert!(requests
            .iter()
            .any(|request| request.starts_with(b"POST /v1/logs HTTP/1.1")));
        let payload = requests.concat();
        assert!(payload
            .windows(b"otel-fixture".len())
            .any(|part| part == b"otel-fixture"));
        assert!(payload
            .windows(b"request.completed".len())
            .any(|part| part == b"request.completed"));
        assert!(payload
            .windows(b"[redacted]".len())
            .any(|part| part == b"[redacted]"));
        assert!(!payload
            .windows(b"secret-value".len())
            .any(|part| part == b"secret-value"));
        assert!(!payload
            .windows(b"otel-canary-8c52-tt".len())
            .any(|part| part == b"otel-canary-8c52-tt"));
        assert!(!payload
            .windows(b"/Users/private".len())
            .any(|part| part == b"/Users/private"));
        provider.shutdown().expect("shutdown provider");
        logger_provider
            .shutdown()
            .expect("shutdown logger provider");
    }

    #[cfg(feature = "otel")]
    #[test]
    fn the_span_processor_redacts_names_status_attributes_and_events() {
        use opentelemetry::trace::{TraceContextExt as _, Tracer as _, TracerProvider as _};
        use opentelemetry_sdk::trace::{
            InMemorySpanExporterBuilder, SdkTracerProvider, SimpleSpanProcessor,
        };
        let canary = "span-canary-5e10-zz";
        crate::known_secrets::register_known_secret(canary);
        let exporter = InMemorySpanExporterBuilder::new().build();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(RedactingSpanProcessor::new(SimpleSpanProcessor::new(
                exporter.clone(),
            )))
            .build();
        let tracer = provider.tracer("redaction-test");
        let span_name: std::borrow::Cow<'static, str> =
            std::borrow::Cow::Owned(format!("span {canary}"));
        tracer.in_span(span_name, |cx| {
            let span = cx.span();
            span.set_status(opentelemetry::trace::Status::error(format!(
                "failed {canary}"
            )));
            span.set_attribute(opentelemetry::KeyValue::new(
                "canary_field",
                canary.to_string(),
            ));
            span.add_event(
                format!("event {canary}"),
                vec![opentelemetry::KeyValue::new(
                    "event_canary",
                    canary.to_string(),
                )],
            );
        });
        provider.force_flush().expect("flush spans");
        let spans = exporter.get_finished_spans().expect("exported spans");
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.name.as_ref(), "span [redacted]", "{}", span.name);
        assert_eq!(
            span.status,
            opentelemetry::trace::Status::error("failed [redacted]")
        );
        for pair in &span.attributes {
            if let opentelemetry::Value::String(text) = &pair.value {
                assert_eq!(text.as_str(), "[redacted]", "attribute {}", pair.key);
            }
        }
        assert_eq!(span.events.events.len(), 1);
        assert_eq!(
            span.events.events[0].name.as_ref(),
            "event [redacted]",
            "{}",
            span.events.events[0].name
        );
        for pair in &span.events.events[0].attributes {
            if let opentelemetry::Value::String(text) = &pair.value {
                assert_eq!(text.as_str(), "[redacted]", "event attribute {}", pair.key);
            }
        }
        provider.shutdown().expect("shutdown provider");
    }

    /// Only the attribute with the value changes: the rest of the record, in
    /// whatever field the SDK keeps it, is the same.
    #[cfg(feature = "otel")]
    #[test]
    fn the_log_processor_redacts_an_attribute_and_keeps_the_record() {
        use opentelemetry::logs::{
            AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity,
        };
        use opentelemetry::{SpanId, TraceFlags, TraceId};
        use opentelemetry_sdk::logs::{
            InMemoryLogExporterBuilder, SdkLoggerProvider, SimpleLogProcessor,
        };
        let canary = "logattr-canary-6d13-kk";
        crate::known_secrets::register_known_secret(canary);
        let exporter = InMemoryLogExporterBuilder::new().build();
        let provider = SdkLoggerProvider::builder()
            .with_log_processor(RedactingLogProcessor::new(SimpleLogProcessor::new(
                exporter.clone(),
            )))
            .build();
        let logger = provider.logger("redaction-test");
        let record = |text: String| {
            let mut record = logger.create_log_record();
            record.set_event_name("an event");
            record.set_target("a::target");
            record.set_timestamp(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1));
            record.set_observed_timestamp(std::time::UNIX_EPOCH);
            record.set_severity_text("WARN");
            record.set_severity_number(Severity::Warn);
            record.set_body("a body".into());
            record.set_trace_context(TraceId::from(7), SpanId::from(9), Some(TraceFlags::SAMPLED));
            // More than the SDK keeps in place.
            for index in 0..6 {
                record.add_attribute(format!("n{index}"), index);
            }
            record.add_attribute("error", text.clone());
            record.add_attribute("bytes", AnyValue::Bytes(Box::new(text.into_bytes())));
            record
        };
        logger.emit(record(format!("leak {canary} tail")));
        logger.emit(record("nothing to hide".into()));
        provider.force_flush().expect("flush logs");
        let logs = exporter.get_emitted_logs().expect("exported logs");
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].record, record("leak [redacted] tail".into()));
        assert_eq!(logs[1].record, record("nothing to hide".into()));
        provider.shutdown().expect("shutdown logger provider");
    }

    #[cfg(feature = "otel")]
    #[test]
    fn the_log_processor_redacts_the_body() {
        use opentelemetry::logs::{LogRecord as _, Logger as _, LoggerProvider as _};
        use opentelemetry_sdk::logs::{
            InMemoryLogExporterBuilder, SdkLoggerProvider, SimpleLogProcessor,
        };
        let canary = "logproc-canary-2b77-qq";
        crate::known_secrets::register_known_secret(canary);
        let exporter = InMemoryLogExporterBuilder::new().build();
        let provider = SdkLoggerProvider::builder()
            .with_log_processor(RedactingLogProcessor::new(SimpleLogProcessor::new(
                exporter.clone(),
            )))
            .build();
        let logger = provider.logger("redaction-test");
        let mut record = logger.create_log_record();
        record.set_body(opentelemetry::logs::AnyValue::String(
            format!("leak {canary} tail").into(),
        ));
        logger.emit(record);
        provider.force_flush().expect("flush logs");
        let logs = exporter.get_emitted_logs().expect("exported logs");
        assert_eq!(logs.len(), 1);
        let body = match logs[0].record.body() {
            Some(opentelemetry::logs::AnyValue::String(text)) => text.as_str(),
            other => panic!("expected a string body, got {other:?}"),
        };
        assert_eq!(body, "leak [redacted] tail", "{body}");
        provider.shutdown().expect("shutdown logger provider");
    }

    #[cfg(feature = "otel")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unavailable_collector_does_not_replace_the_local_event_store() {
        use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
        use opentelemetry_otlp::{Protocol, WithExportConfig};

        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint("http://127.0.0.1:1/v1/traces")
            .with_timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("build unreachable exporter");
        let processor = opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor::builder(
            exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .with_batch_config(
            opentelemetry_sdk::trace::BatchConfigBuilder::default()
                .with_max_export_timeout(std::time::Duration::from_millis(100))
                .build(),
        )
        .build();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_span_processor(processor)
            .build();
        provider
            .tracer("collector-failure-test")
            .start("collector unavailable")
            .end();

        let store = crate::observability::OperationalStore::default();
        store.record(crate::observability::OperationalEventInput {
            source: crate::observability::OperationalEventSource::Runtime,
            kind: "dispatch".into(),
            level: crate::observability::OperationalEventLevel::Error,
            namespace: None,
            worker: Some("local-first".into()),
            version: Some("1.0.0".into()),
            process_id: None,
            request_id: None,
            trace_id: None,
            outcome: Some("error".into()),
            status: Some(500),
            duration_ms: Some(1),
            timeout_ms: None,
            code: Some("WORKER_ERROR".into()),
            message: Some("collector unavailable".into()),
            truncated: Some(false),
            dropped_count: None,
            method: Some("GET".into()),
            path: Some("/api/items".into()),
            content_type: None,
        });

        assert_eq!(store.query(Default::default()).events.len(), 1);
        let flush = provider.force_flush();
        assert!(
            flush.is_err(),
            "the unreachable collector must be observable at flush"
        );
        let _ = provider.shutdown();
    }
}
