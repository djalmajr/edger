//! EDG-115 [E2]: an instance on standby changes nothing.
//!
//! The router is the production one; the role is set as the binary does it.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use edger_core::{Isolate, WorkerRef};
use edger_isolation::{DenoFacade, DenoIsolate};
use edger_orchestrator::leadership::{Leadership, LeadershipRole};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ApiKeyService, ConsoleAuthService, ControlAuth,
    OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "standby-root";
const PASSWORD: &str = "Str0ng!Passw0rd";

/// The whole list of what an instance on standby answers with a write method.
const FREE: [(&str, &str); 7] = [
    ("POST", "/api/admin/login"),
    ("POST", "/api/admin/logout"),
    ("POST", "/api/admin/workers/{name}/health-check"),
    ("POST", "/api/admin/workers/{name}/invoke"),
    ("POST", "/api/admin/workers/{name}/invoke/{*path}"),
    ("PUT", "/api/admin/workers/{name}/invoke"),
    ("PUT", "/api/admin/workers/{name}/invoke/{*path}"),
];

struct StaticFactory;

impl IsolateFactory for StaticFactory {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(DenoIsolate::new(DenoFacade::new()))
    }
}

struct Fixture {
    app: Router,
    root: tempfile::TempDir,
    leadership: Leadership,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let app = root.path().join("site");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("manifest.yaml"), manifest("site")).unwrap();
    fs::write(app.join("index.html"), "<p>site</p>").unwrap();
    let index = load_manifests_at_boot(
        &[],
        None,
        &[root.path().to_path_buf()],
        ReservedHosts::default(),
    )
    .unwrap();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StaticFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let leadership = server.leadership();
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    assert!(console.seed_root_if_empty(Some(PASSWORD)).unwrap());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(console),
    });
    Fixture {
        app,
        root,
        leadership,
    }
}

fn manifest(name: &str) -> String {
    format!("name: {name}\nversion: 1.0.0\nkind: static-spa\nentrypoint: index.html\n")
}

fn package(name: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (file, text) in [
        ("manifest.yaml", manifest(name)),
        ("index.html", "<p>new</p>".into()),
    ] {
        writer
            .start_file(file, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), Vec::new());
                pending.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

async fn call(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "edger.local")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 54321))));
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    // The event stream never ends.
    let body = if method == "GET" && uri.ends_with("/stream") {
        Value::Null
    } else {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, body)
}

/// Every path literal of `router()`, read from the source, so that a new route
/// is in this test without anybody adding it.
fn declared_paths() -> Vec<String> {
    let source = include_str!("../src/admin_api.rs");
    let router = source.split("pub fn router(").nth(1).unwrap();
    let router = router.split("\n}\n").next().unwrap();
    let mut paths: Vec<_> = router
        .split('"')
        .filter(|text| text.starts_with("/api/admin/"))
        .map(str::to_string)
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

fn uri_of(path: &str) -> String {
    path.replace("{name}", "site")
        .replace("{secret}", "TOKEN")
        .replace("{id}", "1")
        .replace("{*path}", "index.html")
}

#[tokio::test]
async fn every_write_route_is_refused_on_standby() {
    let fixture = fixture();
    fixture.leadership.set_role(LeadershipRole::Standby);
    let before = tree(fixture.root.path());
    let mut refused = 0;
    let mut free = Vec::new();
    for path in declared_paths() {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let (status, headers, body) = call(
                &fixture.app,
                ROOT_KEY,
                method,
                &uri_of(&path),
                b"{}".to_vec(),
            )
            .await;
            if status == StatusCode::METHOD_NOT_ALLOWED {
                continue;
            }
            if body["code"] == "EDGER_STANDBY" {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method} {path}");
                assert_eq!(headers["retry-after"], "5", "{method} {path}");
                refused += 1;
            } else if method == "POST" || method == "PUT" {
                free.push((method, path.clone()));
            } else {
                assert!(path.contains("/invoke"), "{method} {path}: {status} {body}");
            }
        }
    }
    free.sort();
    let expected: Vec<_> = FREE
        .iter()
        .map(|(method, path)| (*method, path.to_string()))
        .collect();
    assert_eq!(free, expected);
    assert!(refused >= 20, "only {refused} write routes were refused");
    assert_eq!(tree(fixture.root.path()), before);
}

