//! (EDG-202) The form of the `namespaces` and `workers` entries of a key and
//! of a console user.
//!
//! An entry that no app can match gives no access and looks as if it did, so
//! it is refused when it is written. What is already stored is not checked.

use crate::CoreError;

/// Refuses the entries that could never match. `kept` has the entries that the
/// account already had: an edit that sends them back is not refused for them.
pub fn validate_scope_entries(
    kind: ScopeKind,
    entries: &[String],
    kept: &[String],
) -> Result<(), CoreError> {
    let refused = entries
        .iter()
        .find(|entry| !kind.can_match(entry) && !kept.contains(entry));
    match refused {
        None => Ok(()),
        Some(entry) => Err(CoreError::new(
            "VALIDATION_ERROR",
            format!(
                "invalid {} entry {entry:?}: expected {}",
                kind.field(),
                kind.expected()
            ),
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeKind {
    Namespace,
    Worker,
}

impl ScopeKind {
    fn field(self) -> &'static str {
        match self {
            Self::Namespace => "namespaces",
            Self::Worker => "workers",
        }
    }

    fn expected(self) -> &'static str {
        match self {
            Self::Namespace => "\"@scope\" or \"*\"",
            Self::Worker => {
                "an app name (\"shop\" or \"@scope/shop\"), its start and a final \"*\" (\"shop-*\"), or \"*\""
            }
        }
    }

    /// The same comparisons as `principal_can_access_namespace` and
    /// `principal_can_access_worker`, asked for every name an app may have.
    fn can_match(self, entry: &str) -> bool {
        if entry == "*" {
            return true;
        }
        match self {
            Self::Namespace => entry.strip_prefix('@').is_some_and(is_name),
            Self::Worker => match entry.strip_suffix('*') {
                Some(start) => is_start_of_app_name(start),
                None => is_app_name(entry),
            },
        }
    }
}

fn is_app_name(name: &str) -> bool {
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, local)| is_name(scope) && is_name(local)),
        None => is_name(name),
    }
}

fn is_start_of_app_name(start: &str) -> bool {
    match start.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, local)) => is_name(scope) && (local.is_empty() || is_name(local)),
            None => scoped.is_empty() || is_name(scoped),
        },
        None => is_name(start),
    }
}

/// One segment of the address of an app. `@` begins a version there, and the
/// others never appear in an address as they are.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '/' | '@'
                        | '*'
                        | '?'
                        | '#'
                        | '%'
                        | '"'
                        | '<'
                        | '>'
                        | '['
                        | ']'
                        | '\\'
                        | '^'
                        | '`'
                        | '{'
                        | '|'
                        | '}'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{principal_can_access_worker, root_principal, ApiKeyPrincipal};

    fn accepted(kind: ScopeKind, entry: &str) -> bool {
        validate_scope_entries(kind, &[entry.to_owned()], &[]).is_ok()
    }

    #[test]
    fn a_worker_entry_is_a_name_the_start_of_one_or_a_star() {
        for (entry, app) in [
            ("*", "anything"),
            ("shop", "shop"),
            ("shop-*", "shop-api"),
            ("p.abc_1", "p.abc_1"),
            ("loja-são", "loja-são"),
            ("@acme/shop", "@acme/shop"),
            ("@acme/*", "@acme/shop"),
            ("@acme/sh*", "@acme/shop"),
            ("@ac*", "@acme/shop"),
            ("@*", "@acme/shop"),
        ] {
            assert!(accepted(ScopeKind::Worker, entry), "{entry}");
            let key = ApiKeyPrincipal {
                workers: vec![entry.into()],
                is_root: false,
                ..root_principal()
            };
            assert!(principal_can_access_worker(&key, app), "{entry} and {app}");
        }
    }

    #[test]
    fn a_worker_entry_that_matches_no_app_is_refused() {
        for entry in [
            "",
            " ",
            " shop",
            "shop ",
            "my shop",
            "[unclosed{bad",
            "**",
            "*shop",
            "sh*op",
            "shop?",
            "^shop$|^blog$",
            "shop/",
            "shop/api",
            "/shop",
            "@acme",
            "@/shop",
            "@acme/",
            "@acme/shop/api",
            "@acme/shop/*",
            "@@acme/shop",
            "shop@1.0.0",
            "shop@*",
            "shop\n",
        ] {
            assert!(!accepted(ScopeKind::Worker, entry), "{entry:?}");
        }
    }

    #[test]
    fn a_namespace_entry_is_a_scope_or_a_star() {
        for entry in ["*", "@acme", "@acme-1"] {
            assert!(accepted(ScopeKind::Namespace, entry), "{entry}");
        }
        for entry in [
            "",
            "acme",
            "@",
            "@acme*",
            "@*",
            "@acme/",
            "@acme/shop",
            "@ac me",
            "[acme]",
        ] {
            assert!(!accepted(ScopeKind::Namespace, entry), "{entry:?}");
        }
    }

    #[test]
    fn the_error_names_the_field_and_the_entry() {
        let entries = ["shop".to_owned(), "[bad".to_owned()];
        let error = validate_scope_entries(ScopeKind::Worker, &entries, &[]).unwrap_err();
        assert_eq!(error.code, "VALIDATION_ERROR");
        assert!(
            error
                .message
                .starts_with("invalid workers entry \"[bad\": expected"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_entry_that_the_account_already_had_is_not_refused() {
        let old = ["[bad".to_owned()];
        assert!(validate_scope_entries(ScopeKind::Worker, &old, &old).is_ok());
        let more = ["[bad".to_owned(), "{worse".to_owned()];
        assert!(validate_scope_entries(ScopeKind::Worker, &more, &old).is_err());
    }
}
