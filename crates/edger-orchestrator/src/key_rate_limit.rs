//! (EDG-63) The use of the control plane by each API key that has a limit.
//!
//! One bucket per key id, in the memory of this instance: it starts full, with
//! `burst` requests, and gets `perMinute` more each minute. The layer that asks
//! it is outside the routes, so a request counts once, however many times it
//! authenticates inside. The other messages of a batch of MCP are charged one by
//! one, before each runs ([`limit_batched_message`]).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use edger_core::{ApiKeyPrincipal, CoreError, KeyRateLimit};

use crate::admin_api::admin_error;
use crate::api_keys::API_KEY_PREFIX;
use crate::auth::extract_api_key;
use crate::observability::{OperationalEventInput, OperationalEventLevel, OperationalEventSource};
use crate::pipeline::{OrchestratorState, ADMIN_CONTROL_AUTH_HEADER};
use crate::server::request_id_from_headers;

/// A key that insists gives one event in this time, not one per request.
const REPORT_EVERY: Duration = Duration::from_secs(60);

pub(crate) const RATE_LIMITED_MESSAGE: &str = "this API key is over its rate limit";

struct Bucket {
    tokens: f64,
    at: Instant,
    refused: u64,
    reported: Option<Instant>,
}

#[derive(Debug, PartialEq)]
struct Refusal {
    /// Until one request fits again.
    wait: Duration,
    report: bool,
}

#[derive(Default)]
pub(crate) struct KeyRateLimiter {
    buckets: Mutex<BTreeMap<u64, Bucket>>,
}

impl KeyRateLimiter {
    fn take(&self, id: u64, limit: KeyRateLimit, now: Instant) -> Result<(), Refusal> {
        let burst = f64::from(limit.burst);
        let per_second = f64::from(limit.per_minute) / 60.0;
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let bucket = buckets.entry(id).or_insert(Bucket {
            tokens: burst,
            at: now,
            refused: 0,
            reported: None,
        });
        let elapsed = now.saturating_duration_since(bucket.at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * per_second).min(burst);
        bucket.at = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            return Ok(());
        }
        bucket.refused += 1;
        let report = bucket
            .reported
            .is_none_or(|at| now.saturating_duration_since(at) >= REPORT_EVERY);
        if report {
            bucket.reported = Some(now);
        }
        Err(Refusal {
            wait: Duration::from_secs_f64((1.0 - bucket.tokens) / per_second),
            report,
        })
    }

    /// For a key that no longer works.
    pub(crate) fn forget(&self, id: u64) {
        self.buckets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    pub(crate) fn metrics_prometheus(&self) -> String {
        let mut out = String::from(
            "# HELP edger_api_key_rate_limited_total Requests refused by the rate limit of an API key\n\
             # TYPE edger_api_key_rate_limited_total counter\n",
        );
        let buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, bucket) in buckets.iter() {
            out.push_str(&format!(
                "edger_api_key_rate_limited_total{{key_id=\"{id}\"}} {}\n",
                bucket.refused
            ));
        }
        out
    }
}

/// The layer of the control plane and of MCP. A credential that is not a valid
/// key passes, and the route refuses it as before: a 429 is only for who has
/// the key.
pub(crate) async fn limit_key_use(
    State(state): State<OrchestratorState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if let Some(keys) = state.auth.key_service() {
        let mut charged = None;
        for credential in key_credentials(request.headers()) {
            // The route answers for a store that cannot be read.
            let Ok(Some(principal)) = keys.try_authenticate_async(&credential).await else {
                continue;
            };
            let Some(limit) = principal.rate_limit else {
                continue;
            };
            if charged.replace(principal.id) == Some(principal.id) {
                continue;
            }
            if let Err(refusal) = keys
                .rate_limiter()
                .take(principal.id, limit, Instant::now())
            {
                return refuse(&state, request.headers(), &principal, &refusal);
            }
        }
    }
    next.run(request).await
}

/// The layer paid for the first message of a batch of MCP; this one pays for
/// each of the others. `false`: it must not run.
pub(crate) fn limit_batched_message(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
) -> bool {
    let (Some(keys), Some(limit)) = (state.auth.key_service(), principal.rate_limit) else {
        return true;
    };
    match keys
        .rate_limiter()
        .take(principal.id, limit, Instant::now())
    {
        Ok(()) => true,
        Err(refusal) => {
            report(state, headers, principal, &refusal);
            false
        }
    }
}

