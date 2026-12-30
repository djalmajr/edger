//! Pure security vocabulary and policy helpers.

use crate::hosts::host_scope_covers;
use crate::{ApiKeyPrincipal, CoreError};

pub const INTERNAL_REQUEST_HEADER: &str = "x-edger-internal";

/// O catálogo INTEIRO de permissions atribuíveis a uma key. `"*"` não é
/// armazenável de propósito: root já é tudo por construção, e manter keys
/// sempre enumeradas deixa a matemática de subconjunto da anti-escalada
/// trivial (nada de "glob concede glob").
pub const PERMISSION_CATALOG: &[&str] = &[
    "workers:read",
    "workers:install",
    "workers:delete",
    "workers:promote",
    "workers:toggle",
    "workers:invoke",
    "files:read",
    "files:write",
    "files:delete",
    "observability:read",
    "keys:manage",
    "secrets:read",
    "secrets:write",
    "secrets:bind",
    "secrets:rotate",
];

/// Anti-escalada da criação/edição de keys: quem concede não dá o que não
/// tem. Permissions precisam pertencer ao catálogo E (criador não-root) ao
/// conjunto do criador; namespaces e workers concedidos exigem `"*"` do
/// criador ou pertinência LITERAL na lista dele — sem subsunção de glob
/// (decidir se "p-abc*" contém "p-abc-api*" é convite a bug de segurança).
/// `hosts` chega normalizado (`normalize_host_scope`) e segue
/// `validate_hosts_grant`.
pub fn validate_key_grant(
    creator: &ApiKeyPrincipal,
    permissions: &[String],
    namespaces: &[String],
    workers: &[String],
    hosts: Option<&[String]>,
) -> Result<(), CoreError> {
    if permissions.is_empty() {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "at least one permission is required",
        ));
    }
    for permission in permissions {
        if !PERMISSION_CATALOG.contains(&permission.as_str()) {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                format!("unknown permission: {permission}"),
            ));
        }
        if !principal_has_permission(creator, permission) {
            return Err(CoreError::new(
                "KEY_GRANT_DENIED",
                format!("creator lacks permission being granted: {permission}"),
            ));
        }
    }
    validate_scope_grant(creator, "namespace", namespaces, &creator.namespaces)?;
    validate_scope_grant(creator, "worker", workers, &creator.workers)?;
    validate_hosts_grant(creator, hosts)
}

/// (EDG-103) A creator gives only the hosts it may claim itself. One with a
/// list never creates a key without one, which would follow the worker scope
/// instead; one without a list gives hosts only when its workers are `"*"`.
fn validate_hosts_grant(
    creator: &ApiKeyPrincipal,
    hosts: Option<&[String]>,
) -> Result<(), CoreError> {
    if creator.is_root {
        return Ok(());
    }
    let denied = |detail: String| Err(CoreError::new("KEY_GRANT_DENIED", detail));
    match (&creator.hosts, hosts) {
        (Some(_), None) => {
            denied("creator has a hosts list and cannot grant a key without one".into())
        }
        (_, None) => Ok(()),
        (owned, Some(granted)) => {
            let any_worker = creator.workers.iter().any(|entry| entry == "*");
            let refused = granted.iter().find(|entry| match owned {
                Some(owned) => !host_scope_covers(owned, entry),
                None => !any_worker,
            });
            match refused {
                Some(entry) => denied(format!("creator cannot grant host scope: {entry}")),
                None => Ok(()),
            }
        }
    }
}

/// Somente sessões de administradores do console delegam gestão de usuários.
pub fn console_actor_is_manager(actor: &ApiKeyPrincipal) -> bool {
    actor.is_root || (actor.key_prefix == "ses" && actor.role == "admin")
}

/// Cobertura literal do estado do alvo, sem subsunção de glob.
pub fn console_actor_can_manage(actor: &ApiKeyPrincipal, target: &ApiKeyPrincipal) -> bool {
    if target.is_root {
        return false;
    }
    if actor.is_root {
        return true;
    }
    console_actor_is_manager(actor)
        && actor.id != target.id
        && target.role == "operator"
        && target
            .permissions
            .iter()
            .all(|entry| actor.permissions.contains(entry))
        && [&target.namespaces, &target.workers]
            .into_iter()
            .zip([&actor.namespaces, &actor.workers])
            .all(|(granted, owned)| {
                owned.iter().any(|entry| entry == "*")
                    || granted.iter().all(|entry| owned.contains(entry))
            })
}

