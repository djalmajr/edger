//! Contrato HTTP da gestão de usuários adicionais da console EdgeR
//! (root-only): endpoints, shape exato do registro esperado pelo cPanel
//! (`parseAdminUser` de `workers/core/cpanel/src/lib/api.ts`), gates de
//! permissão/namespace/worker, 401/403, revogação de sessão em
//! desativação/redução/reset/exclusão, erros de login genéricos e o offload
//! limitado dos cálculos Argon2 (spawn_blocking + slots compartilhados).
//!
//! Os testes injetam `ConnectInfo` (IP real do listener) como em produção.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use edger_core::WorkerManifest;
use edger_isolation::MockIsolate;
use edger_orchestrator::{
    build_pipeline, ApiKeyService, ConsoleAuthService, ControlAuth, ManifestIndex,
    OrchestratorState, ServerState, SESSION_PREFIX,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::{Service, ServiceExt};

/// Tests below that toggle, promote, recycle or delete workers share the
/// process-global mutation plane (`MUTATION_PLANE`, D36) and these fixtures
/// use FIXED worker dirs, so two of them running in parallel claim the same
/// version slot and one gets `DEPLOY_IN_PROGRESS`. Serialize them.
static MUTATION_PLANE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ROOT_KEY: &str = "test-root";
const STRONG: &str = "Str0ng!Passw0rd";
const STRONG_2: &str = "An0ther!Passw0rd";
const OP_PASSWORD: &str = "Op3rator!Passw0rd";
const OP_PASSWORD_2: &str = "Op3rator!Passw0rd2";
const IP_A: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const IP_B: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(MockIsolate::new())
    }
}

fn insert_worker(index: &mut ManifestIndex, name: &str) {
    index
        .insert(
            PathBuf::from(format!("/workers/{name}")),
            WorkerManifest {
                name: name.into(),
                version: Some("1.0.0".into()),
                ..Default::default()
            },
        )
        .unwrap();
}

fn state_with_console(console: Arc<ConsoleAuthService>) -> OrchestratorState {
    let mut auth = ControlAuth::with_static_key(ROOT_KEY);
    auth = auth.with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()));
    auth = auth.with_console_service(console);
    let mut index = ManifestIndex::new();
    insert_worker(&mut index, "hello");
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index,
        auth,
    }
}

fn seeded_console() -> Arc<ConsoleAuthService> {
    let service = Arc::new(ConsoleAuthService::in_memory().unwrap());
    service.seed_root_if_empty(Some(STRONG)).unwrap();
    service
}

fn json_body(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// Requisição de teste com IP REAL injetado (padrão produção: o listener
/// expõe `ConnectInfo`); `headers` são pares (name, value).
async fn send(
    app: &Router,
    ip: Ipv4Addr,
    method: &str,
    uri: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Value, String) {
    let mut make = app
        .clone()
        .into_make_service_with_connect_info::<SocketAddr>();
    let service = make
        .call(SocketAddr::new(IpAddr::V4(ip), 54321))
        .await
        .unwrap();
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let response = service
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, response_headers, json, text)
}

fn host_headers() -> Vec<(&'static str, String)> {
    vec![("host", "edger.local".into())]
}

fn bearer(token: &str) -> (&str, String) {
    ("authorization", format!("Bearer {token}"))
}

fn root_headers() -> Vec<(&'static str, String)> {
    host_headers()
        .into_iter()
        .chain(std::iter::once(bearer(ROOT_KEY)))
        .collect()
}

async fn login(app: &Router, ip: Ipv4Addr, username: &str, password: &str) -> (StatusCode, Value) {
    let (status, _h, json, _text) = send(
        app,
        ip,
        "POST",
        "/api/admin/login",
        host_headers(),
        json_body(&json!({ "username": username, "password": password })),
    )
    .await;
    (status, json)
}