#[tokio::test]
async fn reads_go_on_on_standby_except_the_state_export() {
    let fixture = fixture();
    fixture.leadership.set_role(LeadershipRole::Standby);
    for path in declared_paths() {
        let (status, _, body) =
            call(&fixture.app, ROOT_KEY, "GET", &uri_of(&path), Vec::new()).await;
        assert_eq!(
            body["code"] == "EDGER_STANDBY",
            path == "/api/admin/state/export",
            "GET {path}: {status} {body}"
        );
    }
    for path in ["/ready", "/livez", "/site/", "/api/admin/workers"] {
        let (status, _, _) = call(&fixture.app, ROOT_KEY, "GET", path, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "GET {path}");
    }
}

#[tokio::test]
async fn the_console_signs_in_and_out_on_standby_and_changes_nothing_else() {
    let fixture = fixture();
    fixture.leadership.set_role(LeadershipRole::Standby);
    let login = json!({ "username": "root", "password": PASSWORD }).to_string();
    let (status, _, body) = call(
        &fixture.app,
        "",
        "POST",
        "/api/admin/login",
        login.into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let get = |token: String| {
        let app = fixture.app.clone();
        async move {
            call(&app, &token, "GET", "/api/admin/workers", Vec::new())
                .await
                .0
        }
    };
    assert_eq!(get(token.clone()).await, StatusCode::OK);
    let (_, _, body) = call(
        &fixture.app,
        &token,
        "POST",
        "/api/admin/workers/site/disable",
        Vec::new(),
    )
    .await;
    assert_eq!(body["code"], "EDGER_STANDBY");
    let (status, _, _) = call(
        &fixture.app,
        &token,
        "POST",
        "/api/admin/logout",
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(get(token).await, StatusCode::UNAUTHORIZED);
}

async fn mcp(app: &Router, tool: &str, arguments: Value) -> Value {
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let (status, _, body) = call(
        app,
        ROOT_KEY,
        "POST",
        "/api/mcp",
        request.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["result"].clone()
}

#[tokio::test]
async fn mcp_follows_the_same_rule() {
    let fixture = fixture();
    let zip = base64::engine::general_purpose::STANDARD.encode(package("other"));
    let before = tree(fixture.root.path());
    fixture.leadership.set_role(LeadershipRole::Standby);
    let install = json!({ "zipBase64": zip });
    let refused = mcp(&fixture.app, "edger.install_worker", install.clone()).await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(refused["_meta"]["status"], 503, "{refused}");
    assert!(refused.to_string().contains("EDGER_STANDBY"), "{refused}");
    assert_eq!(tree(fixture.root.path()), before);
    let listed = mcp(&fixture.app, "edger.list_deployed_workers", json!({})).await;
    assert_ne!(listed["isError"], true, "{listed}");

    // The control: the leader does it.
    fixture.leadership.set_role(LeadershipRole::Leader);
    let installed = mcp(&fixture.app, "edger.install_worker", install).await;
    assert_ne!(installed["isError"], true, "{installed}");
    assert!(tree(fixture.root.path()).len() > before.len());
}

#[tokio::test]
async fn the_metrics_tell_the_role() {
    let fixture = fixture();
    let metrics = || async {
        let request = Request::get("/metrics")
            .header("authorization", format!("Bearer {ROOT_KEY}"))
            .header("accept-encoding", "identity")
            .body(Body::empty())
            .unwrap();
        let response = fixture.app.clone().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    assert!(metrics().await.contains("\nedger_leader 1\n"));
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fixture.leadership.set_role(LeadershipRole::Standby);
    let text = metrics().await;
    assert!(text.contains("\nedger_leader 0\n"), "{text}");
    let changed: u64 = text
        .lines()
        .find_map(|line| line.strip_prefix("edger_leader_changed_timestamp_seconds "))
        .unwrap()
        .parse()
        .unwrap();
    assert!((before..=before + 5).contains(&changed), "{changed}");
}