/// A request to `invoke` has two credentials: the one of the control plane, in
/// a header of its own, and the one of the app.
fn key_credentials(headers: &HeaderMap) -> impl Iterator<Item = String> {
    let control = headers.get(ADMIN_CONTROL_AUTH_HEADER).and_then(|value| {
        let mut control = HeaderMap::new();
        control.insert(AUTHORIZATION, value.clone());
        extract_api_key(&control)
    });
    [extract_api_key(headers), control]
        .into_iter()
        .flatten()
        .filter(|credential| credential.starts_with(API_KEY_PREFIX))
}

fn report(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    refusal: &Refusal,
) {
    if refusal.report {
        state
            .server
            .operational_events()
            .record(OperationalEventInput {
                source: OperationalEventSource::Orchestrator,
                kind: "key.rate_limited".into(),
                level: OperationalEventLevel::Warn,
                namespace: None,
                worker: None,
                version: None,
                process_id: None,
                request_id: request_id_from_headers(headers),
                trace_id: None,
                outcome: Some("refused".into()),
                status: Some(StatusCode::TOO_MANY_REQUESTS.as_u16()),
                duration_ms: None,
                timeout_ms: None,
                code: Some("RATE_LIMITED".into()),
                message: Some(format!(
                    "api key id {} is over its rate limit",
                    principal.id
                )),
                truncated: None,
                dropped_count: None,
                method: None,
                path: None,
                content_type: None,
            });
    }
}

fn refuse(
    state: &OrchestratorState,
    headers: &HeaderMap,
    principal: &ApiKeyPrincipal,
    refusal: &Refusal,
) -> Response {
    report(state, headers, principal, refusal);
    let error = CoreError::new("RATE_LIMITED", RATE_LIMITED_MESSAGE);
    let mut response = admin_error(StatusCode::TOO_MANY_REQUESTS, &error, headers);
    let wait = refusal.wait.as_secs_f64().ceil().max(1.0) as u64;
    response.headers_mut().insert(RETRY_AFTER, wait.into());
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: KeyRateLimit = KeyRateLimit {
        per_minute: 60,
        burst: 3,
    };

    #[test]
    fn the_burst_passes_at_once_and_then_one_each_second() {
        let limiter = KeyRateLimiter::default();
        let start = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.take(1, LIMIT, start), Ok(()));
        }
        let refusal = limiter.take(1, LIMIT, start).unwrap_err();
        assert_eq!(refusal.wait, Duration::from_secs(1));
        let later = |millis| start + Duration::from_millis(millis);
        assert!(limiter.take(1, LIMIT, later(900)).is_err());
        assert_eq!(limiter.take(1, LIMIT, later(1100)), Ok(()));
        assert!(limiter.take(1, LIMIT, later(1200)).is_err());
        // A long rest gives back the burst, and no more.
        for _ in 0..3 {
            assert_eq!(limiter.take(1, LIMIT, later(600_000)), Ok(()));
        }
        assert!(limiter.take(1, LIMIT, later(600_000)).is_err());
    }

    #[test]
    fn one_key_never_uses_the_bucket_of_another() {
        let limiter = KeyRateLimiter::default();
        let now = Instant::now();
        while limiter.take(1, LIMIT, now).is_ok() {}
        assert_eq!(limiter.take(2, LIMIT, now), Ok(()));
        let metrics = limiter.metrics_prometheus();
        assert!(metrics.contains("edger_api_key_rate_limited_total{key_id=\"1\"} 1\n"));
        assert!(metrics.contains("edger_api_key_rate_limited_total{key_id=\"2\"} 0\n"));
        limiter.forget(1);
        assert!(!limiter.metrics_prometheus().contains("key_id=\"1\""));
    }

    #[test]
    fn a_smaller_limit_holds_at_once_and_an_insistent_key_gives_one_event_a_minute() {
        let limiter = KeyRateLimiter::default();
        let start = Instant::now();
        assert_eq!(limiter.take(1, LIMIT, start), Ok(()));
        let smaller = KeyRateLimit {
            per_minute: 1,
            burst: 1,
        };
        assert_eq!(limiter.take(1, smaller, start), Ok(()));
        assert!(limiter.take(1, smaller, start).unwrap_err().report);
        assert!(!limiter.take(1, smaller, start).unwrap_err().report);
        let later = start + Duration::from_secs(59);
        assert!(!limiter.take(1, smaller, later).unwrap_err().report);
        assert_eq!(limiter.take(1, smaller, start + REPORT_EVERY), Ok(()));
        let refusal = limiter.take(1, smaller, start + REPORT_EVERY).unwrap_err();
        assert!(refusal.report);
    }
}
