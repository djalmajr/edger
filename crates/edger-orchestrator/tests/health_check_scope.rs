//! EDG-62: the manual health check is a visit to the app, so it needs
//! `workers:invoke` and the caller's worker scope. Out-of-scope answers are
//! the same 404 as a worker that does not exist, with no visit to the app.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{CreateApiKeyRequest, WorkerHealthCheck, WorkerHealthCheckMode, WorkerManifest};
use edger_isolation::MockIsolate;
use edger_orchestrator::{
    build_pipeline, ApiKeyService, ConsoleAuthService, ControlAuth, ManifestIndex,
    OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const PASSWORD: &str = "Str0ng!Passw0rd";

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(MockIsolate::new())
    }
}

fn insert_health_check(index: &mut ManifestIndex, dir: &str, name: &str, version: &str) {
    index
        .insert(
            PathBuf::from(dir),
            WorkerManifest {
                name: name.into(),
                version: Some(version.into()),
                health_check: Some(WorkerHealthCheck {
                    path: "/health".into(),
                    method: Some("GET".into()),
                    mode: WorkerHealthCheckMode::Manual,
                    timeout: Some("1s".into()),
                }),
                ..Default::default()
            },
        )
        .unwrap();
}

fn index_with_health_checks() -> ManifestIndex {
    let mut index = ManifestIndex::new();
    insert_health_check(&mut index, "/workers/hello", "hello", "1.0.0");
    insert_health_check(&mut index, "/workers/hello@2.0.0", "hello", "2.0.0");
    insert_health_check(&mut index, "/workers/other", "other", "1.0.0");
    insert_health_check(&mut index, "/workers/@acme/app", "@acme/app", "1.0.0");
    index
}

fn state(auth: ControlAuth) -> OrchestratorState {
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index: index_with_health_checks(),
        auth,
    }
}

fn keyed_state() -> OrchestratorState {
    state(
        ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
    )
}

fn console_state() -> OrchestratorState {
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(PASSWORD)).unwrap();
    state(
        ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(console),
    )
}

fn create_key(
    state: &OrchestratorState,
    name: &str,
    permissions: &[&str],
    namespaces: &[&str],
    workers: &[&str],
    role: Option<&str>,
) -> String {
    state
        .auth
        .key_service()
        .expect("key service")
        .create(
            &edger_core::root_principal(),
            CreateApiKeyRequest {
                name: name.into(),
                permissions: permissions.iter().map(|value| value.to_string()).collect(),
                namespaces: namespaces.iter().map(|value| value.to_string()).collect(),
                workers: workers.iter().map(|value| value.to_string()).collect(),
                hosts: None,
                expires_at: None,
                rate_limit: None,
                role: role.map(str::to_string),
            },
        )
        .unwrap()
        .raw_key
}

async fn send(
    app: Router,
    method: &str,
    uri: &str,
    api_key: Option<&str>,
    body: Body,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(key) = api_key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let mut request = request.body(body).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(std::net::SocketAddr::from((
            std::net::Ipv4Addr::new(10, 0, 0, 1),
            54321,
        ))));
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn send_json(
    app: Router,
    method: &str,
    uri: &str,
    api_key: Option<&str>,
    value: &Value,
) -> (StatusCode, Value) {
    send(
        app,
        method,
        uri,
        api_key,
        Body::from(serde_json::to_vec(value).unwrap()),
    )
    .await
}

fn health_check_events(state: &OrchestratorState, worker: &str) -> usize {
    state
        .server
        .operational_events()
        .query(edger_orchestrator::observability::OperationalEventQuery {
            worker: Some(worker.into()),
            kind: Some("health_check".into()),
            ..Default::default()
        })
        .events
        .len()
}

fn has_worker_group(state: &OrchestratorState, name: &str, version: &str) -> bool {
    state
        .pool
        .get_metrics()
        .worker_groups
        .iter()
        .any(|group| group.name == name && group.version == version)
}