pub fn validate_console_role(
    actor: &ApiKeyPrincipal,
    role: Option<&str>,
    patch: bool,
) -> Result<(), CoreError> {
    if !console_actor_is_manager(actor)
        || (!actor.is_root && (patch && role.is_some() || role == Some("admin")))
    {
        return Err(CoreError::new("FORBIDDEN", "forbidden"));
    }
    if role.is_some_and(|role| !matches!(role, "operator" | "admin")) {
        return Err(CoreError::new("VALIDATION_ERROR", "invalid role"));
    }
    Ok(())
}

/// Mesmo validador de keys, com erro de autoridade sem revelar grants. Um
/// usuário do console não tem lista de hosts.
pub fn validate_console_grant(
    actor: &ApiKeyPrincipal,
    permissions: &[String],
    namespaces: &[String],
    workers: &[String],
) -> Result<(), CoreError> {
    validate_key_grant(actor, permissions, namespaces, workers, None).map_err(|err| {
        if err.code == "KEY_GRANT_DENIED" {
            CoreError::new("FORBIDDEN", "forbidden")
        } else {
            err
        }
    })
}

fn validate_scope_grant(
    creator: &ApiKeyPrincipal,
    kind: &str,
    granted: &[String],
    owned: &[String],
) -> Result<(), CoreError> {
    if granted.is_empty() {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!("at least one {kind} entry is required (use \"*\")"),
        ));
    }
    if creator.is_root || owned.iter().any(|entry| entry == "*") {
        return Ok(());
    }
    for entry in granted {
        if !owned.contains(entry) {
            return Err(CoreError::new(
                "KEY_GRANT_DENIED",
                format!("creator cannot grant {kind} scope: {entry}"),
            ));
        }
    }
    Ok(())
}

pub fn is_mutating_method(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "POST" | "PUT" | "PATCH" | "DELETE"
    )
}

pub fn principal_has_permission(principal: &ApiKeyPrincipal, permission: &str) -> bool {
    principal.is_root
        || principal
            .permissions
            .iter()
            .any(|candidate| candidate == "*" || candidate == permission)
}

pub fn principal_can_access_optional_namespace(
    principal: &ApiKeyPrincipal,
    namespace: Option<&str>,
) -> bool {
    if principal.is_root {
        return true;
    }
    match namespace {
        Some(namespace) if !namespace.is_empty() => principal
            .namespaces
            .iter()
            .any(|candidate| candidate == "*" || candidate == namespace),
        _ => principal
            .namespaces
            .iter()
            .any(|candidate| candidate == "*"),
    }
}

pub fn require_same_origin(origin: Option<&str>, host: Option<&str>) -> Result<(), CoreError> {
    let origin = origin.ok_or_else(|| CoreError::new("CSRF_DENIED", "origin required"))?;
    let host = host.ok_or_else(|| CoreError::new("CSRF_DENIED", "host required"))?;
    let origin_host = origin_authority(origin)?;
    if origin_host.eq_ignore_ascii_case(host) {
        Ok(())
    } else {
        Err(CoreError::new("CSRF_DENIED", "origin does not match host"))
    }
}

pub fn is_sensitive_env_key(key: &str) -> bool {
    let normalized = key.to_ascii_uppercase();
    normalized.starts_with("AWS_")
        || normalized.starts_with("GITHUB_")
        || normalized.starts_with("OPENAI_")
        || normalized.starts_with("ANTHROPIC_")
        || normalized.starts_with("STRIPE_")
        || normalized.starts_with("DATABASE_")
        || normalized.starts_with("DB_")
        || normalized.starts_with("API_KEY")
        || normalized.starts_with("AUTH_KEY")
        || normalized.starts_with("SECRET_KEY")
        || normalized.starts_with("PRIVATE_KEY")
        || normalized.ends_with("_KEY")
        || normalized.ends_with("_TOKEN")
        || normalized.ends_with("_SECRET")
        || normalized.ends_with("_PASSWORD")
}

