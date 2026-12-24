//! Host names an app may answer on, and the host scope of an API key.
//! Pure vocabulary: no lookups, no I/O.

use crate::{ApiKeyPrincipal, CoreError};

/// The form a host is registered and compared in: no port, no trailing dot,
/// lower case. `None` for an empty one; an error for what is not a host.
pub fn normalize_host_alias(host: &str) -> Result<Option<String>, CoreError> {
    // A porta sai antes do ponto final de DNS (D20): `ZERO.EXAMPLE.:443`
    // precisa resolver como `zero.example`.
    let without_port = strip_host_port(host.trim()).trim_end_matches('.');
    if without_port.is_empty() {
        return Ok(None);
    }
    if without_port.contains("://")
        || without_port
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '/' | '\\' | '*' | '[' | ']' | '@' | ':'))
    {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!("invalid host route: {host}"),
        ));
    }
    Ok(Some(without_port.to_ascii_lowercase()))
}

fn strip_host_port(host: &str) -> &str {
    let Some((name, port)) = host.rsplit_once(':') else {
        return host;
    };
    if !name.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) {
        name
    } else {
        host
    }
}

/// Dot-separated, non-empty labels of ASCII letters, digits, `-` and `_`.
pub fn is_dns_name(host: &str) -> bool {
    host.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

/// (EDG-103) The host list of an API key in the form it is stored and
/// compared: `*`, `*.<name>` or an exact host, normalized and without
/// repetition. An item that could never match a host is an error.
pub fn normalize_host_scope(items: &[String]) -> Result<Vec<String>, CoreError> {
    let mut scope = Vec::new();
    for item in items {
        let entry = normalize_host_scope_item(item.trim()).ok_or_else(|| {
            CoreError::new(
                "VALIDATION_ERROR",
                format!(
                    "invalid hosts entry {item:?}: expected a host name, \"*.\" and a host name, or \"*\" (punycode for an internationalized name)"
                ),
            )
        })?;
        if !scope.contains(&entry) {
            scope.push(entry);
        }
    }
    Ok(scope)
}

fn normalize_host_scope_item(item: &str) -> Option<String> {
    if item == "*" {
        return Some(item.to_owned());
    }
    let (prefix, name) = match item.strip_prefix("*.") {
        Some(name) if !name.starts_with(char::is_whitespace) => ("*.", name),
        Some(_) => return None,
        None => ("", item),
    };
    let name = normalize_host_alias(name).ok().flatten()?;
    is_dns_name(&name).then(|| format!("{prefix}{name}"))
}

/// Whether `scope` covers `item`, a host or an entry of another scope, both
/// normalized. `*.<name>` covers every host below `<name>`, never `<name>`.
pub(crate) fn host_scope_covers(scope: &[String], item: &str) -> bool {
    scope.iter().any(|entry| {
        let Some(parent) = entry.strip_prefix("*.") else {
            return entry == "*" || entry == item;
        };
        let name = match item.strip_prefix("*.") {
            Some(name) if name == parent => return true,
            Some(name) => name,
            None => item,
        };
        is_dns_name(name)
            && name
                .strip_suffix(parent)
                .is_some_and(|below| below.ends_with('.'))
    })
}

/// (EDG-103) Whether `principal` may give `host` (normalized) to an app that
/// does not own it yet. An absent host list is not an empty one: without a
/// list the worker scope decides, and an empty list allows no host.
pub fn principal_can_claim_host(principal: &ApiKeyPrincipal, host: &str) -> bool {
    principal.is_root
        || match &principal.hosts {
            Some(scope) => host_scope_covers(scope, host),
            None => principal.workers.iter().any(|entry| entry == "*"),
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root_principal;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn principal(workers: &[&str], hosts: Option<&[&str]>) -> ApiKeyPrincipal {
        ApiKeyPrincipal {
            workers: strings(workers),
            hosts: hosts.map(strings),
            is_root: false,
            ..root_principal()
        }
    }

    #[test]
    fn a_wildcard_covers_every_subdomain_and_never_the_name_itself() {
        let key = principal(&["loja"], Some(&["*.loja.test"]));
        for host in ["a.loja.test", "a.b.loja.test"] {
            assert!(principal_can_claim_host(&key, host), "{host}");
        }
        for host in [
            "loja.test",
            "xloja.test",
            ".loja.test",
            "a..loja.test",
            "a;b.loja.test",
            "a.loja.test.other",
        ] {
            assert!(!principal_can_claim_host(&key, host), "{host}");
        }
    }

    #[test]
    fn an_exact_entry_covers_only_that_host() {
        let key = principal(&["*"], Some(&["loja.test"]));
        assert!(principal_can_claim_host(&key, "loja.test"));
        assert!(!principal_can_claim_host(&key, "a.loja.test"));
        assert!(!principal_can_claim_host(&key, "outra.test"));
    }

    #[test]
    fn a_star_covers_any_host_even_with_restricted_workers() {
        let key = principal(&["loja"], Some(&["*"]));
        assert!(principal_can_claim_host(&key, "outra.test"));
    }

    #[test]
    fn an_absent_list_follows_the_workers_and_an_empty_one_allows_nothing() {
        assert!(principal_can_claim_host(&principal(&["*"], None), "a.test"));
        for workers in [&["loja"][..], &["loja*"], &[]] {
            assert!(!principal_can_claim_host(
                &principal(workers, None),
                "a.test"
            ));
        }
        for workers in [&["*"][..], &["loja"]] {
            assert!(!principal_can_claim_host(
                &principal(workers, Some(&[])),
                "a.test"
            ));
        }
    }

    #[test]
    fn root_may_claim_any_host() {
        let mut root = root_principal();
        root.workers = Vec::new();
        assert!(principal_can_claim_host(&root, "a.test"));
        root.hosts = Some(Vec::new());
        assert!(principal_can_claim_host(&root, "a.test"));
    }

    #[test]
    fn scope_entries_are_normalized_like_a_host_and_deduplicated() {
        let scope = normalize_host_scope(&strings(&[
            " Loja.Test.:443 ",
            "loja.test",
            "*.Loja.Test.",
            "*.loja.test:8080",
            "*",
            "10.0.0.7",
        ]))
        .unwrap();
        assert_eq!(scope, ["loja.test", "*.loja.test", "*", "10.0.0.7"]);
        assert!(normalize_host_scope(&[]).unwrap().is_empty());
    }

    #[test]
    fn an_entry_that_is_not_a_host_is_refused() {
        for item in [
            "",
            " ",
            ".",
            "*.",
            "**",
            "*loja.test",
            "a.*.test",
            "*.*.test",
            "*.*",
            "*. loja.test",
            "*..loja.test",
            ".loja.test",
            "a..test",
            "https://loja.test",
            "loja.test/path",
            "user@loja.test",
            "a.test;b.test",
            "a.test,b.test",
            "a.test:80:80",
            "[::1]",
            "*:443",
            "b\u{fc}cher.test",
        ] {
            let error = normalize_host_scope(&strings(&["ok.test", item])).expect_err(item);
            assert_eq!(error.code, "VALIDATION_ERROR", "{item}");
        }
    }

    #[test]
    fn a_scope_covers_only_the_entries_inside_it() {
        let scope = strings(&["*.loja.test", "exato.test"]);
        for item in ["*.loja.test", "*.a.loja.test", "a.loja.test", "exato.test"] {
            assert!(host_scope_covers(&scope, item), "{item}");
        }
        for item in ["*", "loja.test", "*.test", "*.xloja.test", "*.exato.test"] {
            assert!(!host_scope_covers(&scope, item), "{item}");
        }
        assert!(host_scope_covers(&strings(&["*"]), "*"));
        assert!(host_scope_covers(&strings(&["*"]), "*.test"));
        assert!(!host_scope_covers(&[], "a.test"));
    }
}
