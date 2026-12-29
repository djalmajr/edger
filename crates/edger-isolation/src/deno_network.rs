//! Which addresses an app on Deno reaches (EDG-68): the ones of `allowNet` in
//! its manifest, else the ones of the operator in `EDGER_DENO_ALLOW_NET`, else
//! none.

pub(crate) fn deno_network_permission_args(
    manifest_allow_net: Option<&[String]>,
    env_allow_net: Option<&str>,
) -> Vec<String> {
    if let Some(hosts) = manifest_allow_net {
        let hosts = normalize_hosts(hosts);
        return if hosts.is_empty() {
            Vec::new()
        } else {
            vec![format!("--allow-net={}", hosts.join(","))]
        };
    }

    match env_allow_net.map(str::trim) {
        None | Some("" | "false" | "0" | "none") => Vec::new(),
        Some("true" | "1") => vec!["--allow-net".to_string()],
        Some(hosts) => vec![format!("--allow-net={hosts}")],
    }
}

/// Whether the app reaches no address only because nobody said which ones: neither its
/// manifest nor the operator.
#[cfg(feature = "multiproc")]
pub(crate) fn network_is_closed_by_default(
    manifest_allow_net: Option<&[String]>,
    env_allow_net: Option<&str>,
) -> bool {
    manifest_allow_net.is_none() && env_allow_net.is_none_or(|value| value.trim().is_empty())
}

/// Says it once for each version, so that who reads the refusal of Deno finds the field.
#[cfg(feature = "multiproc")]
pub(crate) fn say_closed_network_once(worker: &str, version: &str) {
    static SAID: crate::once::OncePerVersion = crate::once::OncePerVersion::new();
    if SAID.first(worker, version) {
        tracing::info!(
            worker = %worker,
            version = %version,
            "closed network: the manifest does not declare allowNet, so this app reaches no address; declare the hosts that it uses, or [] for none"
        );
    }
}

fn normalize_hosts(hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .flat_map(|host| host.split(','))
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_that_says_nothing_opens_the_network() {
        for env in [
            None,
            Some(""),
            Some("  "),
            Some("false"),
            Some("0"),
            Some("none"),
        ] {
            assert_eq!(
                deno_network_permission_args(None, env),
                Vec::<String>::new(),
                "{env:?}"
            );
        }
    }

    #[test]
    fn the_operator_opens_it_for_the_apps_that_declare_nothing() {
        for env in ["true", " 1 "] {
            assert_eq!(
                deno_network_permission_args(None, Some(env)),
                ["--allow-net"]
            );
            assert_eq!(
                deno_network_permission_args(Some(&[]), Some(env)),
                Vec::<String>::new()
            );
        }
        assert_eq!(
            deno_network_permission_args(None, Some("api.example.com")),
            ["--allow-net=api.example.com"]
        );
    }

    #[cfg(feature = "multiproc")]
    #[test]
    fn it_is_closed_by_default_only_when_neither_side_said_anything() {
        let hosts = ["api.example.com".to_string()];
        for env in [None, Some(""), Some(" ")] {
            assert!(network_is_closed_by_default(None, env), "{env:?}");
            assert!(!network_is_closed_by_default(Some(&[]), env), "{env:?}");
            assert!(!network_is_closed_by_default(Some(&hosts), env), "{env:?}");
        }
        for env in ["true", "1", "false", "none", "api.example.com"] {
            assert!(!network_is_closed_by_default(None, Some(env)), "{env}");
        }
    }
}
