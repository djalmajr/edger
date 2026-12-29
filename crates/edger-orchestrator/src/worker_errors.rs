//! Per-worker recent error ring buffer (story 14.05 — post-deploy transparency).
//!
//! Worker dispatch failures are recorded here so the operator sees *why* a
//! freshly deployed app failed without SSH/log-diving. Root/authenticated
//! reads only; capped per worker to stay bounded.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

const MAX_PER_WORKER: usize = 20;
const MAX_MESSAGE_LEN: usize = 500;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerErrorEntry {
    /// Which version failed; not part of the answer.
    #[serde(skip)]
    pub version: String,
    pub request_id: String,
    pub status: u16,
    pub code: String,
    pub message: String,
    pub at_ms: u128,
}

/// Cloneable handle over a shared per-worker error ring buffer.
#[derive(Clone, Default)]
pub struct WorkerErrorLog {
    inner: Arc<Mutex<HashMap<String, VecDeque<WorkerErrorEntry>>>>,
}

impl WorkerErrorLog {
    pub fn record(
        &self,
        worker: &str,
        version: &str,
        request_id: &str,
        status: u16,
        code: &str,
        message: &str,
    ) {
        self.record_while(worker, version, request_id, status, code, message, || true);
    }

    /// [`Self::record`], unless `current` says that the version is no longer the
    /// one that failed. It is asked with the log locked, so a delete that comes
    /// in between forgets this error too.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_while(
        &self,
        worker: &str,
        version: &str,
        request_id: &str,
        status: u16,
        code: &str,
        message: &str,
        current: impl FnOnce() -> bool,
    ) {
        // (EDG-64) A known secret is replaced before the cut, so no
        // piece of it survives the limit. A message ending with the
        // beginning of a known value (a stderr tail cut at 4 KiB) is
        // replaced too.
        let mut trimmed = crate::known_secrets::redact_message(&strip_ansi(message.trim()));
        if trimmed.len() > MAX_MESSAGE_LEN {
            trimmed.truncate(trimmed.floor_char_boundary(MAX_MESSAGE_LEN));
            trimmed.push('…');
        }
        let entry = WorkerErrorEntry {
            version: version.to_string(),
            request_id: crate::known_secrets::redact(request_id).into_owned(),
            status,
            code: code.to_string(),
            message: trimmed,
            at_ms: now_ms(),
        };
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        if !current() {
            return;
        }
        let bucket = map.entry(worker.to_string()).or_default();
        bucket.push_front(entry);
        bucket.truncate(MAX_PER_WORKER);
    }

    /// Drop the errors of a deleted version, or of the whole app (`None`).
    pub fn forget(&self, worker: &str, version: Option<&str>) {
        let Ok(mut map) = self.inner.lock() else {
            return;
        };
        let emptied = map.get_mut(worker).is_some_and(|bucket| {
            bucket.retain(|entry| version.is_some_and(|version| entry.version != version));
            bucket.is_empty()
        });
        if emptied {
            map.remove(worker);
        }
    }

    /// Most recent errors for a worker, newest first, capped at `limit`.
    pub fn recent(&self, worker: &str, limit: usize) -> Vec<WorkerErrorEntry> {
        let Ok(map) = self.inner.lock() else {
            return Vec::new();
        };
        map.get(worker)
            .map(|bucket| bucket.iter().take(limit).cloned().collect())
            .unwrap_or_default()
    }

    /// Per-worker recent error count + latest entry, for the Workers listing.
    pub fn summary(&self) -> HashMap<String, WorkerErrorSummary> {
        let Ok(map) = self.inner.lock() else {
            return HashMap::new();
        };
        map.iter()
            .filter(|(_, bucket)| !bucket.is_empty())
            .map(|(name, bucket)| {
                (
                    name.clone(),
                    WorkerErrorSummary {
                        count: bucket.len(),
                        latest: bucket.front().cloned(),
                    },
                )
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerErrorSummary {
    pub count: usize,
    pub latest: Option<WorkerErrorEntry>,
}

/// Drop ANSI CSI escape sequences (e.g. the color codes Deno writes to
/// stderr) so stored messages read cleanly in the API and UI.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for seq in chars.by_ref() {
                    if seq.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_secret_is_replaced_before_the_cut() {
        let canary = "err-canary-3e88-qq";
        crate::known_secrets::register_known_secret(canary);
        let log = WorkerErrorLog::default();
        log.record(
            "app",
            "1.0.0",
            "req-1",
            500,
            "WORKER_ERROR",
            &format!("{}{}", "x".repeat(490), canary),
        );
        let entries = log.recent("app", 1);
        assert_eq!(entries.len(), 1);
        assert!(
            !entries[0].message.contains(canary),
            "{}",
            entries[0].message
        );
        assert!(
            entries[0].message.ends_with("[redacted]"),
            "{}",
            entries[0].message
        );
        log.record("app", "1.0.0", canary, 500, "WORKER_ERROR", "boom");
        assert_eq!(log.recent("app", 1)[0].request_id, "[redacted]");
    }

    /// The limit is in bytes, and a letter can have more than one.
    #[test]
    fn a_long_message_is_cut_between_two_letters() {
        let log = WorkerErrorLog::default();
        let message = format!("x{}", "\u{e3}".repeat(MAX_MESSAGE_LEN));
        log.record("app", "1.0.0", "req-1", 500, "WORKER_ERROR", &message);
        let kept = &log.recent("app", 1)[0].message;
        assert_eq!(kept.len(), MAX_MESSAGE_LEN - 1 + "…".len());
        assert!(kept.ends_with("\u{e3}…"), "{kept}");
    }
}
