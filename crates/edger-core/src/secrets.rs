//! App secret vocabulary (EDG-38): the resolver contract the process
//! backend calls at spawn, and the name rule the Admin API applies.
//!
//! Core stays I/O-free: this module declares the pure signature only.
//! The implementation (SQLite store + ChaCha20-Poly1305 at rest, master
//! key from `EDGER_SECRETS_KEY_FILE`) lives in the orchestrator.

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::error::{CoreError, IsolationError};

/// Where the value of a secret is in an external vault (EDG-69).
///
/// It always names one version, so the same reference gives the same value for as
/// long as that vault keeps it: an app never changes by itself. `key` is relative
/// to the folder of the app there, which the provider adds: a reference cannot say
/// the folder of another app.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretReference {
    pub key: String,
    pub field: String,
    pub version: u32,
}

/// The most bytes that a key, and a field, of a reference have.
const MAX_REFERENCE_PART: usize = 128;

impl SecretReference {
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_reference_key(&self.key)?;
        validate_reference_field(&self.field)?;
        if self.version == 0 {
            return Err(CoreError::validation("version", "must be 1 or more"));
        }
        Ok(())
    }
}

/// Segments of letters, digits, `-`, `_` and `.`, separated by `/`; none of them is
/// only dots. So no spelling of a key leaves the folder of the app.
pub fn validate_reference_key(key: &str) -> Result<(), CoreError> {
    let segment = |segment: &str| {
        !segment.is_empty()
            && segment.bytes().any(|b| b != b'.')
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if key.len() > MAX_REFERENCE_PART || !key.split('/').all(segment) {
        return Err(CoreError::validation(
            "key",
            "must have at most 128 bytes, in segments of letters, digits, '-', '_' and '.' separated by '/'",
        ));
    }
    Ok(())
}

/// A field is only looked up in the answer, never sent.
pub fn validate_reference_field(field: &str) -> Result<(), CoreError> {
    if field.is_empty()
        || field.len() > MAX_REFERENCE_PART
        || !field.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(CoreError::validation(
            "field",
            "must have 1 to 128 visible ASCII characters",
        ));
    }
    Ok(())
}

/// Why the external vault gave no value. Neither says an address, a path nor
/// anything of its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretProviderError {
    /// It answered: there is no such value, or this EdgeR may not read it.
    Missing,
    /// It did not answer in time, or not in a way that can be read. Also when no
    /// external vault is configured.
    Unavailable,
}

impl SecretProviderError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "SECRET_REFERENCE_MISSING",
            Self::Unavailable => "SECRET_PROVIDER_UNAVAILABLE",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Missing => {
                "the external vault has no such value for this app, or refuses it to EdgeR"
            }
            Self::Unavailable => "the external vault is not configured or did not answer",
        }
    }
}

/// An external vault (EDG-69). The implementation has the address, the credential and
/// one limit of time for each call, the repetitions included.
#[async_trait]
pub trait SecretProvider: Send + Sync {
    /// The value that `reference` names in the folder of `worker`.
    async fn read(
        &self,
        worker: &str,
        reference: &SecretReference,
    ) -> Result<String, SecretProviderError>;

    /// The newest version that `key` has in the folder of `worker`, with that field.
    async fn newest(
        &self,
        worker: &str,
        key: &str,
        field: &str,
    ) -> Result<SecretReference, SecretProviderError>;
}

/// Resolves an app secret declared in a worker manifest (`secrets`) to its
/// value, from the EdgeR vault (EDG-38).
///
/// `Ok(None)` is the fail-closed answer: the vault is unavailable (no master
/// key) or the `(worker, name)` pair has no record that decrypts. The
/// caller logs one warn per name at every process start (or WASM isolate) and
/// spawns the worker without
/// the env var — the worker still starts. The value never appears in any
/// log, response or operational event; only the NAME may be logged.
///
/// (EDG-69) An error is of a secret that is there and whose value is in an external
/// vault that did not give it: the worker does not start without it.
#[async_trait]
pub trait AppSecretResolver: Send + Sync {
    /// The decrypted value for `(worker, name)`, or `None` (fail closed).
    async fn resolve_secret(
        &self,
        worker: &str,
        name: &str,
    ) -> Result<Option<String>, SecretProviderError>;

