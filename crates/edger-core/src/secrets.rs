//! App secret vocabulary (EDG-38): the resolver contract the process
//! backend calls at spawn, and the name rule the Admin API applies.
//!
//! Core stays I/O-free: this module declares the pure signature only.
//! The implementation (SQLite store + ChaCha20-Poly1305 at rest, master
//! key from `EDGER_SECRETS_KEY_FILE`) lives in the orchestrator.

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::error::{CoreError, IsolationError};

/// Resolves an app secret declared in a worker manifest (`secrets`) to its
/// value, from the EdgeR vault (EDG-38).
///
/// `None` is the fail-closed answer: the vault is unavailable (no master
/// key) or the `(worker, name)` pair has no record that decrypts. The
/// caller logs one warn per name at every process start (or WASM isolate) and
/// spawns the worker without
/// the env var — the worker still starts. The value never appears in any
/// log, response or operational event; only the NAME may be logged.
#[async_trait]
pub trait AppSecretResolver: Send + Sync {
    /// The decrypted value for `(worker, name)`, or `None` (fail closed).
    async fn resolve_secret(&self, worker: &str, name: &str) -> Option<String>;

    /// (EDG-66) The value of one version of the secret, or `None` (fail closed). A
    /// resolver in front of another one passes the version on.
    async fn resolve_secret_version(
        &self,
        worker: &str,
        name: &str,
        version: u32,
    ) -> Option<String>;
}

/// The secret `name` as an app version declares it: the value in use, or the one of
/// the number that `versions` (`secretVersions` of the manifest) has for it.
///
/// Without a value for the first, the app starts without the variable, as always.
/// Without one for the second it does not start: it asked for that very value.
pub async fn resolve_declared_secret(
    resolver: Option<&dyn AppSecretResolver>,
    worker: &str,
    name: &str,
    versions: &BTreeMap<String, u32>,
) -> Result<Option<String>, IsolationError> {
    let Some(version) = versions.get(name) else {
        return Ok(match resolver {
            Some(resolver) => resolver.resolve_secret(worker, name).await,
            None => None,
        });
    };
    let value = match resolver {
        Some(resolver) => {
            resolver
                .resolve_secret_version(worker, name, *version)
                .await
        }
        None => None,
    };
    value.map(Some).ok_or_else(|| {
        IsolationError::new(
            "SECRET_VERSION_MISSING",
            format!("version {version} of the secret {name}, which secretVersions asks for, is not in the vault"),
        )
    })
}

/// Shape rule for app secret names (`^[A-Z_][A-Z0-9_]{0,63}$`), shared by
/// the manifest `secrets` validation and the Admin API write path.
pub fn is_valid_secret_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let head = bytes[0];
    if !(head.is_ascii_uppercase() || head == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Full name rule for a secret written through the Admin API (EDG-38): the
/// manifest `secrets` shape plus the reserved `EDGER_` prefix the runtime
/// keeps for its own injected keys. The manifest-local collision checks
/// (env keys, `publicEnv`, `DENO_DIR`) belong to the manifest itself.
pub fn validate_app_secret_name(name: &str) -> Result<(), CoreError> {
    if !is_valid_secret_name(name) {
        return Err(CoreError::validation(
            "secret",
            "secret names must match ^[A-Z_][A-Z0-9_]{0,63}$",
        ));
    }
    if name.starts_with("EDGER_") {
        return Err(CoreError::validation(
            "secret",
            "secret names must not start with EDGER_ (runtime-injected keys are reserved)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_rule_accepts_the_manifest_shape() {
        assert!(is_valid_secret_name("BYOK_MASTER_KEY"));
        assert!(is_valid_secret_name("_LEADING"));
        assert!(is_valid_secret_name("A"));
        assert!(is_valid_secret_name(&"A".repeat(64)));
    }

    #[test]
    fn name_rule_rejects_hostile_shapes() {
        assert!(!is_valid_secret_name(""));
        assert!(!is_valid_secret_name("lower"));
        assert!(!is_valid_secret_name("1ABC"));
        assert!(!is_valid_secret_name("WITH-DASH"));
        assert!(!is_valid_secret_name("WITH.DOT"));
        assert!(!is_valid_secret_name("WITH SPACE"));
        assert!(!is_valid_secret_name(&"A".repeat(65)));
        assert!(!is_valid_secret_name("AB;DROP TABLE"));
    }

    /// `KEY` of `app` has a value in use and the version 1.
    struct Vault;

    #[async_trait]
    impl AppSecretResolver for Vault {
        async fn resolve_secret(&self, worker: &str, name: &str) -> Option<String> {
            ((worker, name) == ("app", "KEY")).then(|| "in use".to_owned())
        }

        async fn resolve_secret_version(
            &self,
            worker: &str,
            name: &str,
            version: u32,
        ) -> Option<String> {
            ((worker, name, version) == ("app", "KEY", 1)).then(|| "first".to_owned())
        }
    }

    #[tokio::test]
    async fn a_version_that_is_asked_for_is_that_value_or_an_error() {
        let asks = |version| BTreeMap::from([("KEY".to_owned(), version)]);
        let resolve = |name, versions| async move {
            resolve_declared_secret(Some(&Vault), "app", name, &versions).await
        };
        assert_eq!(resolve("KEY", asks(1)).await.unwrap().unwrap(), "first");
        assert_eq!(
            resolve("KEY", BTreeMap::new()).await.unwrap().unwrap(),
            "in use"
        );
        assert_eq!(resolve("OTHER", asks(1)).await.unwrap(), None);

        // Never the value in use in its place, nor a start without the variable.
        let missing = resolve("KEY", asks(2)).await.unwrap_err();
        assert_eq!(missing.code, "SECRET_VERSION_MISSING");
        assert!(missing.message.contains("version 2 of the secret KEY"));
        let without_a_vault = resolve_declared_secret(None, "app", "KEY", &asks(1)).await;
        assert_eq!(without_a_vault.unwrap_err().code, "SECRET_VERSION_MISSING");
        let without_a_vault = resolve_declared_secret(None, "app", "KEY", &BTreeMap::new()).await;
        assert_eq!(without_a_vault.unwrap(), None);
    }

    #[test]
    fn the_runtime_reserved_prefix_is_refused_by_the_write_rule() {
        assert!(validate_app_secret_name("BYOK_MASTER_KEY").is_ok());
        let err = validate_app_secret_name("EDGER_EGRESS_SOCKET").unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("EDGER_"));
        let err = validate_app_secret_name("lower").unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
    }
}