// Completa o fluxo obrigatório e mantém a senha escolhida pelo fixture.
// Os testes do estado temporário chamam `login` diretamente.
async fn ready_login(
    app: &Router,
    ip: Ipv4Addr,
    username: &str,
    password: &str,
) -> (StatusCode, Value) {
    let (status, mut payload) = login(app, ip, username, password).await;
    if status != StatusCode::OK || payload["mustChangePassword"] != true {
        return (status, payload);
    }
    let intermediate = format!("{password}!Changed1");
    for (current, new) in [
        (password, intermediate.as_str()),
        (intermediate.as_str(), password),
    ] {
        let token = payload["token"].as_str().unwrap();
        let (status, _, result, text) = send(
            app,
            ip,
            "POST",
            "/api/admin/me/password",
            vec![bearer(token)],
            json_body(&json!({"current":current,"new":new})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        payload = result;
    }
    payload["mustChangePassword"] = json!(false);
    (StatusCode::OK, payload)
}

fn console_user_request(name: &str, role: &str) -> Value {
    json!({"username":name,"password":OP_PASSWORD,"role":role,
        "permissions":edger_core::security::PERMISSION_CATALOG,"namespaces":["*"],"workers":["*"]})
}

async fn user_call(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let (status, _, result, _) = send(
        app,
        IP_A,
        method,
        uri,
        vec![bearer(token)],
        if body.is_null() {
            vec![]
        } else {
            json_body(&body)
        },
    )
    .await;
    (status, result)
}

async fn create_console_user(app: &Router, token: &str, request: Value) -> Value {
    let (status, payload) = user_call(app, token, "POST", "/api/admin/users", request).await;
    assert_eq!(status, StatusCode::CREATED, "{payload}");
    assert_eq!(payload["user"]["mustChangePassword"], true);
    payload["user"].clone()
}

async fn console_manager(app: &Router, name: &str, request: Value) -> (i64, String) {
    let user = create_console_user(app, ROOT_KEY, request).await;
    let (status, payload) = ready_login(app, IP_A, name, OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    (
        user["id"].as_i64().unwrap(),
        payload["token"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn console_admin_manages_covered_operator_lifecycle_and_session_revocation() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let (_, manager) =
        console_manager(&app, "manager", console_user_request("manager", "admin")).await;
    let operator =
        create_console_user(&app, &manager, console_user_request("target", "operator")).await;
    let id = operator["id"].as_i64().unwrap();
    assert_eq!(operator["manageable"], true);
    let uri = format!("/api/admin/users/{id}");
    for patch in [
        json!({"permissions":["workers:read"]}),
        json!({"disabled":true}),
        json!({"disabled":false}),
    ] {
        let (status, result) = user_call(&app, &manager, "PATCH", &uri, patch).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["user"]["manageable"], true);
    }
    let (_, payload) = login(&app, IP_A, "target", OP_PASSWORD).await;
    let target_token = payload["token"].as_str().unwrap();
    let (status, sessions) =
        user_call(&app, &manager, "GET", "/api/admin/sessions", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let session = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["username"] == "target")
        .unwrap();
    assert_eq!(session["revocable"], true);
    let (status, result) = user_call(
        &app,
        &manager,
        "DELETE",
        &format!("/api/admin/sessions/{}", session["id"].as_str().unwrap()),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        user_call(&app, target_token, "GET", "/api/admin/session", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (_, second) = login(&app, IP_A, "target", OP_PASSWORD).await;
    let (status, reset) = user_call(
        &app,
        &manager,
        "POST",
        &format!("{uri}/reset-password"),
        json!({"password":OP_PASSWORD_2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reset}");
    assert_eq!(reset["user"]["mustChangePassword"], true);
    assert_eq!(
        user_call(
            &app,
            second["token"].as_str().unwrap(),
            "GET",
            "/api/admin/session",
            Value::Null
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, reset_login) = login(&app, IP_A, "target", OP_PASSWORD_2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reset_login["mustChangePassword"], true);
    assert_eq!(
        user_call(&app, &manager, "DELETE", &uri, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        user_call(
            &app,
            reset_login["token"].as_str().unwrap(),
            "GET",
            "/api/admin/session",
            Value::Null
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_scope_that_no_app_can_match_is_refused_only_when_it_is_new() {
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service.clone()));
    let wrong = [
        ("namespaces", json!(["acme"])),
        ("namespaces", json!([])),
        ("workers", json!(["shop", "[unclosed{bad"])),
        ("workers", json!([])),
    ];
    for (field, value) in &wrong {
        let mut request = console_user_request("alice", "operator");
        request[*field] = value.clone();
        let (status, error) = user_call(&app, ROOT_KEY, "POST", "/api/admin/users", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}: {error}");
        assert_eq!(error["code"], "VALIDATION_ERROR");
    }
    let alice =
        create_console_user(&app, ROOT_KEY, console_user_request("alice", "operator")).await;
    let uri = format!("/api/admin/users/{}", alice["id"]);
    for (field, value) in &wrong {
        let mut patch = json!({"permissions": ["workers:read"]});
        patch[*field] = value.clone();
        let (status, error) = user_call(&app, ROOT_KEY, "PATCH", &uri, patch).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}: {error}");
        assert_eq!(error["code"], "VALIDATION_ERROR");
    }
    let (_, users) = user_call(&app, ROOT_KEY, "GET", "/api/admin/users", Value::Null).await;
    let stored = users["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["username"] == "alice")
        .unwrap();
    assert_eq!(stored, &alice, "a refused edit changed the user");
}

#[tokio::test]
async fn console_admin_denies_protected_targets_literal_scope_and_grant_escalation() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let mut request = console_user_request("manager", "admin");
    request["permissions"] = json!(["workers:read"]);
    request["namespaces"] = json!(["@acme"]);
    request["workers"] = json!(["p-abc*"]);
    let (manager_id, manager) = console_manager(&app, "manager", request.clone()).await;
    let mut operator = request.clone();
    operator["username"] = json!("covered");
    operator["role"] = json!("operator");
    let covered = create_console_user(&app, &manager, operator.clone()).await;
    let mut protected = vec![manager_id];
    let (_, users) = user_call(&app, &manager, "GET", "/api/admin/users", Value::Null).await;
    protected.push(
        users["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["isRoot"] == true)
            .unwrap()["id"]
            .as_i64()
            .unwrap(),
    );
    let other =
        create_console_user(&app, ROOT_KEY, console_user_request("other-admin", "admin")).await;
    protected.push(other["id"].as_i64().unwrap());
    for (name, field, value) in [
        ("permission", "permissions", json!(["workers:install"])),
        ("namespace", "namespaces", json!(["@other"])),
        ("worker", "workers", json!(["p-abc-api"])),
    ] {
        let mut beyond = operator.clone();
        beyond["username"] = json!(name);
        beyond[field] = value.clone();
        let target = create_console_user(&app, ROOT_KEY, beyond.clone()).await;
        protected.push(target["id"].as_i64().unwrap());
        beyond["username"] = json!(format!("new-{name}"));
        let (status, error) = user_call(&app, &manager, "POST", "/api/admin/users", beyond).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {error}");
        assert_eq!(error, json!({"code":"FORBIDDEN","message":"forbidden"}));
        let patch = json!({field: value});
        let (status, error) = user_call(
            &app,
            &manager,
            "PATCH",
            &format!("/api/admin/users/{}", covered["id"]),
            patch,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {error}");
        assert_eq!(error["code"], "FORBIDDEN");
    }
    for id in &protected {
        let uri = format!("/api/admin/users/{id}");
        for (method, path, body) in [
            ("PATCH", uri.clone(), json!({"disabled":true})),
            (
                "PATCH",
                uri.clone(),
                json!({"disabled":false,"permissions":["workers:read"],"namespaces":["@acme"],"workers":["p-abc*"]}),
            ),
            (
                "POST",
                format!("{uri}/reset-password"),
                json!({"password":OP_PASSWORD_2}),
            ),
            ("DELETE", uri.clone(), Value::Null),
        ] {
            let (status, error) = user_call(&app, &manager, method, &path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {error}");
            assert_eq!(error["code"], "FORBIDDEN");
        }
    }
    let mut admin_request = request;
    admin_request["username"] = json!("forbidden-admin");
    assert_eq!(
        user_call(&app, &manager, "POST", "/api/admin/users", admin_request)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for role in [json!("operator"), json!("admin"), Value::Null] {
        let (status, error) = user_call(
            &app,
            &manager,
            "PATCH",
            &format!("/api/admin/users/{}", covered["id"]),
            json!({"role":role}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
        assert_eq!(error["code"], "FORBIDDEN");
    }
    let (_, users) = user_call(&app, &manager, "GET", "/api/admin/users", Value::Null).await;
    assert_eq!(
        users["users"].as_array().unwrap().len(),
        protected.len() + 1
    );
    for row in users["users"].as_array().unwrap() {
        assert_eq!(row["manageable"], row["id"] == covered["id"], "{row}");
        assert_eq!(row["disabled"], false);
    }
    let (_, roots) = user_call(&app, ROOT_KEY, "GET", "/api/admin/users", Value::Null).await;
    for row in roots["users"].as_array().unwrap() {
        assert_eq!(row["manageable"], row["isRoot"] == false, "{row}");
    }
}

#[tokio::test]
async fn console_session_visibility_and_revocable_flags_follow_current_owner_authority() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let (_, manager) =
        console_manager(&app, "manager", console_user_request("manager", "admin")).await;
    create_console_user(&app, ROOT_KEY, console_user_request("other-admin", "admin")).await;
    create_console_user(&app, &manager, console_user_request("target", "operator")).await;
    for name in ["root", "other-admin", "target", "manager"] {
        let password = if name == "root" { STRONG } else { OP_PASSWORD };
        assert_eq!(login(&app, IP_A, name, password).await.0, StatusCode::OK);
    }
    let (status, result) =
        user_call(&app, &manager, "GET", "/api/admin/sessions", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let sessions = result["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 5);
    for session in sessions {
        let name = session["username"].as_str().unwrap();
        let revocable = session["current"] == false && matches!(name, "target" | "manager");
        assert_eq!(session["revocable"], revocable, "{session}");
        let (status, payload) = user_call(
            &app,
            &manager,
            "DELETE",
            &format!("/api/admin/sessions/{}", session["id"].as_str().unwrap()),
            Value::Null,
        )
        .await;
        assert_eq!(
            status,
            if revocable {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{payload}"
        );
        if !revocable {
            assert_eq!(payload["code"], "FORBIDDEN");
        }
    }
}

#[tokio::test]
async fn root_assigns_admin_promotes_and_demotes_with_session_revocation() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let admin = create_console_user(&app, ROOT_KEY, console_user_request("admin", "admin")).await;
    assert_eq!(admin["role"], "admin");
    let operator =
        create_console_user(&app, ROOT_KEY, console_user_request("target", "operator")).await;
    let (_, login) = ready_login(&app, IP_A, "target", OP_PASSWORD).await;
    let token = login["token"].as_str().unwrap();
    let uri = format!("/api/admin/users/{}", operator["id"]);
    let (status, promoted) =
        user_call(&app, ROOT_KEY, "PATCH", &uri, json!({"role":"admin"})).await;
    assert_eq!(status, StatusCode::OK, "{promoted}");
    assert_eq!(promoted["user"]["role"], "admin");
    let (status, session) = user_call(&app, token, "GET", "/api/admin/session", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["principal"]["role"], "admin");
    assert_eq!(session["principal"]["isRoot"], false);
    assert_eq!(session["principal"]["keyPrefix"], "ses");
    let (status, demoted) =
        user_call(&app, ROOT_KEY, "PATCH", &uri, json!({"role":"operator"})).await;
    assert_eq!(status, StatusCode::OK, "{demoted}");
    assert_eq!(demoted["user"]["role"], "operator");
    assert_eq!(
        user_call(&app, token, "GET", "/api/admin/session", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn temporary_password_gates_all_admin_paths_and_allows_only_identity_logout_and_rotation() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let (status, _, _, text) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers/hello/invoke",
        vec![
            bearer("ses-worker-owned-credential"),
            (
                "x-edger-control-authorization",
                format!("Bearer {ROOT_KEY}"),
            ),
        ],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    create_console_user(&app, ROOT_KEY, console_user_request("target", "operator")).await;
    let (status, payload) = login(&app, IP_A, "target", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["mustChangePassword"], true);
    let token = payload["token"].as_str().unwrap();
    let (status, session) = user_call(&app, token, "GET", "/api/admin/session", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["mustChangePassword"], true);
    for uri in [
        "/api/admin/workers",
        "/api/admin/users",
        "/api/admin/observability/events",
        "/api/admin/workers/hello/invoke",
        "/api/admin/settings",
        "/api/admin/sessions",
    ] {
        let (status, error) = user_call(&app, token, "GET", uri, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {error}");
        assert_eq!(
            error,
            json!({"code":"PASSWORD_CHANGE_REQUIRED","message":"password change required"})
        );
    }
    let (status, _, error, _) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/workers/hello/invoke",
        vec![("x-edger-control-authorization", format!("Bearer {token}"))],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error["code"], "PASSWORD_CHANGE_REQUIRED");
    let (_, other) = login(&app, IP_A, "target", OP_PASSWORD).await;
    assert_eq!(
        user_call(
            &app,
            other["token"].as_str().unwrap(),
            "POST",
            "/api/admin/logout",
            Value::Null
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (status, error) = user_call(
        &app,
        token,
        "POST",
        "/api/admin/me/password",
        json!({"current":OP_PASSWORD,"new":OP_PASSWORD}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error,
        json!({"code":"VALIDATION_ERROR","message":"new password must differ from the current one"})
    );
    let (status, result) = user_call(
        &app,
        token,
        "POST",
        "/api/admin/me/password",
        json!({"current":OP_PASSWORD,"new":OP_PASSWORD_2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rotated = result["token"].as_str().unwrap();
    assert_ne!(rotated, token);
    assert_eq!(
        user_call(&app, token, "GET", "/api/admin/session", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, session) =
        user_call(&app, rotated, "GET", "/api/admin/session", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["mustChangePassword"], false);
    assert_eq!(
        user_call(&app, rotated, "GET", "/api/admin/workers", Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    let (_, payload) = login(&app, IP_A, "target", OP_PASSWORD_2).await;
    assert_eq!(payload["mustChangePassword"], false);
    assert_eq!(
        user_call(&app, ROOT_KEY, "GET", "/api/admin/session", Value::Null)
            .await
            .1["mustChangePassword"],
        false
    );
}

#[tokio::test]
async fn admin_api_key_with_every_permission_never_becomes_console_manager() {
    let app = build_pipeline(state_with_console(seeded_console()));
    let (status,key) = user_call(&app,ROOT_KEY,"POST","/api/admin/keys",json!({"name":"admin-key","role":"admin","permissions":edger_core::security::PERMISSION_CATALOG,"namespaces":["*"],"workers":["*"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    let token = key["rawKey"].as_str().unwrap();
    let (status, session) = user_call(&app, token, "GET", "/api/admin/session", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["principal"]["role"], "admin");
    assert_eq!(session["mustChangePassword"], false);
    for uri in ["/api/admin/users", "/api/admin/sessions"] {
        let (status, error) = user_call(&app, token, "GET", uri, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error["code"], "FORBIDDEN");
        assert_eq!(
            user_call(&app, ROOT_KEY, "GET", uri, Value::Null).await.0,
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn console_admin_keeps_root_only_routes_release_checks_and_internal_bypass_closed() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let version = root.path().join("guarded").join("1.0.0");
    std::fs::create_dir_all(&version).unwrap();
    let manifest = "name: guarded\nversion: '1.0.0'\nentrypoint: index.ts\nkind: fetch\n";
    std::fs::write(version.join("manifest.yaml"), manifest).unwrap();
    std::fs::write(
        version.join("index.ts"),
        "Deno.serve(() => new Response('ok'));",
    )
    .unwrap();
    let mut state = state_with_console(seeded_console());
    state.index = ManifestIndex::new();
    state
        .index
        .insert(
            version.clone(),
            WorkerManifest {
                name: "guarded".into(),
                version: Some("1.0.0".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let app = build_pipeline(state);
    let (_, manager) =
        console_manager(&app, "manager", console_user_request("manager", "admin")).await;
    for (method, uri, body) in [
        ("GET", "/api/admin/settings", Value::Null),
        ("GET", "/api/admin/catalog", Value::Null),
        (
            "PUT",
            "/api/admin/routing-policy?name=guarded",
            json!({"tenants":["acme"]}),
        ),
        (
            "DELETE",
            "/api/admin/routing-policy?name=guarded",
            Value::Null,
        ),
        ("GET", "/api/admin/state/export", Value::Null),
    ] {
        let (status, error) = user_call(&app, &manager, method, uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {error}");
        assert_eq!(error["code"], "FORBIDDEN");
    }
    let (status, _, error, _) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        vec![bearer(&manager), ("x-edger-internal", "true".into())],
        json_body(&console_user_request("internal-target", "operator")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error["code"], "FORBIDDEN");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in [
        ("manifest.yaml", format!("{manifest}release: 'false'\n")),
        (
            "index.ts",
            "Deno.serve(() => new Response('edited'));".into(),
        ),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    for uri in [
        "/api/admin/workers/install",
        "/api/admin/workers/guarded/files?version=1.0.0",
    ] {
        let (status, _, error, text) = send(
            &app,
            IP_A,
            "POST",
            uri,
            vec![bearer(&manager), ("content-type", "application/zip".into())],
            bytes.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {text}");
        assert_eq!(error["code"], "RELEASE_REQUIRES_ROOT");
        assert_eq!(
            std::fs::read_to_string(version.join("manifest.yaml")).unwrap(),
            manifest
        );
        assert_eq!(
            std::fs::read_to_string(version.join("index.ts")).unwrap(),
            "Deno.serve(() => new Response('ok'));"
        );
    }
}

/// Espelho do `parseAdminUser` do cPanel: o registro precisa ser INTEIRO —
/// qualquer campo ausente/fora do tipo falha a UI. Sem senha/hash nunca.
fn assert_admin_user_shape(value: &Value) {
    assert!(value.is_object(), "registro malformado: {value}");
    assert!(
        value.get("id").and_then(Value::as_i64).is_some(),
        "id: {value}"
    );
    assert!(
        value.get("username").and_then(Value::as_str).is_some(),
        "username: {value}"
    );
    assert!(
        value.get("role").and_then(Value::as_str).is_some(),
        "role: {value}"
    );
    assert!(
        value.get("isRoot").and_then(Value::as_bool).is_some(),
        "isRoot: {value}"
    );
    assert!(
        value.get("disabled").and_then(Value::as_bool).is_some(),
        "disabled: {value}"
    );
    assert!(
        value.get("createdAt").and_then(Value::as_i64).is_some(),
        "createdAt (epoch segundos): {value}"
    );
    for field in ["permissions", "namespaces", "workers"] {
        let array = value
            .get(field)
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("{field} ausente: {value}"));
        assert!(
            array.iter().all(Value::is_string),
            "{field} com entrada não-string: {value}"
        );
    }
    // Segredos nunca vazam no registro.
    assert!(value.get("password").is_none(), "senha vazou: {value}");
    assert!(value.get("passwordHash").is_none(), "hash vazou: {value}");
    assert!(value.get("hash").is_none(), "hash vazou: {value}");
}

#[tokio::test]
async fn user_lifecycle_over_http_with_exact_cpanel_shape() {
    let _plane_lock = MUTATION_PLANE_LOCK.lock().await;
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service.clone()));

    // LISTA: root aparece (a UI marca a linha como imutável) com shape
    // exato, sem segredos.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        json.get("users").and_then(Value::as_array).is_some(),
        "{json}"
    );
    let users = json["users"].as_array().unwrap();
    assert_eq!(users.len(), 1);
    assert_admin_user_shape(&users[0]);
    assert_eq!(users[0]["username"], "root");
    assert_eq!(users[0]["isRoot"], true);
    assert_eq!(users[0]["role"], "admin");
    assert_eq!(users[0]["disabled"], false);

    // CRIAÇÃO via SESSÃO root (a sessão também administra): shape exato do
    // `{user:{...}}`, 201, senha nunca no corpo.
    let (status, json) = login(&app, IP_A, "root", STRONG).await;
    assert_eq!(status, StatusCode::OK, "root session login");
    let root_session = json["token"].as_str().unwrap().to_string();
    assert!(root_session.starts_with(SESSION_PREFIX));
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&root_session)))
            .collect(),
        json_body(&json!({
            "username": "alice",
            "password": OP_PASSWORD,
            "permissions": ["workers:read", "keys:manage"],
            "namespaces": ["*"],
            "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_admin_user_shape(&json["user"]);
    assert_eq!(json["user"]["username"], "alice");
    assert_eq!(json["user"]["isRoot"], false);
    assert_eq!(json["user"]["role"], "operator");
    assert_eq!(json["user"]["disabled"], false);
    assert_eq!(
        json["user"]["permissions"],
        json!(["workers:read", "keys:manage"])
    );
    let alice_id = json["user"]["id"].as_i64().unwrap();
    // A senha digitada NUNCA aparece na resposta.
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!text.contains(OP_PASSWORD));

    // OPERADOR LOGA e usa as permissões gravadas — e só elas.
    let (status, json) = ready_login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let alice = json["token"].as_str().unwrap().to_string();
    let alice_headers = || {
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&alice)))
            .collect::<Vec<_>>()
    };
    // workers:read presente.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Sem root: catálogo negado.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/catalog",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // keys:manage presente: cria key.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/keys",
        alice_headers(),
        json_body(&json!({ "name": "k1", "permissions": ["workers:read"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // OPERADOR NÃO GERENCIA USUÁRIOS (nem a si mesmo): 403 em tudo e banco
    // intacto.
    let (status, _h, _json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        alice_headers(),
        json_body(&json!({
            "username": "bob", "password": OP_PASSWORD_2,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    for (method, uri, body) in [
        (
            "PATCH",
            &format!("/api/admin/users/{alice_id}"),
            json!({ "disabled": true }),
        ),
        (
            "DELETE",
            &format!("/api/admin/users/{alice_id}"),
            Value::Null,
        ),
        (
            "POST",
            &format!("/api/admin/users/{alice_id}/reset-password"),
            json!({ "password": OP_PASSWORD_2 }),
        ),
    ] {
        let (status, _h, _j, text) = send(
            &app,
            IP_A,
            method,
            uri,
            alice_headers(),
            if body.is_null() {
                vec![]
            } else {
                json_body(&body)
            },
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {text}");
    }
    // Banco intacto: a operadora segue viva, logando e com as permissões.
    let (status, json) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{json}");

    // `egk_` com keys:manage NÃO vira root: 403 em todas as rotas de users.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/keys",
        root_headers(),
        json_body(&json!({ "name": "ci", "permissions": ["keys:manage", "workers:read"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let egk = json["rawKey"].as_str().unwrap().to_string();
    let egk_headers = || {
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&egk)))
            .collect::<Vec<_>>()
    };
    let (status, _h, json, text) =
        send(&app, IP_A, "GET", "/api/admin/users", egk_headers(), vec![]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(json["code"], "FORBIDDEN");
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        egk_headers(),
        json_body(&json!({
            "username": "bob", "password": OP_PASSWORD_2,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // SEM credencial: 401 (gate fechado — root sintético não existe).
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        host_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["code"], "UNAUTHORIZED");

    // DESATIVAÇÃO: a sessão viva morre NA HORA (estado atual, sem cache) e o
    // login com senha certa também é negado; reativação devolve tudo.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "disabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_admin_user_shape(&json["user"]);
    assert_eq!(json["user"]["disabled"], true);
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "sessão desativada não pode mais entrar"
    );
    let (status, json) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "disabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "reativada");

    // REDUÇÃO DE ESCOPO IMEDIATA: a mesma sessão perde `keys:manage` na hora
    // (e a revogação por redução também — sessão nova reflete o escopo).
    let (status, json) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let alice = json["token"].as_str().unwrap().to_string();
    let alice_headers = || {
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&alice)))
            .collect::<Vec<_>>()
    };
    let (status, _h, _json, text) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "permissions": ["workers:read"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // A redução revogou a sessão (privilégio antigo não segue em cache).
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Sessão nova carrega apenas o escopo reduzido.
    let (status, json) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let alice = json["token"].as_str().unwrap().to_string();
    let alice_headers = || {
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&alice)))
            .collect::<Vec<_>>()
    };
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/keys",
        alice_headers(),
        json_body(&json!({ "name": "k2", "permissions": ["workers:read"] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    // Devolve a permissão (expansão não revoga).
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "permissions": ["workers:read", "keys:manage"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/keys",
        alice_headers(),
        json_body(&json!({ "name": "k3", "permissions": ["workers:read"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // RESET DE SENHA: sessão morre na mesma transação; senha antiga 401;
    // nova entra.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "POST",
        &format!("/api/admin/users/{alice_id}/reset-password"),
        root_headers(),
        json_body(&json!({ "password": OP_PASSWORD_2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_admin_user_shape(&json["user"]);
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        alice_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "reset revogou a sessão");
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD_2).await;
    assert_eq!(status, StatusCode::OK);

    // EXCLUSÃO: usuário e sessões saem; login 401; lista sem ela.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "DELETE",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(json["deleted"], true);
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD_2).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json["users"]
        .as_array()
        .unwrap()
        .iter()
        .all(|user| user["username"] == "root"));

    // Id inexistente: 404 honesto (não 500, não 403).
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "PATCH",
        "/api/admin/users/99999",
        root_headers(),
        json_body(&json!({ "disabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["code"], "NOT_FOUND");
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "DELETE",
        "/api/admin/users/99999",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// EDG-221: shape of a generated temporary password: three groups of five
/// alphanumeric characters joined by `-` (the `-` is the policy symbol). The
/// full alphabet is checked in the unit tests of `console_auth`.
fn assert_generated_password_shape(password: &str) {
    assert_eq!(password.len(), 17, "{password}");
    let groups: Vec<&str> = password.split('-').collect();
    assert_eq!(groups.len(), 3, "{password}");
    assert!(groups.iter().all(|g| g.len() == 5), "{password}");
    assert!(
        password
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "{password}"
    );
    assert!(password.chars().any(char::is_alphabetic), "{password}");
    assert!(password.chars().any(|c| c.is_ascii_digit()), "{password}");
}

fn no_store(headers: &HeaderMap) -> bool {
    headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()) == Some("no-store")
}

/// EDG-221: `password` absent on creation or reset => EdgeR generates one and
/// returns it ONCE next to `user`, the answer is `no-store`, and the value
/// returned is exactly the one that signs in. A body that does say the
/// password (`string`, `null`, `""`) keeps the old contract.
#[tokio::test]
async fn generated_temporary_password_is_returned_once_on_both_routes_with_no_store() {
    let _plane_lock = MUTATION_PLANE_LOCK.lock().await;
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));

    // Explicit password: the answer stays `{user}` (no generated field), but
    // it is still `no-store`: the request carried a credential.
    let (status, headers, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({"username":"alice","password":OP_PASSWORD,
            "permissions":["workers:read"],"namespaces":["*"],"workers":["*"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert!(no_store(&headers));
    assert!(json.get("temporaryPassword").is_none(), "{json}");
    assert_admin_user_shape(&json["user"]);
    let (status, _) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "the chosen password signs in");

    // Password absent: `{user, temporaryPassword}`, the value once.
    let (status, headers, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({"username":"bob",
            "permissions":["workers:read"],"namespaces":["*"],"workers":["*"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert!(no_store(&headers));
    let generated = json["temporaryPassword"].as_str().expect("generated");
    assert_generated_password_shape(generated);
    assert_admin_user_shape(&json["user"]);
    assert_eq!(json["user"]["mustChangePassword"], true);
    // The value shown is the value that signs in (the store holds its hash,
    // not a different one), and the mandatory first change is pending.
    let (status, payload) = login(&app, IP_A, "bob", generated).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["mustChangePassword"], true);
    let bob_token = payload["token"].as_str().unwrap().to_string();
    let (status, _) = login(&app, IP_A, "bob", OP_PASSWORD).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the stored hash is not another password"
    );

    // Reset with a truly EMPTY body: same generation (the body says nothing
    // about the password), a NEW value, and the old session revoked like any
    // other reset.
    let bob_id = json["user"]["id"].as_i64().unwrap();
    let reset_uri = format!("/api/admin/users/{bob_id}/reset-password");
    let (status, headers, reset, text) =
        send(&app, IP_A, "POST", &reset_uri, root_headers(), vec![]).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(no_store(&headers));
    let second = reset["temporaryPassword"].as_str().expect("generated");
    assert_generated_password_shape(second);
    assert_ne!(second, generated, "a reset generates a new password");
    assert_eq!(reset["user"]["mustChangePassword"], true);
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/session",
        vec![bearer(&bob_token)],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "old session revoked");
    let (status, _) = login(&app, IP_A, "bob", second).await;
    assert_eq!(status, StatusCode::OK);

    // Reset with `{}`: the empty object says the same as the empty body.
    let (status, headers, reset, text) = send(
        &app,
        IP_A,
        "POST",
        &reset_uri,
        root_headers(),
        json_body(&json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(no_store(&headers));
    assert_generated_password_shape(
        reset["temporaryPassword"]
            .as_str()
            .expect("generated from empty object"),
    );

    // Reset with an explicit password: no generated field, password applied.
    let (status, headers, reset, text) = send(
        &app,
        IP_A,
        "POST",
        &reset_uri,
        root_headers(),
        json_body(&json!({"password": OP_PASSWORD_2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(no_store(&headers));
    assert!(reset.get("temporaryPassword").is_none(), "{reset}");
    let (status, _) = login(&app, IP_A, "bob", OP_PASSWORD_2).await;
    assert_eq!(status, StatusCode::OK);
}

/// EDG-221: what is NOT "absent" (`null`, `""`, unknown field) stays a body
/// refusal, and every refusal — including the ones before any generation —
/// answers `no-store` without a `temporaryPassword`.
#[tokio::test]
async fn generated_password_refusals_answer_no_store_without_a_password() {
    let _plane_lock = MUTATION_PLANE_LOCK.lock().await;
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let root_id = json["users"][0]["id"].as_i64().unwrap();

    let create_body = || {
        json!({"username":"carol","permissions":["workers:read"],
            "namespaces":["*"],"workers":["*"]})
    };
    // The reset rejections need a target that CAN be reset: root answers
    // 403 USER_IMMUTABLE before the body is judged (proved at the end).
    let (status, _h, created, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({"username":"dave","password":OP_PASSWORD,
            "permissions":["workers:read"],"namespaces":["*"],"workers":["*"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the reset target exists");
    let dave_id = created["user"]["id"].as_i64().unwrap();
    for (uri, base) in [
        ("/api/admin/users".to_string(), create_body()),
        (
            format!("/api/admin/users/{dave_id}/reset-password"),
            json!({}),
        ),
    ] {
        for (field, extra) in [
            ("null", json!({"password": Value::Null})),
            ("empty string", json!({"password": ""})),
            ("weak", json!({"password": "short1"})),
            ("wrong type", json!({"password": 42})),
            ("unknown field", json!({"nope": 1})),
        ] {
            let mut hostile = base.clone();
            hostile
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let (status, headers, json, text) = send(
                &app,
                IP_A,
                "POST",
                &uri,
                root_headers(),
                json_body(&hostile),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {text}");
            assert_eq!(json["code"], "VALIDATION_ERROR", "{field}: {json}");
            assert!(json.get("temporaryPassword").is_none(), "{field}");
            assert!(no_store(&headers), "{field}");
        }
        // Spaces are not an empty body, and a body that is too big is refused
        // before the handler.
        for (raw, refusal) in [
            (vec![b' '; 10], StatusCode::BAD_REQUEST),
            (vec![b' '; 64 * 1024], StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let (status, headers, _j, text) =
                send(&app, IP_A, "POST", &uri, root_headers(), raw).await;
            assert_eq!(status, refusal, "{text}");
            assert!(no_store(&headers), "{uri} {status}");
        }
    }
    let (_status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert!(
        json["users"]
            .as_array()
            .unwrap()
            .iter()
            .all(|user| user["username"] != "carol"),
        "{json}"
    );

    // Refusal before any generation: the root has no password to reset —
    // the answer is `no-store` and carries no value.
    let (status, headers, json, text) = send(
        &app,
        IP_A,
        "POST",
        &format!("/api/admin/users/{root_id}/reset-password"),
        root_headers(),
        json_body(&json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(json["code"], "USER_IMMUTABLE");
    assert!(json.get("temporaryPassword").is_none(), "{json}");
    assert!(no_store(&headers));

    // A plain creation with no password over HTTP: generated, once.
    let (status, headers, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&create_body()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert!(no_store(&headers));
    assert_generated_password_shape(
        json["temporaryPassword"]
            .as_str()
            .expect("generated on create"),
    );

    // A plain operator may not ask for a password to be generated either.
    let carol_generated = json["temporaryPassword"].as_str().unwrap().to_string();
    let (status, payload) = ready_login(&app, IP_A, "carol", &carol_generated).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    let carol_token = payload["token"].as_str().unwrap().to_string();
    for (method, uri) in [
        ("POST", "/api/admin/users".to_string()),
        ("POST", format!("/api/admin/users/{root_id}/reset-password")),
    ] {
        let (status, headers, json, _t) = send(
            &app,
            IP_A,
            method,
            &uri,
            vec![bearer(&carol_token)],
            json_body(&json!({"username":"dave","permissions":[],
                "namespaces":["*"],"workers":["*"]})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert!(json.get("temporaryPassword").is_none(), "{json}");
        assert!(no_store(&headers));
    }
}

#[tokio::test]
async fn root_user_is_immutable_and_reserved_over_http() {
    let _plane_lock = MUTATION_PLANE_LOCK.lock().await;
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let root_id = json["users"][0]["id"].as_i64().unwrap();

    // Mutações no root: 403 (imutável), banco intacto.
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{root_id}"),
        root_headers(),
        json_body(&json!({ "disabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(json["code"], "USER_IMMUTABLE");
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        &format!("/api/admin/users/{root_id}/reset-password"),
        root_headers(),
        json_body(&json!({ "password": STRONG_2 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json["code"], "USER_IMMUTABLE");
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "DELETE",
        &format!("/api/admin/users/{root_id}"),
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Root segue intacto e autenticando (a senha NÃO foi resetada).
    let (status, _j) = login(&app, IP_A, "root", STRONG_2).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _j) = login(&app, IP_A, "root", STRONG).await;
    assert_eq!(status, StatusCode::OK);

    // Criação com username reservado: 400 (case-insensitive).
    for username in ["root", "ROOT", "RoOt"] {
        let (status, _h, json, text) = send(
            &app,
            IP_A,
            "POST",
            "/api/admin/users",
            root_headers(),
            json_body(&json!({
                "username": username, "password": STRONG_2,
                "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{username}: {text}");
        assert_eq!(json["code"], "VALIDATION_ERROR");
    }
}

#[tokio::test]
async fn user_creation_validation_rejects_hostile_inputs_over_http() {
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));

    // Usernames hostis: 400, banco intacto.
    for username in [
        "a",              // 1 char
        &"a".repeat(33),  // 33 chars
        "Alice",          // maiúscula (charset só minúscula)
        "al ice",         // espaço
        "ali\u{00e7}ice", // Unicode fora do charset
        "al\x1bice",      // caractere de controle
        ".lead",          // pontuação inicial
        "-lead",          // pontuação inicial
    ] {
        let (status, _h, json, text) = send(
            &app,
            IP_A,
            "POST",
            "/api/admin/users",
            root_headers(),
            json_body(&json!({
                "username": username, "password": OP_PASSWORD,
                "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{username}: {text}");
        assert_eq!(json["code"], "VALIDATION_ERROR", "{username}: {text}");
    }

    // Senha fraca: 400 (antes de qualquer hash).
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": "weak",
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["code"], "VALIDATION_ERROR");

    // Permissão desconhecida e `*` indevido: 400.
    for permissions in [
        json!(["bogus:perm"]),
        json!(["*"]),
        json!(["workers:read", "*"]),
    ] {
        let (status, _h, json, text) = send(
            &app,
            IP_A,
            "POST",
            "/api/admin/users",
            root_headers(),
            json_body(&json!({
                "username": "alice", "password": OP_PASSWORD,
                "permissions": permissions, "namespaces": ["*"], "workers": ["*"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{permissions}: {text}");
        assert_eq!(json["code"], "VALIDATION_ERROR", "{permissions}");
    }

    // Escopos vazios / entradas vazias / listas ausentes: 400.
    for body in [
        json!({ "username": "alice", "password": OP_PASSWORD, "permissions": [], "namespaces": ["*"], "workers": ["*"] }),
        json!({ "username": "alice", "password": OP_PASSWORD, "permissions": ["workers:read"], "namespaces": [], "workers": ["*"] }),
        json!({ "username": "alice", "password": OP_PASSWORD, "permissions": ["workers:read"], "namespaces": ["*"], "workers": [] }),
        json!({ "username": "alice", "password": OP_PASSWORD, "permissions": ["workers:read"], "namespaces": [""], "workers": ["*"] }),
        json!({ "username": "alice", "password": OP_PASSWORD, "namespaces": ["*"], "workers": ["*"] }),
    ] {
        let (status, _h, json, text) = send(
            &app,
            IP_A,
            "POST",
            "/api/admin/users",
            root_headers(),
            json_body(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {text}");
        assert_eq!(json["code"], "VALIDATION_ERROR", "{body}");
    }

    // Campo desconhecido: 400 (deny_unknown_fields).
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": OP_PASSWORD,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"],
            "unexpected": "admin"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Banco intacto depois de tudo: só o root na lista.
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["users"].as_array().unwrap().len(), 1);

    // Duplicado: cria uma vez (201), depois 409.
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": OP_PASSWORD,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": OP_PASSWORD,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["code"], "USERNAME_TAKEN");

    // Corpo acima do limite (4 KiB): rejeitado (413/400), sem 500.
    let huge = json!({
        "username": "alice",
        "password": OP_PASSWORD,
        "permissions": ["workers:read"],
        "namespaces": ["a".repeat(2048)],
        "workers": ["b".repeat(2048)]
    });
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&huge),
    )
    .await;
    assert!(
        matches!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE | StatusCode::BAD_REQUEST
        ),
        "corpo acima do 4 KiB deve ser rejeitado, veio {status}"
    );
}

#[tokio::test]
async fn operator_session_can_change_own_password_without_root_name() {
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));
    // Operadora com senha própria.
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": OP_PASSWORD,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, json) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let alice = json["token"].as_str().unwrap().to_string();

    // me/password funciona para QUALQUER usuário de sessão (não só root).
    let (status, headers, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/me/password",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&alice)))
            .collect(),
        json_body(&json!({ "current": OP_PASSWORD, "new": OP_PASSWORD_2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let fresh = json["token"].as_str().expect("novo token").to_string();
    assert!(fresh.starts_with(SESSION_PREFIX));
    assert_ne!(fresh, alice);
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // Sessão antiga morre; a nova vive; senha antiga 401, nova 200.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&alice)))
            .collect(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&fresh)))
            .collect(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD_2).await;
    assert_eq!(status, StatusCode::OK);

    // O root segue intacto (a troca não tocou nele).
    let (status, _j) = login(&app, IP_A, "root", STRONG).await;
    assert_eq!(status, StatusCode::OK);

    // Senha atual errada: 401 genérica; nova fraca: 400.
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/me/password",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&fresh)))
            .collect(),
        json_body(&json!({ "current": "Wrong!Pass1", "new": STRONG_2 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["code"], "UNAUTHORIZED");
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/me/password",
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&fresh)))
            .collect(),
        json_body(&json!({ "current": OP_PASSWORD_2, "new": "weak" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["code"], "VALIDATION_ERROR");

    // Credencial não-sessão (root key / egk_): 403.
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/me/password",
        root_headers(),
        json_body(&json!({ "current": STRONG, "new": STRONG_2 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json["code"], "FORBIDDEN");
}

#[tokio::test]
async fn login_errors_remain_generic_and_db_stays_intact() {
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));
    // Cria a operadora.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "alice", "password": OP_PASSWORD,
            "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // As três classes de falha (usuário inexistente, senha errada, usuário
    // desativado) devolvem corpo IDÊNTICO — nada revela o motivo.
    let (status, json_unknown) = login(&app, IP_A, "ghost", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, json_wrong) = login(&app, IP_A, "alice", "Wrong!Pass1").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/users",
        root_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let alice_id = json["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|user| user["username"] == "alice")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "disabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, json_disabled) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json_unknown, json_wrong, "corpos devem ser idênticos");
    assert_eq!(json_wrong, json_disabled, "corpos devem ser idênticos");
    assert_eq!(json_wrong["code"], "UNAUTHORIZED");

    // Banco intacto: nada mudou de fato além da desativação explícita — a
    // senha continua a mesma e reativar devolve o acesso.
    let (status, _h, _j, _t) = send(
        &app,
        IP_A,
        "PATCH",
        &format!("/api/admin/users/{alice_id}"),
        root_headers(),
        json_body(&json!({ "disabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _j) = login(&app, IP_A, "alice", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let _ = alice_id;
}

#[tokio::test]
async fn scoped_operator_cannot_touch_out_of_scope_workers_over_http() {
    let _plane_lock = MUTATION_PLANE_LOCK.lock().await;
    let service = seeded_console();
    let app = build_pipeline(state_with_console(service));
    // Carol: pode TOGGLE workers, mas o escopo de workers é ["missing"].
    let (status, _h, _j, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/users",
        root_headers(),
        json_body(&json!({
            "username": "carol", "password": OP_PASSWORD,
            "permissions": ["workers:read", "workers:toggle"],
            "namespaces": ["*"],
            "workers": ["missing"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, json) = ready_login(&app, IP_A, "carol", OP_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let carol = json["token"].as_str().unwrap().to_string();
    let carol_headers = || {
        host_headers()
            .into_iter()
            .chain(std::iter::once(bearer(&carol)))
            .collect::<Vec<_>>()
    };
    // O worker `hello` NÃO está no escopo dela: invisível (404, não 200).
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/workers/hello/disable",
        carol_headers(),
        vec![],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "escopo de worker oculta o recurso"
    );
    assert_eq!(json["code"], "NOT_FOUND");
    // A listagem só traz o que o escopo permite.
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/workers",
        carol_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|worker| worker["name"] != "hello"));
    // O principal da sessão carrega exatamente o que foi gravado.
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "GET",
        "/api/admin/session",
        carol_headers(),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["principal"]["isRoot"], false);
    assert_eq!(json["principal"]["name"], "carol");
    assert_eq!(json["principal"]["workers"], json!(["missing"]));
    assert_eq!(
        json["principal"]["permissions"],
        json!(["workers:read", "workers:toggle"])
    );
}

// --------------------------------------------------------------------------
// Offload limitado dos cálculos Argon2 (P2 da revisão da fatia root):
// login lento NUNCA roda na thread do runtime e o limite compartilhado de
// slots garante que excesso de tentativas NÃO abre fila ilimitada de hashes
// de ~19 MiB. Falha do limite/tarefa nega (503), nunca autentica.
// --------------------------------------------------------------------------

#[tokio::test]
async fn hash_slot_limit_denies_when_saturated_and_releases_on_drop() {
    // Limite mínimo (2 slots) e timeout curto para o teste ser rápido.
    let service = Arc::new(
        ConsoleAuthService::in_memory()
            .unwrap()
            .with_hash_concurrency(2)
            .with_hash_acquire_timeout(Duration::from_millis(300)),
    );
    service.seed_root_if_empty(Some(STRONG)).unwrap();
    let app = build_pipeline(state_with_console(service.clone()));

    // Segura os DOIS slots: nenhum cálculo de senha pode começar.
    let slots = service.hash_slots().clone();
    let p1 = slots.clone().acquire_owned().await.unwrap();
    let p2 = slots.clone().acquire_owned().await.unwrap();

    // Login sob saturação: 503 CONSOLE_BUSY após o timeout (NUNCA autentica,
    // NUNCA 200 e NUNCA 401 — o cálculo simplesmente não andou).
    let started = Instant::now();
    let (status, _h, json, text) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/login",
        host_headers(),
        json_body(&json!({ "username": "root", "password": STRONG })),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(json["code"], "CONSOLE_BUSY");
    assert!(
        elapsed >= Duration::from_millis(250),
        "esperou o timeout: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "não pode travar: {elapsed:?}"
    );
    // Retry-After presente (sinal honesto de "tente de novo").
    let retry_after = _h
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("Retry-After em segundos");
    assert!(retry_after >= 1);

    // Excesso de tentativas NÃO inicia hashes sem limite: 8 logins
    // concorrentes sob saturação — TODOS 503 (nenhum entra em fila).
    let mut handles = (0..8u8)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move {
                let (status, _h, _j, _t) = send(
                    &app,
                    IP_B,
                    "POST",
                    "/api/admin/login",
                    host_headers(),
                    json_body(&json!({ "username": "root", "password": STRONG })),
                )
                .await;
                status
            })
        })
        .collect::<Vec<_>>();
    let mut statuses = Vec::new();
    for handle in handles.drain(..) {
        statuses.push(handle.await.unwrap());
    }
    assert!(
        statuses
            .iter()
            .all(|status| *status == StatusCode::SERVICE_UNAVAILABLE),
        "nenhum login sob saturação pode autenticar: {statuses:?}"
    );

    // Rotas leves seguem respondendo durante a saturação (o runtime não
    // bloqueia — os hashes rodam na pool de blocking).
    let (status, _h, _j, _t) = send(&app, IP_A, "GET", "/livez", host_headers(), vec![]).await;
    assert_eq!(status, StatusCode::OK);

    // Solta os slots: o MESMO login então autentica (o limite é transitório,
    // não uma negação permanente).
    drop(p1);
    drop(p2);
    let (status, _h, json, _t) = send(
        &app,
        IP_A,
        "POST",
        "/api/admin/login",
        host_headers(),
        json_body(&json!({ "username": "root", "password": STRONG })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json["token"].as_str().is_some());
}

/// The clock is the one of `tokio` and stands still while a hash is calculated, so
/// on a slow machine no login runs out of the 5 s that it waits for its turn.
#[tokio::test(start_paused = true)]
async fn slow_logins_do_not_block_light_routes_and_serialize_under_limit() {
    // 2 slots de hash: os logins (Argon2 real, centenas de ms cada) se
    // serializam na pool de blocking — e o runtime continua servindo
    // `/livez` nesse intervalo.
    let service = Arc::new(
        ConsoleAuthService::in_memory()
            .unwrap()
            .with_hash_concurrency(2)
            .with_hash_acquire_timeout(Duration::from_secs(5)),
    );
    service.seed_root_if_empty(Some(STRONG)).unwrap();
    let app = build_pipeline(state_with_console(service.clone()));

    // 6 logins errados CONCORRENTES: 3 rodadas com o limite de 2.
    let logins = (0..6u8)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { login(&app, IP_A, "root", "Wrong!Pass1").await.0 })
        })
        .collect::<Vec<_>>();
    // 3 consultas a `/livez`, cada uma com os 2 slots ocupados. A prova é a
    // ordem, sem margem de tempo: todas respondem antes do fim dos logins, o
    // que não acontece se um hash ocupar a thread do runtime.
    let running = || logins.iter().filter(|login| !login.is_finished()).count();
    for _ in 0..3 {
        while service.hash_slots().available_permits() > 0 {
            assert!(running() > 0, "os logins acabaram antes do `/livez`");
            tokio::task::yield_now().await;
        }
        let (status, _h, _j, _t) = send(&app, IP_B, "GET", "/livez", host_headers(), vec![]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(running() > 0, "`/livez` esperou por todos os logins");
    }

    // Todos os 6 negados pela senha errada: nenhum perdeu a vez (503).
    for login in logins {
        assert_eq!(login.await.unwrap(), StatusCode::UNAUTHORIZED);
    }
    // O pico de hashes simultâneos fica DENTRO do teto de 2 (sem limite, os 6
    // rodariam em paralelo). A ocupação exata dos 2 slots é provada no teste
    // unitário `two_hash_slots_are_held_deterministically_...` de
    // `console_auth.rs`.
    let peak = service.max_observed_hash_concurrency();
    assert!((1..=2).contains(&peak), "hashes simultâneos: {peak}");
}
