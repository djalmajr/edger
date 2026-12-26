//! An address of its own for the apps without `hosts` (EDG-118).
//!
//! Without `EDGER_APPS_URL` such an app answers on `/<name>/` at the address
//! of the console, and for a browser both are one origin. With it, the console
//! hosts (`EDGER_RESERVED_HOSTS`) answer only the control plane and the core
//! apps, the host of the option answers only the other apps, and every other
//! host is as before. `ReservedHosts::surface` is the only place that tells
//! them apart, from the authority of the request alone.

use edger_core::CoreError;

use crate::manifest_index_stub::{is_core_app, plain_host};

/// What answers on the host of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostSurface {
    /// The control plane and every app.
    Shared,
    /// The control plane and the core apps.
    Console,
    /// Every app but the core ones, and no control plane.
    Apps,
}

impl HostSurface {
    pub(crate) fn serves_app(self, name: &str) -> bool {
        match self {
            Self::Shared => true,
            Self::Console => is_core_app(name),
            Self::Apps => !is_core_app(name),
        }
    }

    pub(crate) fn serves_control_plane(self) -> bool {
        self != Self::Apps
    }
}

/// The value of `EDGER_APPS_URL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppsUrl {
    /// As a browser writes it: lower case, no default port, no final slash.
    pub(crate) origin: String,
    /// Normalized like the host of a request.
    pub(crate) host: String,
}

impl AppsUrl {
    pub(crate) const VAR: &'static str = "EDGER_APPS_URL";

    /// `None` for an empty value. The text is taken apart as written: a URL
    /// parser would correct what has to be refused here.
    pub(crate) fn parse(raw: &str) -> Result<Option<Self>, CoreError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let refused = |reason: &str| Err(Self::refused(raw, reason));
        let Some((scheme, rest)) = raw.split_once("://") else {
            return refused("it has to start with http:// or https://");
        };
        let scheme = scheme.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return refused("the scheme has to be http or https"),
        };
        let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
        let (authority, after) = rest.split_at(end);
        if authority.contains('@') {
            return refused("it cannot have a user");
        }
        if after.contains('#') {
            return refused("it cannot have a fragment");
        }
        if after.contains('?') {
            return refused("it cannot have a query");
        }
        if !matches!(after, "" | "/") {
            return refused("it cannot have a path");
        }
        let (host, port) = match authority.split_once(':') {
            None => (authority, None),
            Some((host, port)) => {
                let digits = port.bytes().all(|byte| byte.is_ascii_digit());
                match port.parse::<u16>() {
                    Ok(port) if digits && port != 0 => (host, Some(port)),
                    _ => return refused("the port is not valid"),
                }
            }
        };
        let Some(host) = plain_host(host) else {
            return refused(
                "expected a plain host name (letters, digits, '-', '_' and dots; punycode for an internationalized name)",
            );
        };
        let port = port
            .filter(|port| *port != default_port)
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        Ok(Some(Self {
            origin: format!("{scheme}://{host}{port}"),
            host,
        }))
    }

    pub(crate) fn refused(raw: &str, reason: &str) -> CoreError {
        // Before an `@` there may be a password.
        let raw = if raw.contains('@') { "(hidden)" } else { raw };
        CoreError::new(
            "VALIDATION_ERROR",
            format!("{}: invalid value {raw:?}: {reason}", Self::VAR),
        )
    }
}
