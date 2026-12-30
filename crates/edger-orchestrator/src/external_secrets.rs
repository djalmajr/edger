//! The external vault of the installation, from the environment (EDG-69).
//!
//! The provider itself is the crate `edger-secrets-kv`; here are only the names of the
//! settings. With `EDGER_SECRETS_KV_URL` empty there is none, and every other setting
//! of the group must be empty too: a half configuration stops the start instead of
//! leaving the apps without their secrets. Nothing is asked to the vault at the start.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use edger_core::SecretProvider;
use edger_secrets_kv::{KvAuth, KvConfig, KvSecrets};

const URL: &str = "EDGER_SECRETS_KV_URL";
const MOUNT: &str = "EDGER_SECRETS_KV_MOUNT";
const PREFIX: &str = "EDGER_SECRETS_KV_PREFIX";
const NAMESPACE: &str = "EDGER_SECRETS_KV_NAMESPACE";
const TOKEN_FILE: &str = "EDGER_SECRETS_KV_TOKEN_FILE";
const ROLE: &str = "EDGER_SECRETS_KV_ROLE";
const AUTH_PATH: &str = "EDGER_SECRETS_KV_AUTH_PATH";
const JWT_FILE: &str = "EDGER_SECRETS_KV_JWT_FILE";
const CA_FILE: &str = "EDGER_SECRETS_KV_CA_FILE";
const TIMEOUT_MS: &str = "EDGER_SECRETS_KV_TIMEOUT_MS";
const ALLOW_HTTP: &str = "EDGER_SECRETS_KV_ALLOW_HTTP";
const ALL: [&str; 11] = [
    URL, MOUNT, PREFIX, NAMESPACE, TOKEN_FILE, ROLE, AUTH_PATH, JWT_FILE, CA_FILE, TIMEOUT_MS,
    ALLOW_HTTP,
];

const DEFAULT_JWT_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// The external vault, or `None` when it is not configured. An error names the
/// setting, never its value.
pub fn external_secrets(
    env: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<Arc<dyn SecretProvider>>> {
    Ok(match kv_config(env)? {
        Some(config) => {
            let register = crate::known_secrets::register_known_secret;
            let provider = KvSecrets::new(config, register).context(
                "the external secrets vault (EDGER_SECRETS_KV_*) is not configured well",
            )?;
            Some(Arc::new(provider))
        }
        None => None,
    })
}

fn kv_config(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<KvConfig>> {
    let env = |name: &str| {
        env(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let Some(address) = env(URL) else {
        let alone: Vec<_> = ALL.into_iter().filter(|name| env(name).is_some()).collect();
        if !alone.is_empty() {
            bail!("{} needs {URL}", alone.join(", "));
        }
        return Ok(None);
    };
    let auth = match (env(TOKEN_FILE), env(ROLE)) {
        (Some(file), None) => {
            for name in [AUTH_PATH, JWT_FILE] {
                if env(name).is_some() {
                    bail!("{name} is of the login with {ROLE}, not with {TOKEN_FILE}");
                }
            }
            KvAuth::TokenFile(PathBuf::from(file))
        }
        (None, Some(role)) => KvAuth::Jwt {
            mount: env(AUTH_PATH).unwrap_or_else(|| "kubernetes".to_owned()),
            role,
            jwt_file: env(JWT_FILE)
                .unwrap_or_else(|| DEFAULT_JWT_FILE.to_owned())
                .into(),
        },
        _ => bail!("{URL} needs exactly one of {TOKEN_FILE} and {ROLE}"),
    };
    let timeout = match env(TIMEOUT_MS) {
        Some(text) => Duration::from_millis(
            text.parse()
                .ok()
                .with_context(|| format!("{TIMEOUT_MS} must be a number of milliseconds"))?,
        ),
        None => DEFAULT_TIMEOUT,
    };
    let allow_http = match env(ALLOW_HTTP).as_deref() {
        None | Some("off") => false,
        Some("on") => true,
        Some(_) => bail!("{ALLOW_HTTP} must be on or off"),
    };
    let ca_pem = match env(CA_FILE) {
        // The kind of error, without the path.
        Some(file) => Some(
            std::fs::read(file)
                .map_err(|error| anyhow::anyhow!("{CA_FILE} cannot be read: {}", error.kind()))?,
        ),
        None => None,
    };
    Ok(Some(KvConfig {
        address,
        namespace: env(NAMESPACE),
        mount: env(MOUNT).unwrap_or_else(|| "secret".to_owned()),
        prefix: env(PREFIX).unwrap_or_else(|| "edger".to_owned()),
        auth,
        ca_pem,
        timeout,
        allow_http,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(settings: &[(&str, &str)]) -> anyhow::Result<Option<KvConfig>> {
        kv_config(|name| {
            let found = settings.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn it_is_off_without_the_address_and_refuses_a_half_configuration() {
        assert!(read(&[]).unwrap().is_none());
        assert!(read(&[(URL, " "), (MOUNT, "")]).unwrap().is_none());
        for name in ALL.into_iter().skip(1) {
            let error = read(&[(name, "on")]).unwrap_err().to_string();
            assert_eq!(error, format!("{name} needs {URL}"));
        }
        let address = (URL, "https://vault.example");
        for settings in [
            vec![address],
            vec![address, (TOKEN_FILE, "/t"), (ROLE, "edger")],
            vec![address, (TOKEN_FILE, "/t"), (AUTH_PATH, "kubernetes")],
            vec![address, (TOKEN_FILE, "/t"), (TIMEOUT_MS, "5s")],
            vec![address, (TOKEN_FILE, "/t"), (ALLOW_HTTP, "yes")],
            vec![address, (TOKEN_FILE, "/t"), (CA_FILE, "/not/there.pem")],
        ] {
            let error = read(&settings).unwrap_err().to_string();
            assert!(error.contains("EDGER_SECRETS_KV_"), "{error}");
            assert!(!error.contains("vault.example") && !error.contains("/not/there"));
        }
    }

    #[test]
    fn the_defaults_are_the_ones_of_the_guide() {
        let config = read(&[(URL, "https://vault.example"), (ROLE, "edger")]);
        let config = config.unwrap().unwrap();
        assert_eq!(
            (config.mount.as_str(), config.prefix.as_str()),
            ("secret", "edger")
        );
        assert_eq!(config.timeout, Duration::from_secs(5));
        let jwt = KvAuth::Jwt {
            mount: "kubernetes".into(),
            role: "edger".into(),
            jwt_file: DEFAULT_JWT_FILE.into(),
        };
        assert_eq!(config.auth, jwt);
        assert!(!config.allow_http);
        let wrong = |name: &str| (name == URL).then(|| "http://vault.example".to_owned());
        let wrong = |name: &str| wrong(name).or((name == ROLE).then(|| "edger".to_owned()));
        let error = format!("{:#}", external_secrets(wrong).err().unwrap());
        assert!(error.contains("in the clear") && !error.contains("vault.example"));
    }
}
