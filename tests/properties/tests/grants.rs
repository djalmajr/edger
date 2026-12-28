//! What a key may do, for any key and any host, and not for chosen examples.
//! The small vocabularies are on purpose: entries that are almost equal are where
//! a rule about names goes wrong.

use edger_core::hosts::{
    is_dns_name, is_readable_authority, normalize_host_alias, normalize_host_scope,
    principal_can_claim_host,
};
use edger_core::security::{principal_has_permission, validate_key_grant};
use edger_core::{
    principal_can_access_namespace, principal_can_access_worker, root_principal, ApiKeyPrincipal,
};
use tear_pbt::prelude::*;

const PERMISSIONS: [&str; 4] = [
    "workers:read",
    "workers:install",
    "keys:manage",
    "files:write",
];
const NAMESPACES: [&str; 4] = ["*", "@a", "@ab", "@b"];
const WORKERS: [&str; 6] = ["*", "a", "a*", "ab", "ab*", "b"];
const HOSTS: [&str; 8] = [
    "*",
    "a.test",
    "*.a.test",
    "x.a.test",
    "*.x.a.test",
    "xa.test",
    "test",
    "*.test",
];
/// Hosts and names that a key is asked about, besides the ones it lists.
const PROBES: [&str; 7] = [
    "a.test",
    "x.a.test",
    "y.x.a.test",
    "xa.test",
    "x.xa.test",
    "test",
    "other.example",
];

fn some_of(words: &'static [&'static str]) -> Gen<Vec<String>> {
    gens::vec(gens::constant_from(words.to_vec()), 0..=3)
        .map(|words| words.into_iter().map(String::from).collect())
}

fn hosts() -> Gen<Option<Vec<String>>> {
    gens::option(some_of(&HOSTS)).map(|hosts| {
        // As the routes store them.
        hosts.map(|hosts| normalize_host_scope(&hosts).unwrap())
    })
}

fn key() -> Gen<ApiKeyPrincipal> {
    gens::tuple((
        some_of(&PERMISSIONS),
        some_of(&NAMESPACES),
        some_of(&WORKERS),
        hosts(),
    ))
    .map(
        |(permissions, namespaces, workers, hosts)| ApiKeyPrincipal {
            id: 1,
            name: "key".into(),
            key_prefix: "egk".into(),
            role: "operator".into(),
            permissions,
            namespaces,
            workers,
            hosts,
            is_root: false,
            ..root_principal()
        },
    )
}

/// Up to three entries, most of them from what the creator has: two keys drawn
/// apart are almost never a grant that is accepted.
fn asked(owned: &[String], words: &'static [&'static str]) -> Gen<Vec<String>> {
    let any = gens::constant_from(words.to_vec()).map(String::from);
    let one = if owned.is_empty() {
        any
    } else {
        gens::frequency([(6, gens::constant_from(owned.to_vec())), (1, any)])
    };
    gens::vec(one, 1..=3)
}

/// A creator, and the key that it asks for.
fn creator_and_child() -> Gen<(ApiKeyPrincipal, ApiKeyPrincipal)> {
    key().flat_map(|creator| {
        let asked_hosts = asked(creator.hosts.as_deref().unwrap_or(&[]), &HOSTS)
            .map(|hosts| normalize_host_scope(&hosts).unwrap());
        gens::tuple((
            asked(&creator.permissions, &PERMISSIONS),
            asked(&creator.namespaces, &NAMESPACES),
            asked(&creator.workers, &WORKERS),
            gens::option(asked_hosts),
        ))
        .map(move |(permissions, namespaces, workers, hosts)| {
            let child = ApiKeyPrincipal {
                permissions,
                namespaces,
                workers,
                hosts,
                ..creator.clone()
            };
            (creator.clone(), child)
        })
    })
}

/// Whoever creates a key never gives it something that they may not do.
#[tear_pbt::test(runs = 2_000)]
fn a_key_can_do_nothing_that_its_creator_cannot() {
    property(creator_and_child(), |cx, (creator, child)| {
        let granted = validate_key_grant(
            &creator,
            &child.permissions,
            &child.namespaces,
            &child.workers,
            child.hosts.as_deref(),
        );
        cx.collect(if granted.is_ok() {
            "granted"
        } else {
            "refused"
        });
        if granted.is_err() {
            return;
        }
        for permission in PERMISSIONS {
            prop_assert!(
                !principal_has_permission(&child, permission)
                    || principal_has_permission(&creator, permission)
            );
        }
        for namespace in NAMESPACES {
            prop_assert!(
                !principal_can_access_namespace(&child, namespace)
                    || principal_can_access_namespace(&creator, namespace)
            );
        }
        for worker in ["a", "ab", "abc", "b", "ba"] {
            prop_assert!(
                !principal_can_access_worker(&child, worker)
                    || principal_can_access_worker(&creator, worker)
            );
        }
        for host in PROBES {
            prop_assert!(
                !principal_can_claim_host(&child, host) || principal_can_claim_host(&creator, host)
            );
        }
    })
    .cover("granted", 10.0)
    .cover("refused", 10.0)
    .check();
}

fn label() -> Gen<String> {
    gens::string_of(gens::constant_from(vec!['a', 'b', '1', '-', '_']), 1..=3)
}

fn name() -> Gen<String> {
    gens::vec(label(), 1..=3).map(|labels| labels.join("."))
}

/// `*.<name>` is every host below the name: not the name, nor one that only ends
/// with the same text.
#[tear_pbt::test(runs = 500)]
fn a_wildcard_covers_what_is_below_the_name_and_nothing_else() {
    property(
        gens::tuple((name(), name(), label())),
        |_cx, (parent, below, glued)| {
            let key = ApiKeyPrincipal {
                hosts: Some(normalize_host_scope(&[format!("*.{parent}")]).unwrap()),
                is_root: false,
                ..root_principal()
            };
            prop_assert!(principal_can_claim_host(&key, &format!("{below}.{parent}")));
            prop_assert!(!principal_can_claim_host(&key, &parent));
            prop_assert!(!principal_can_claim_host(&key, &format!("{glued}{parent}")));
        },
    )
    .check();
}

/// What the server lets through as the host of a request is what its routes can
/// read, and reading it again changes nothing.
#[tear_pbt::test(runs = 2_000)]
fn a_host_that_is_let_through_is_one_that_the_routes_read() {
    let characters = vec![
        'a', 'B', '1', '-', '.', ':', '4', ' ', '\t', '/', '*', '@', 'é', '\n',
    ];
    let raw = gens::one_of([
        gens::string_of(gens::constant_from(characters), 0..=8),
        gens::tuple((
            name(),
            gens::constant_from(vec!["", ".", ":", ":80", ".:443", " "]),
        ))
        .map(|(name, end)| format!("{name}{end}")),
    ]);
    property(raw, |cx, raw| {
        let accepted = is_readable_authority(&raw);
        cx.collect(if accepted { "accepted" } else { "refused" });
        assume!(accepted);
        let read = normalize_host_alias(&raw);
        prop_assert!(read.is_ok());
        if let Ok(Some(host)) = read {
            prop_assert!(is_dns_name(&host));
            prop_assert_eq!(normalize_host_alias(&host).unwrap(), Some(host));
        }
    })
    .check();
}
