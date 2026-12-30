//! `/api/mcp`: transporte JSON-RPC, subset de tools e o self-dispatch com a
//! credencial do chamador atravessando permissão e escopo do Admin API.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::mcp::http_tool_descriptors;
use edger_core::{
    security::PERMISSION_CATALOG, Isolate, IsolationError, SerializedRequest, SerializedResponse,
    WorkerConfig, WorkerManifest,
};
use edger_isolation::MockIsolate;
use edger_orchestrator::observability::{
    OperationalEventInput, OperationalEventLevel, OperationalEventSource,
};
use edger_orchestrator::{
    build_pipeline, ApiKeyService, ControlAuth, ManifestIndex, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(MockIsolate::new())
    }
}

fn keyed_state() -> OrchestratorState {
    keyed_state_with_factory(Arc::new(StubFactory))
}

fn keyed_state_with_factory(factory: Arc<dyn IsolateFactory>) -> OrchestratorState {
    let auth = ControlAuth::with_static_key(ROOT_KEY)
        .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()));
    let mut index = ManifestIndex::new();
    for name in ["hello", "other"] {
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
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), factory);
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index,
        auth,
    }
}

#[derive(Debug)]
struct AppRequest {
    version: String,
    request: SerializedRequest,
}

#[derive(Clone, Default)]
struct RecordingFactory {
    requests: Arc<Mutex<Vec<AppRequest>>>,
}

impl IsolateFactory for RecordingFactory {
    fn create_isolate(&self, worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        Box::new(RecordingIsolate {
            version: worker_ref.version.clone(),
            requests: self.requests.clone(),
            mock: MockIsolate::new(),
        })
    }
}

struct RecordingIsolate {
    version: String,
    requests: Arc<Mutex<Vec<AppRequest>>>,
    mock: MockIsolate,
}

#[async_trait::async_trait]
impl Isolate for RecordingIsolate {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        let body = req.body.clone().unwrap_or_default();
        self.requests.lock().unwrap().push(AppRequest {
            version: self.version.clone(),
            request: req.clone(),
        });
        let payload = serde_json::to_vec(&json!({
            "version": self.version,
            "method": req.method,
            "uri": req.uri,
            "headers": req.headers,
            "body": String::from_utf8_lossy(&body),
        }))
        .unwrap();
        Ok(SerializedResponse {
            status: 200,
            headers: vec![],
            body: Some(bytes::Bytes::from(payload)),
        })
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }

    async fn serve_static_spa(
        &mut self,
        path: &str,
        base_href: Option<&str>,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.mock.serve_static_spa(path, base_href, config).await
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }
}

fn recording_state() -> (OrchestratorState, Arc<Mutex<Vec<AppRequest>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let factory = RecordingFactory {
        requests: requests.clone(),
    };
    let mut state = keyed_state_with_factory(Arc::new(factory));
    state
        .index
        .insert(
            PathBuf::from("/workers/hello@2.0.0"),
            WorkerManifest {
                name: "hello".into(),
                version: Some("2.0.0".into()),
                ..Default::default()
            },
        )
        .unwrap();
    (state, requests)
}

async fn rpc(app: Router, api_key: Option<&str>, payload: Value) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/mcp")
        .header("content-type", "application/json");
    if let Some(key) = api_key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = app
        .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn call(id: u64, tool: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    })
}

async fn tool(app: &Router, key: &str, id: u64, name: &str, arguments: Value) -> Value {
    let (_, body) = rpc(app.clone(), Some(key), call(id, name, arguments)).await;
    body
}

async fn create_key(
    app: &Router,
    name: &str,
    permissions: &[&str],
    workers: Option<&[&str]>,
) -> String {
    let mut arguments = json!({ "name": name, "permissions": permissions.to_vec() });
    if let Some(workers) = workers {
        arguments["workers"] = json!(workers);
    }
    let (_, created) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(90, "edger.create_api_key", arguments),
    )
    .await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    created["result"]["structuredContent"]["rawKey"]
        .as_str()
        .unwrap()
        .to_string()
}

fn assert_tool_error(body: &Value, status: u16) {
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert_eq!(body["result"]["_meta"]["status"], status, "{body}");
}

