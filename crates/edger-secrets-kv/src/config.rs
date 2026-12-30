//! What the operator configures, checked before the first call.

use std::path::PathBuf;
use std::time::Duration;

use url::{Host, Url};

pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// How EdgeR proves who it is. The file is read again at each login, because
/// Kubernetes and the agents of a vault replace it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvAuth {
    /// A file with a token of the vault.
    TokenFile(PathBuf),
    /// The `kubernetes` (or `jwt`) login, with the token of the service account.
    Jwt {
        /// The path of the auth method, `kubernetes` in general.
        mount: String,
        role: String,
        jwt_file: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct KvConfig {
    /// `https://host[:port]`, without a path.
    pub address: String,
    /// `X-Vault-Namespace`, for the vaults that have it.
    pub namespace: Option<String>,
    /// The mount of the KV v2 engine.
    pub mount: String,
    /// The folder that has the folders of the apps.
    pub prefix: String,
    pub auth: KvAuth,
    /// A PEM with the CA of the vault, besides the public ones.
    pub ca_pem: Option<Vec<u8>>,
    /// For each read, with the login and the repetitions.
    pub timeout: Duration,
    /// `http://` to something other than this machine.
    pub allow_http: bool,
}

/// It names the setting, never its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KvConfigError {
    #[error("the address must be https://host[:port], without a user, a path or a query")]
    Address,
    #[error("the address uses http, which sends the credential and the secrets in the clear")]
    PlainHttp,
    #[error("the mount must have segments of letters, digits, '-', '_' and '.' separated by '/'")]
    Mount,
    #[error("the prefix must have segments of letters, digits, '-', '_' and '.' separated by '/'")]
    Prefix,
    #[error("the namespace must have visible ASCII characters only")]
    Namespace,
    #[error("the login needs a role and the path of the auth method")]
    Auth,
    #[error("the CA file has no certificate that can be read")]
    Ca,
    #[error("the timeout must be between 1 ms and 30 s")]
    Timeout,
    #[error("the HTTP client could not be built")]
    Client,
}

/// The rule of the keys, which also keeps these paths where they are.
fn is_path(text: &str) -> bool {
    edger_core::validate_reference_key(text).is_ok()
}

impl KvConfig {
    pub(crate) fn checked_address(&self) -> Result<Url, KvConfigError> {
        let url = Url::parse(&self.address).map_err(|_| KvConfigError::Address)?;
        let bare = matches!(url.path(), "" | "/")
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        if !bare || !matches!(url.scheme(), "http" | "https") {
            return Err(KvConfigError::Address);
        }
        let here = match url.host() {
            Some(Host::Domain(name)) => name == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => return Err(KvConfigError::Address),
        };
        if url.scheme() == "http" && !here && !self.allow_http {
            return Err(KvConfigError::PlainHttp);
        }
        if !is_path(&self.mount) {
            return Err(KvConfigError::Mount);
        }
        if !is_path(&self.prefix) {
            return Err(KvConfigError::Prefix);
        }
        if let Some(namespace) = &self.namespace {
            if namespace.is_empty() || !namespace.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                return Err(KvConfigError::Namespace);
            }
        }
        if let KvAuth::Jwt { mount, role, .. } = &self.auth {
            if !is_path(mount) || role.trim().is_empty() {
                return Err(KvConfigError::Auth);
            }
        }
        if self.timeout.is_zero() || self.timeout > MAX_TIMEOUT {
            return Err(KvConfigError::Timeout);
        }
        Ok(url)
    }
}