#[tokio::test]
async fn health_check_needs_workers_invoke_and_worker_scope() {
    let state = keyed_state();
    let app = build_pipeline(state.clone());
    let uri = "/api/admin/workers/hello/health-check?version=1.0.0";

    let invoke_hello = create_key(
        &state,
        "invoke-hello",
        &["workers:invoke"],
        &["*"],
        &["hello"],
        None,
    );
    let (status, body) = send(app.clone(), "POST", uri, Some(&invoke_hello), Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["healthy"], true);
    assert_eq!(health_check_events(&state, "hello"), 1);

    // `workers:read` alone is not enough, even with an admin role.
    for (name, role) in [("read-only", None), ("read-only-admin", Some("admin"))] {
        let key = create_key(&state, name, &["workers:read"], &["*"], &["*"], role);
        let (status, body) = send(app.clone(), "POST", uri, Some(&key), Body::empty()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
        assert_eq!(body["code"], "FORBIDDEN", "{name}: {body}");
    }
    assert_eq!(health_check_events(&state, "hello"), 1);

    // Permission without the worker in scope is a 404, not a visit.
    let other_only = create_key(
        &state,
        "other-only",
        &["workers:invoke"],
        &["*"],
        &["other"],
        None,
    );
    let (status, body) = send(app.clone(), "POST", uri, Some(&other_only), Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "NOT_FOUND", "{body}");
    assert_eq!(body["message"], "worker not found: hello@1.0.0", "{body}");
    let (status, body) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/missing/health-check?version=1.0.0",
        Some(&other_only),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "NOT_FOUND", "{body}");
    assert_eq!(body["message"], "worker not found: missing@1.0.0", "{body}");
    assert_eq!(health_check_events(&state, "hello"), 1);

    // A version that does not exist is the same 404, checked by version.
    let (status, body) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/hello/health-check?version=9.9.9",
        Some(&invoke_hello),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "NOT_FOUND", "{body}");
    assert_eq!(body["message"], "worker not found: hello@9.9.9", "{body}");
    assert_eq!(health_check_events(&state, "hello"), 1);

    // Missing version keeps the validation answer.
    let (status, body) = send(
        app.clone(),
        "POST",
        "/api/admin/workers/hello/health-check",
        Some(&invoke_hello),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "VALIDATION_ERROR", "{body}");

    // Root keeps working.
    let (status, body) = send(app, "POST", uri, Some(ROOT_KEY), Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["healthy"], true);
}

#[tokio::test]
async fn health_check_namespace_out_of_scope_is_404_without_a_visit() {
    let state = keyed_state();
    let app = build_pipeline(state.clone());
    let uri = "/api/admin/workers/@acme%2Fapp/health-check?version=1.0.0";

    let wrong_namespace = create_key(
        &state,
        "wrong-namespace",
        &["workers:invoke"],
        &["@other"],
        &["*"],
        None,
    );
    let (status, body) = send(
        app.clone(),
        "POST",
        uri,
        Some(&wrong_namespace),
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "NOT_FOUND", "{body}");

    let wrong_worker = create_key(
        &state,
        "wrong-worker",
        &["workers:invoke"],
        &["*"],
        &["other"],
        None,
    );
    let (status, body) = send(app.clone(), "POST", uri, Some(&wrong_worker), Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "NOT_FOUND", "{body}");
    assert_eq!(health_check_events(&state, "@acme/app"), 0);
    assert!(!has_worker_group(&state, "@acme/app", "1.0.0"));

    let in_scope = create_key(
        &state,
        "acme",
        &["workers:invoke"],
        &["@acme"],
        &["*"],
        None,
    );
    let (status, body) = send(app, "POST", uri, Some(&in_scope), Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["healthy"], true);
    assert_eq!(health_check_events(&state, "@acme/app"), 1);
}

async fn make_session(app: &Router, username: &str, role: &str, permissions: &[&str]) -> String {
    let (status, created) = send_json(
        app.clone(),
        "POST",
        "/api/admin/users",
        Some(ROOT_KEY),
        &json!({
            "username": username,
            "password": PASSWORD,
            "role": role,
            "permissions": permissions,
            "namespaces": ["*"],
            "workers": ["*"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, opened) = send_json(
        app.clone(),
        "POST",
        "/api/admin/login",
        None,
        &json!({ "username": username, "password": PASSWORD }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let token = opened["token"].as_str().unwrap().to_string();
    let (status, changed) = send_json(
        app.clone(),
        "POST",
        "/api/admin/me/password",
        Some(&token),
        &json!({ "current": PASSWORD, "new": format!("{PASSWORD}2") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    changed["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn health_check_console_session_uses_permissions_not_role() {
    let state = console_state();
    let app = build_pipeline(state.clone());
    let uri = "/api/admin/workers/hello/health-check?version=1.0.0";

    let admin = make_session(
        &app,
        "admin",
        "admin",
        edger_core::security::PERMISSION_CATALOG,
    )
    .await;
    let (status, body) = send(app.clone(), "POST", uri, Some(&admin), Body::empty()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["healthy"], true);

    let operator = make_session(&app, "operator", "operator", &["workers:read"]).await;
    let (status, body) = send(app, "POST", uri, Some(&operator), Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "FORBIDDEN", "{body}");
}