fn operational_event(
    worker: &str,
    level: OperationalEventLevel,
    request_id: &str,
) -> OperationalEventInput {
    OperationalEventInput {
        source: OperationalEventSource::Runtime,
        kind: "dispatch".into(),
        level,
        namespace: None,
        worker: Some(worker.into()),
        version: Some("1.0.0".into()),
        process_id: None,
        request_id: Some(request_id.into()),
        trace_id: None,
        outcome: Some("ok".into()),
        status: Some(200),
        duration_ms: Some(1),
        timeout_ms: None,
        code: None,
        message: None,
        truncated: None,
        dropped_count: None,
        method: Some("GET".into()),
        path: Some("/".into()),
        content_type: None,
    }
}

#[tokio::test]
async fn transport_handshake_and_tool_listing() {
    let app = build_pipeline(keyed_state());

    // Sem credencial: 401 de transporte, não resposta JSON-RPC.
    let (status, body) = rpc(
        app.clone(),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "UNAUTHORIZED");

    let (status, body) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["serverInfo"]["name"], "edger");
    assert!(body["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("list_capabilities"));

    // tools/list expõe o subset HTTP — nada de tool local de filesystem.
    let (_, body) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"edger.install_worker"));
    assert!(names.contains(&"edger.create_api_key"));
    assert!(!names.contains(&"edger.write_worker_file"));
    assert!(!names.contains(&"edger.list_workers"));

    // Método desconhecido é erro JSON-RPC; notificação sozinha é 202.
    let (_, body) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
    )
    .await;
    assert_eq!(body["error"]["code"], -32601);

    let (status, _) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn tools_dispatch_through_admin_with_caller_credential() {
    let state = keyed_state();
    let app = build_pipeline(state);

    // Root cria uma key escopada via TOOL (self-dispatch no REST).
    let (_, created) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(
            1,
            "edger.create_api_key",
            json!({
                "name": "agente",
                "permissions": ["workers:read"],
                "workers": ["hello"],
            }),
        ),
    )
    .await;
    let result = &created["result"];
    assert_eq!(result["isError"], false);
    let raw_key = result["structuredContent"]["rawKey"].as_str().unwrap();
    assert!(raw_key.starts_with("egk_"));

    // A key criada enxerga só o worker do escopo via tool de listagem.
    let (_, listed) = rpc(
        app.clone(),
        Some(raw_key),
        call(2, "edger.list_deployed_workers", json!({})),
    )
    .await;
    let workers = &listed["result"]["structuredContent"]["workers"];
    let names: Vec<&str> = workers
        .as_array()
        .unwrap()
        .iter()
        .map(|worker| worker["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["hello"]);

    // Tool recusada vira RESULT isError com _meta.status — não erro JSON-RPC.
    let (status, denied) = rpc(
        app.clone(),
        Some(raw_key),
        call(
            3,
            "edger.promote_worker",
            json!({"name": "hello", "version": "1.0.0"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = &denied["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(result["_meta"]["status"], 403);
    assert!(denied.get("error").is_none());

    // Anti-escalada atravessa o transporte: a key não gerencia keys.
    let (_, escalation) = rpc(
        app.clone(),
        Some(raw_key),
        call(4, "edger.list_api_keys", json!({})),
    )
    .await;
    assert_eq!(escalation["result"]["isError"], true);
    assert_eq!(escalation["result"]["_meta"]["status"], 403);

    // Batch nativo: duas chamadas, duas respostas, na ordem.
    let (_, batch) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        json!([
            {"jsonrpc": "2.0", "id": 10, "method": "ping"},
            call(11, "edger.list_deployed_workers", json!({})),
        ]),
    )
    .await;
    let replies = batch.as_array().unwrap();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 10);
    assert_eq!(replies[1]["id"], 11);
    assert_eq!(replies[1]["result"]["isError"], false);
}

#[tokio::test]
async fn http_install_rejects_local_arguments() {
    let app = build_pipeline(keyed_state());

    let (_, body) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(1, "edger.install_worker", json!({"zipPath": "/tmp/x.zip"})),
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("zipBase64"));

    // force sem expectedRevision cai na mesma regra de CAS do stdio.
    let (_, body) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(
            2,
            "edger.install_worker",
            json!({"zipBase64": "AAAA", "force": true}),
        ),
    )
    .await;
    assert!(body["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("expectedRevision"));
}

#[tokio::test]
async fn mcp_invoke_reaches_app_with_requested_version_and_bodies() {
    let (state, requests) = recording_state();
    let app = build_pipeline(state);

    let text = tool(
        &app,
        ROOT_KEY,
        1,
        "edger.invoke_worker",
        json!({
            "name": "hello",
            "version": "1.0.0",
            "path": "/echo/items",
            "method": "POST",
            "query": { "q": "hello" },
            "headers": { "x-client": "mcp" },
            "body": "text payload"
        }),
    )
    .await;
    assert_eq!(text["result"]["isError"], false, "{text}");
    let echoed: Value = serde_json::from_str(
        text["result"]["structuredContent"]["body"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(echoed["version"], "1.0.0");

    let binary = tool(
        &app,
        ROOT_KEY,
        2,
        "edger.invoke_worker",
        json!({
            "name": "hello",
            "version": "2.0.0",
            "path": "/binary",
            "method": "PUT",
            "query": { "q": "binary" },
            "bodyBase64": "AAEC/w=="
        }),
    )
    .await;
    assert_eq!(binary["result"]["isError"], false, "{binary}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first.version, "1.0.0");
    assert_eq!(first.request.method, "POST");
    assert_eq!(first.request.uri, "/echo/items?q=hello");
    assert_eq!(
        first.request.body.as_ref().unwrap().as_ref(),
        b"text payload"
    );
    assert!(first
        .request
        .headers
        .iter()
        .any(|(name, value)| name == "x-client" && value == "mcp"));

    let second = &requests[1];
    assert_eq!(second.version, "2.0.0");
    assert_eq!(second.request.method, "PUT");
    assert_eq!(second.request.uri, "/binary?q=binary");
    assert_eq!(
        second.request.body.as_ref().unwrap().as_ref(),
        &[0, 1, 2, 255]
    );
}

#[tokio::test]
async fn mcp_invoke_refuses_ambiguous_paths_bodies_and_reserved_headers() {
    let (state, requests) = recording_state();
    let app = build_pipeline(state);

    let both = tool(
        &app,
        ROOT_KEY,
        10,
        "edger.invoke_worker",
        json!({ "name": "hello", "body": "text", "bodyBase64": "AAEC/w==" }),
    )
    .await;
    assert_tool_error(&both, 400);

    for (id, path) in [(11, "/bad?query"), (12, "/bad#fragment")] {
        let body = tool(
            &app,
            ROOT_KEY,
            id,
            "edger.invoke_worker",
            json!({ "name": "hello", "path": path }),
        )
        .await;
        assert_tool_error(&body, 400);
    }

    for (id, header) in [
        (13, "X-Edger-Worker-Version"),
        (14, "x-edger-worker-version"),
        (15, "X-Edger-Control-Authorization"),
        (16, "x-edger-control-authorization"),
    ] {
        let mut headers = serde_json::Map::new();
        headers.insert(header.to_string(), json!("forbidden"));
        let body = tool(
            &app,
            ROOT_KEY,
            id,
            "edger.invoke_worker",
            json!({ "name": "hello", "headers": headers }),
        )
        .await;
        assert_tool_error(&body, 400);
    }

    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mcp_invoke_enforces_permission_and_worker_scope() {
    let (state, requests) = recording_state();
    let app = build_pipeline(state);
    let no_permission = create_key(&app, "no-invoke", &["workers:read"], Some(&["hello"])).await;
    let other_app = create_key(&app, "other-only", &["workers:invoke"], Some(&["other"])).await;

    for (id, key, status, code) in [
        (20, no_permission, 403, "FORBIDDEN"),
        (21, other_app, 404, "NOT_FOUND"),
    ] {
        let body = tool(
            &app,
            &key,
            id,
            "edger.invoke_worker",
            json!({ "name": "hello", "path": "/", "method": "GET" }),
        )
        .await;
        assert_eq!(body["result"]["isError"], false, "{body}");
        assert_eq!(
            body["result"]["structuredContent"]["status"], status,
            "{body}"
        );
        assert!(
            body["result"]["structuredContent"]["body"]
                .as_str()
                .unwrap()
                .contains(code),
            "{body}"
        );
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mcp_observability_events_apply_filters_scope_and_permission() {
    let state = keyed_state();
    state.server.operational_events().record(operational_event(
        "hello",
        OperationalEventLevel::Info,
        "req-hello",
    ));
    state.server.operational_events().record(operational_event(
        "other",
        OperationalEventLevel::Error,
        "req-other",
    ));
    state.server.operational_events().record(operational_event(
        "hello",
        OperationalEventLevel::Error,
        "req-hello-error",
    ));
    let app = build_pipeline(state);

    let all = tool(
        &app,
        ROOT_KEY,
        30,
        "edger.list_observability_events",
        json!({}),
    )
    .await;
    assert_eq!(
        all["result"]["structuredContent"]["events"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let worker = tool(
        &app,
        ROOT_KEY,
        31,
        "edger.list_observability_events",
        json!({ "worker": "hello" }),
    )
    .await;
    let worker_events = worker["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(worker_events.len(), 2);
    assert!(worker_events.iter().all(|event| event["worker"] == "hello"));

    let level = tool(
        &app,
        ROOT_KEY,
        32,
        "edger.list_observability_events",
        json!({ "level": "error" }),
    )
    .await;
    let level_events = level["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(level_events.len(), 2);
    assert!(level_events.iter().all(|event| event["level"] == "error"));

    let limited = tool(
        &app,
        ROOT_KEY,
        33,
        "edger.list_observability_events",
        json!({ "limit": 1 }),
    )
    .await;
    assert_eq!(
        limited["result"]["structuredContent"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let by_request = tool(
        &app,
        ROOT_KEY,
        34,
        "edger.list_observability_events",
        json!({ "requestId": "req-hello" }),
    )
    .await;
    let request_events = by_request["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(request_events.len(), 1);
    assert_eq!(request_events[0]["requestId"], "req-hello");

    let observer = create_key(&app, "observer", &["observability:read"], Some(&["hello"])).await;
    let scoped = tool(
        &app,
        &observer,
        35,
        "edger.list_observability_events",
        json!({}),
    )
    .await;
    let scoped_events = scoped["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(scoped_events.len(), 2);
    assert!(scoped_events.iter().all(|event| event["worker"] == "hello"));

    let blind = create_key(&app, "blind", &["workers:read"], Some(&["hello"])).await;
    let denied = tool(
        &app,
        &blind,
        36,
        "edger.list_observability_events",
        json!({}),
    )
    .await;
    assert_tool_error(&denied, 403);
}

#[tokio::test]
async fn revoked_key_loses_the_transport() {
    let app = build_pipeline(keyed_state());

    let (_, created) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(
            1,
            "edger.create_api_key",
            json!({"name": "efemera", "permissions": ["workers:read"]}),
        ),
    )
    .await;
    let raw_key = created["result"]["structuredContent"]["rawKey"]
        .as_str()
        .unwrap()
        .to_string();
    let id = created["result"]["structuredContent"]["key"]["id"]
        .as_u64()
        .unwrap();

    let (status, _) = rpc(
        app.clone(),
        Some(&raw_key),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, revoked) = rpc(
        app.clone(),
        Some(ROOT_KEY),
        call(3, "edger.revoke_api_key", json!({"id": id})),
    )
    .await;
    assert_eq!(revoked["result"]["isError"], false);

    let (status, _) = rpc(
        app.clone(),
        Some(&raw_key),
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

async fn list_tool_names(app: &Router, key: &str) -> Vec<String> {
    let (_, body) = rpc(
        app.clone(),
        Some(key),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn tools_list_follows_the_permission_of_each_key() {
    let app = build_pipeline(keyed_state());
    let all: Vec<String> = http_tool_descriptors()
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();

    let read_only = create_key(&app, "read-only", &["workers:read"], Some(&["hello"])).await;
    assert_eq!(
        list_tool_names(&app, &read_only).await,
        vec!["edger.list_capabilities", "edger.list_deployed_workers"]
    );

    let full = create_key(&app, "full", PERMISSION_CATALOG, Some(&["*"])).await;
    assert_eq!(list_tool_names(&app, &full).await, all);
    assert_eq!(list_tool_names(&app, ROOT_KEY).await, all);

    // The instructions name tools that this key does not see, so they say when
    // those tools apply.
    let (_, opened) = rpc(
        app.clone(),
        Some(&read_only),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    let instructions = opened["result"]["instructions"].as_str().unwrap();
    let flow = instructions.find("edger.install_worker").unwrap();
    assert!(
        instructions[..flow].contains("when these tools are listed"),
        "{instructions}"
    );

    // `list_capabilities` announces the same filtered set.
    let caps = tool(&app, &read_only, 1, "edger.list_capabilities", json!({})).await;
    let announced: Vec<String> = caps["result"]["structuredContent"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        announced,
        vec!["edger.list_capabilities", "edger.list_deployed_workers"]
    );
}

fn denied_by_route(body: &Value) -> bool {
    body["result"]["isError"] == json!(true) && body["result"]["_meta"]["status"] == json!(403)
        || body["result"]["structuredContent"]["status"] == json!(403)
}

fn probe_arguments(name: &str) -> Value {
    match name {
        "edger.install_worker" => json!({"zipBase64": "AAAA"}),
        "edger.list_deployed_workers" => json!({}),
        "edger.enable_worker" | "edger.disable_worker" => {
            json!({"name": "missing", "version": "1.0.0"})
        }
        "edger.delete_worker" => json!({"name": "missing", "version": "1.0.0"}),
        "edger.promote_worker" => json!({"name": "missing", "version": "1.0.0"}),
        "edger.invoke_worker" => json!({"name": "missing", "path": "/", "method": "GET"}),
        "edger.list_observability_events" => json!({}),
        "edger.list_api_keys" => json!({}),
        "edger.list_secrets" => json!({"name": "missing"}),
        "edger.bind_secret" => {
            json!({"name": "missing", "secret": "KEY", "key": "db", "field": "password"})
        }
        "edger.rotate_secret" => json!({"name": "missing", "secret": "KEY"}),
        "edger.create_api_key" => json!({"name": "probe", "permissions": ["keys:manage"]}),
        "edger.revoke_api_key" | "edger.rotate_api_key" => json!({"id": 999_999}),
        other => panic!("no probe for {other}"),
    }
}

#[tokio::test]
async fn each_http_tool_matches_the_permission_its_route_requires() {
    let app = build_pipeline(keyed_state());
    for descriptor in http_tool_descriptors() {
        let Some(permission) = descriptor.permission else {
            continue;
        };
        let other = if permission == "workers:read" {
            "workers:invoke"
        } else {
            "workers:read"
        };
        let with = create_key(
            &app,
            &format!("with-{permission}"),
            &[permission],
            Some(&["*"]),
        )
        .await;
        let without = create_key(
            &app,
            &format!("without-{permission}"),
            &[other],
            Some(&["*"]),
        )
        .await;
        assert!(
            list_tool_names(&app, &with)
                .await
                .contains(&descriptor.name.to_string()),
            "{} should be listed for {permission}",
            descriptor.name
        );
        assert!(
            !list_tool_names(&app, &without)
                .await
                .contains(&descriptor.name.to_string()),
            "{} should not be listed without {permission}",
            descriptor.name
        );
        // The route is the authority: with the permission the call is not a
        // 403, without it the route refuses with 403.
        let granted = tool(
            &app,
            &with,
            1,
            descriptor.name,
            probe_arguments(descriptor.name),
        )
        .await;
        assert!(
            !denied_by_route(&granted),
            "{} with {permission}: {granted}",
            descriptor.name
        );
        let refused = tool(
            &app,
            &without,
            2,
            descriptor.name,
            probe_arguments(descriptor.name),
        )
        .await;
        assert!(
            denied_by_route(&refused),
            "{} without {permission}: {refused}",
            descriptor.name
        );
    }
}