    /// (EDG-66) The value of one version of the secret, or `None` (fail closed). A
    /// resolver in front of another one passes the version on.
    async fn resolve_secret_version(
        &self,
        worker: &str,
        name: &str,
        version: u32,
    ) -> Result<Option<String>, SecretProviderError>;
}

/// The secret `name` as an app version declares it: the value in use, or the one of
/// the number that `versions` (`secretVersions` of the manifest) has for it.
///
/// Without a value for the first, the app starts without the variable, as always.
/// Without one for the second it does not start: it asked for that very value. Nor
/// does it start, in both cases, when the external vault did not give the value.
pub async fn resolve_declared_secret(
    resolver: Option<&dyn AppSecretResolver>,
    worker: &str,
    name: &str,
    versions: &BTreeMap<String, u32>,
) -> Result<Option<String>, IsolationError> {
    let outside = |error: SecretProviderError| {
        IsolationError::new(
            error.code(),
            format!("the secret {name}: {}", error.reason()),
        )
    };
    let Some(version) = versions.get(name) else {
        return match resolver {
            Some(resolver) => resolver.resolve_secret(worker, name).await.map_err(outside),
            None => Ok(None),
        };
    };
    let value = match resolver {
        Some(resolver) => resolver
            .resolve_secret_version(worker, name, *version)
            .await
            .map_err(outside)?,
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
        async fn resolve_secret(
            &self,
            worker: &str,
            name: &str,
        ) -> Result<Option<String>, SecretProviderError> {
            match name {
                "GONE" => Err(SecretProviderError::Missing),
                "AWAY" => Err(SecretProviderError::Unavailable),
                _ => Ok(((worker, name) == ("app", "KEY")).then(|| "in use".to_owned())),
            }
        }

        async fn resolve_secret_version(
            &self,
            worker: &str,
            name: &str,
            version: u32,
        ) -> Result<Option<String>, SecretProviderError> {
            match name {
                "AWAY" => Err(SecretProviderError::Unavailable),
                _ => Ok(((worker, name, version) == ("app", "KEY", 1)).then(|| "first".to_owned())),
            }
        }
    }

    /// (EDG-69) Not to have the value is an error with its own code, asked for by
    /// number or not: never a start without the variable.
    #[tokio::test]
    async fn an_external_vault_that_gives_no_value_stops_the_start() {
        for (name, versions, code) in [
            ("GONE", BTreeMap::new(), "SECRET_REFERENCE_MISSING"),
            ("AWAY", BTreeMap::new(), "SECRET_PROVIDER_UNAVAILABLE"),
            (
                "AWAY",
                BTreeMap::from([("AWAY".to_owned(), 1)]),
                "SECRET_PROVIDER_UNAVAILABLE",
            ),
        ] {
            let error = resolve_declared_secret(Some(&Vault), "app", name, &versions)
                .await
                .unwrap_err();
            assert_eq!(error.code, code);
            assert!(error.message.contains(name), "{}", error.message);
        }
    }

    #[test]
    fn a_reference_never_leaves_the_folder_of_the_app() {
        let valid = |key: &str, field: &str, version| {
            let (key, field) = (key.to_owned(), field.to_owned());
            SecretReference {
                key,
                field,
                version,
            }
            .validate()
            .is_ok()
        };
        for key in ["database", "stripe/live", "a.b/c-d_e", "v1..2", ".env"] {
            assert!(valid(key, "password", 1), "{key}");
        }
        for key in [
            "",
            "/",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "../b",
            "a/../b",
            "a/..",
            "...",
            "a/./b",
            "a%2fb",
            "a%2e%2e/b",
            "a\\b",
            "a b",
            "a?version=1",
            "a#b",
            "\u{e1}",
            "a\0",
            "a\n",
        ] {
            assert!(!valid(key, "password", 1), "{key:?}");
        }
        assert!(valid(&"k".repeat(128), "password", 1));
        assert!(!valid(&"k".repeat(129), "password", 1));
        for field in ["", " ", "a b", "a\n", "\u{e1}", &"f".repeat(129)] {
            assert!(!valid("database", field, 1), "{field:?}");
        }
        assert!(!valid("database", "password", 0));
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
