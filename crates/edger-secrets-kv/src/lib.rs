//! App secrets that live in an external vault (EDG-69): the KV v2 engine of OpenBao
//! or HashiCorp Vault.
//!
//! EdgeR only reads. Each app has a folder, `<mount>/<prefix>/<app>/`, and a
//! reference names a key inside it: the path is built here, segment by segment, so no
//! reference reaches the folder of another app, although the credential of EdgeR
//! reads them all.
//!
//! Every reference names a version, and a version never changes its value. So a value
//! that was read stays right: it is kept in memory for [`FRESH`], because a WASM app
//! resolves its secrets at each visit, and for [`STALE`] when the vault does not
//! answer. What is lost is the time that the destruction of a version takes to be seen.
//!
//! No error, log line or `Debug` of this crate has the address, a path, the
//! credential, a value or a part of an answer.

mod client;
mod config;

pub use client::KvSecrets;
pub use config::{KvAuth, KvConfig, KvConfigError};

use std::time::Duration;

/// How long a value is used without asking again.
pub const FRESH: Duration = Duration::from_secs(60);
/// How long it is used when the vault does not answer.
pub const STALE: Duration = Duration::from_secs(60 * 60);