fn origin_authority(origin: &str) -> Result<&str, CoreError> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .ok_or_else(|| CoreError::new("CSRF_DENIED", "origin protocol is not allowed"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(CoreError::new(
            "CSRF_DENIED",
            "origin authority is not allowed",
        ));
    }
    Ok(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped_principal(namespaces: Vec<&str>, permissions: Vec<&str>) -> ApiKeyPrincipal {
        ApiKeyPrincipal {
            id: 1,
            name: "operator".into(),
            key_prefix: "operator".into(),
            role: "operator".into(),
            permissions: permissions.into_iter().map(str::to_string).collect(),
            namespaces: namespaces.into_iter().map(str::to_string).collect(),
            workers: vec!["*".into()],
            hosts: None,
            is_root: false,
            expires_at: None,
            rate_limit: None,
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn console_management_requires_session_admin_and_literal_coverage() {
        let mut actor = scoped_principal(vec!["@acme"], vec!["workers:read"]);
        actor.id = 10;
        actor.role = "admin".into();
        actor.key_prefix = "ses".into();
        actor.workers = strings(&["p-abc*"]);
        let mut target = actor.clone();
        target.id = 11;
        target.role = "operator".into();
        assert!(console_actor_can_manage(&actor, &target));
        for field in ["permission", "namespace", "worker", "role", "self", "root"] {
            let mut denied = target.clone();
            match field {
                "permission" => denied.permissions.push("workers:install".into()),
                "namespace" => denied.namespaces = strings(&["@other"]),
                "worker" => denied.workers = strings(&["p-abc-api"]),
                "role" => denied.role = "admin".into(),
                "self" => denied.id = actor.id,
                "root" => denied.is_root = true,
                _ => unreachable!(),
            }
            assert!(!console_actor_can_manage(&actor, &denied), "{field}");
        }
        actor.key_prefix = "egk_admin".into();
        assert!(!console_actor_can_manage(&actor, &target));
        assert!(console_actor_can_manage(
            &crate::principal::root_principal(),
            &target
        ));
    }

    #[test]
    fn console_role_assignment_and_grant_use_real_actor() {
        let mut actor = scoped_principal(vec!["@acme"], vec!["workers:read"]);
        actor.role = "admin".into();
        actor.key_prefix = "ses".into();
        assert!(validate_console_role(&actor, None, false).is_ok());
        assert!(validate_console_role(&actor, Some("operator"), false).is_ok());
        for (role, patch) in [
            (Some("admin"), false),
            (Some("operator"), true),
            (Some("admin"), true),
        ] {
            assert_eq!(
                validate_console_role(&actor, role, patch).unwrap_err().code,
                "FORBIDDEN"
            );
        }
        assert!(
            validate_console_role(&crate::principal::root_principal(), Some("admin"), true).is_ok()
        );
        assert!(validate_console_grant(
            &actor,
            &strings(&["workers:read"]),
            &strings(&["@acme"]),
            &strings(&["*"])
        )
        .is_ok());
        let denied = validate_console_grant(
            &actor,
            &strings(&["workers:install"]),
            &strings(&["@acme"]),
            &strings(&["*"]),
        )
        .unwrap_err();
        assert_eq!(denied.code, "FORBIDDEN");
        assert_eq!(denied.message, "forbidden");
    }

    #[test]
    fn permission_catalog_has_fifteen_entries_in_stable_order() {
        // A ordem é contrato: a migração de keys no boot a usa para
        // reordenar, e o espelho do cPanel (api.ts) a repete na tela de keys.
        // `secrets:read`/`secrets:write` (EDG-38) e `secrets:bind`/
        // `secrets:rotate` (EDG-69) entram no fim: keys existentes não as
        // ganham por migração.
        assert_eq!(
            PERMISSION_CATALOG,
            &[
                "workers:read",
                "workers:install",
                "workers:delete",
                "workers:promote",
                "workers:toggle",
                "workers:invoke",
                "files:read",
                "files:write",
                "files:delete",
                "observability:read",
                "keys:manage",
                "secrets:read",
                "secrets:write",
                "secrets:bind",
                "secrets:rotate",
            ]
        );
    }

    #[test]
    fn same_origin_requires_http_authority_matching_host() {
        assert!(require_same_origin(Some("https://edger.local"), Some("edger.local")).is_ok());
        assert!(require_same_origin(Some("ftp://edger.local"), Some("edger.local")).is_err());
        assert!(
            require_same_origin(Some("https://user:pass@edger.local"), Some("edger.local"))
                .is_err()
        );
        assert!(require_same_origin(Some("https://evil.local"), Some("edger.local")).is_err());
    }

    #[test]
    fn namespace_access_requires_star_for_unscoped_resources() {
        let acme = scoped_principal(vec!["@acme"], vec!["workers:read"]);
        assert!(principal_can_access_optional_namespace(
            &acme,
            Some("@acme")
        ));
        assert!(!principal_can_access_optional_namespace(
            &acme,
            Some("@other")
        ));
        assert!(!principal_can_access_optional_namespace(&acme, None));

        let wildcard = scoped_principal(vec!["*"], vec!["workers:read"]);
        assert!(principal_can_access_optional_namespace(&wildcard, None));
    }

    #[test]
    fn key_grant_requires_subset_of_creator() {
        use crate::principal::root_principal;

        let creator = scoped_principal(vec!["@acme"], vec!["keys:manage", "workers:read"]);

        // Subconjunto literal passa.
        assert!(validate_key_grant(
            &creator,
            &strings(&["workers:read"]),
            &strings(&["@acme"]),
            &strings(&["*"]), // criador tem workers ["*"]
            None
        )
        .is_ok());

        // Permission que o criador não tem é negada.
        let err = validate_key_grant(
            &creator,
            &strings(&["workers:install"]),
            &strings(&["@acme"]),
            &strings(&["*"]),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "KEY_GRANT_DENIED");

        // Namespace fora da lista do criador é negado.
        let err = validate_key_grant(
            &creator,
            &strings(&["workers:read"]),
            &strings(&["@other"]),
            &strings(&["*"]),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "KEY_GRANT_DENIED");

        // "*" não é permission armazenável nem para root.
        let err = validate_key_grant(
            &root_principal(),
            &strings(&["*"]),
            &strings(&["*"]),
            &strings(&["*"]),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");

        // Root concede qualquer entrada do catálogo em qualquer escopo.
        assert!(validate_key_grant(
            &root_principal(),
            &strings(&["workers:install", "keys:manage"]),
            &strings(&["@qualquer"]),
            &strings(&["p-abc*"]),
            None
        )
        .is_ok());

        // Listas vazias são inválidas.
        let err = validate_key_grant(&creator, &[], &strings(&["*"]), &strings(&["*"]), None)
            .unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
    }

    #[test]
    fn key_grant_worker_scope_is_literal_membership() {
        let mut creator = scoped_principal(vec!["*"], vec!["keys:manage", "workers:invoke"]);
        creator.workers = strings(&["p-abc*", "hello"]);

        // Entrada literal da lista do criador passa (mesmo sendo glob).
        assert!(validate_key_grant(
            &creator,
            &strings(&["workers:invoke"]),
            &strings(&["*"]),
            &strings(&["hello"]),
            None
        )
        .is_ok());
        assert!(validate_key_grant(
            &creator,
            &strings(&["workers:invoke"]),
            &strings(&["*"]),
            &strings(&["p-abc*"]),
            None
        )
        .is_ok());

        // SEM subsunção de glob: "p-abc-api" não está literalmente na lista.
        let err = validate_key_grant(
            &creator,
            &strings(&["workers:invoke"]),
            &strings(&["*"]),
            &strings(&["p-abc-api"]),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, "KEY_GRANT_DENIED");
    }

    #[test]
    fn sensitive_env_patterns_match_runtime_secrets() {
        for key in [
            "DATABASE_URL",
            "DB_PASSWORD",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "CLIENT_SECRET",
            "PRIVATE_KEY",
            "STRIPE_SECRET_KEY",
        ] {
            assert!(is_sensitive_env_key(key), "{key} should be filtered");
        }
        assert!(!is_sensitive_env_key("PUBLIC_FLAG"));
    }

    #[test]
    fn a_creator_grants_only_the_hosts_it_may_claim() {
        let grant = |creator: &ApiKeyPrincipal, hosts: Option<&[&str]>| {
            validate_key_grant(
                creator,
                &strings(&["workers:install"]),
                &strings(&["*"]),
                &creator.workers,
                hosts.map(strings).as_deref(),
            )
            .map_err(|err| err.code)
        };
        let denied = Err("KEY_GRANT_DENIED".to_string());

        // A list grants what it covers, and never the absence of a list.
        let mut creator = scoped_principal(vec!["*"], vec!["workers:install"]);
        creator.hosts = Some(strings(&["*.loja.test"]));
        assert_eq!(grant(&creator, Some(&["a.loja.test"])), Ok(()));
        assert_eq!(grant(&creator, Some(&["*.loja.test"])), Ok(()));
        assert_eq!(grant(&creator, Some(&[])), Ok(()));
        for hosts in [
            &["loja.test"][..],
            &["*"],
            &["*.test"],
            &["a.loja.test", "outra.test"],
        ] {
            assert_eq!(grant(&creator, Some(hosts)), denied, "{hosts:?}");
        }
        assert_eq!(grant(&creator, None), denied);
        creator.hosts = Some(Vec::new());
        assert_eq!(grant(&creator, Some(&[])), Ok(()));
        assert_eq!(grant(&creator, Some(&["a.loja.test"])), denied);
        assert_eq!(grant(&creator, None), denied);

        // Without a list the worker scope decides.
        creator.hosts = None;
        assert_eq!(grant(&creator, Some(&["*"])), Ok(()));
        assert_eq!(grant(&creator, None), Ok(()));
        creator.workers = strings(&["loja"]);
        assert_eq!(grant(&creator, None), Ok(()));
        assert_eq!(grant(&creator, Some(&[])), Ok(()));
        assert_eq!(grant(&creator, Some(&["a.loja.test"])), denied);

        // Root grants anything.
        let root = crate::principal::root_principal();
        assert_eq!(grant(&root, Some(&["*"])), Ok(()));
        assert_eq!(grant(&root, None), Ok(()));
    }
}
