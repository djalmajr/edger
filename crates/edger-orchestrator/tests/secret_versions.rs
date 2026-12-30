//! An app version that asks for a version of a secret (EDG-66), and a change of a
//! value that reaches the running apps (EDG-67): the real vault, routes, pool and
//! Deno. The app answers what is in its environment, and its process.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{AppSecretResolver, Isolate, WorkerRef};
use edger_isolation::DenoProcessIsolate;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, load_master_key_file, ApiKeyService, AppSecretVault,
    ControlAuth, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT: &str = "secret-versions-root";
const APP: &str =
    "export default () => Response.json({ key: Deno.env.get(\"KEY\") ?? null, pid: Deno.pid });";

struct Factory {
    cache: std::path::PathBuf,
    vault: Arc<AppSecretVault>,
}

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        let resolver: Arc<dyn AppSecretResolver> = self.vault.clone();
        Box::new(
            DenoProcessIsolate::new()
                .with_per_worker_deno_cache_root(self.cache.clone())
                .with_app_secrets(worker.name.clone(), resolver),
        )
    }
}

struct Lab {
    app: Router,
    dir: tempfile::TempDir,
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workers = dir.path().join("workers");
        std::fs::create_dir(&workers).unwrap();
        let key_file = dir.path().join("master");
        std::fs::write(&key_file, [3u8; 32]).unwrap();
        let master = load_master_key_file(&key_file).unwrap();
        let vault = AppSecretVault::open(dir.path().join("vault.db"), master).unwrap();
        let vault = Arc::new(vault);
        let factory = Factory {
            cache: dir.path().join("deno-cache"),
            vault: Arc::clone(&vault),
        };
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(factory));
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        server.set_app_secrets(vault);
        let app = build_pipeline(OrchestratorState {
            server,
            pool,
            index: load_manifests_from_dirs(&[workers]).unwrap(),
            auth: ControlAuth::with_static_key(ROOT)
                .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
        });
        Self { app, dir }
    }

    async fn call(&self, method: &str, uri: &str, key: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/zip")
            .body(Body::from(body))
            .unwrap();
        let answer = self.app.clone().oneshot(request).await.unwrap();
        let status = answer.status();
        let body = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        let body =
            serde_json::from_slice(&body).unwrap_or_else(|_| json!(String::from_utf8_lossy(&body)));
        (status, body)
    }

    async fn put(&self, value: &str, query: &str) -> Value {
        let uri = format!("/api/admin/workers/app/secrets/KEY{query}");
        let body = json!({ "value": value }).to_string().into_bytes();
        let (status, answer) = self.call("PUT", &uri, ROOT, body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(!answer.to_string().contains(value), "{answer}");
        answer
    }

    async fn install(&self, version: &str, asked: &str) -> (StatusCode, Value) {
        let manifest = format!(
            "name: app\nversion: {version}\nentrypoint: index.ts\nkind: fetch\nttl: 5m\nsecrets: [KEY]\n{asked}"
        );
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in [("manifest.yaml", manifest.as_str()), ("index.ts", APP)] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let zip = zip.finish().unwrap().into_inner();
        self.call("POST", "/api/admin/workers/install", ROOT, zip)
            .await
    }

    /// The value and the process that answer there.
    async fn visit(&self, path: &str) -> (String, u64) {
        let (status, body) = self.call("GET", path, ROOT, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let key = body["key"].as_str().unwrap_or("absent").to_string();
        (key, body["pid"].as_u64().unwrap())
    }

    /// The version in use, and the ones that the list has.
    async fn versions(&self) -> (u64, Vec<u64>) {
        let uri = "/api/admin/workers/app/secrets";
        let (status, list) = self.call("GET", uri, ROOT, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let versions = list[0]["versions"].as_array().unwrap().iter();
        let versions = versions.map(|it| it["version"].as_u64().unwrap());
        (list[0]["version"].as_u64().unwrap(), versions.collect())
    }

    fn is_on_disk(&self, version: &str) -> bool {
        let workers = self.dir.path().join("workers");
        let named = |path: &Path| {
            std::fs::read_to_string(path.join("manifest.yaml"))
                .is_ok_and(|text| text.contains(&format!("version: {version}\n")))
        };
        let mut entries = std::fs::read_dir(workers).unwrap();
        entries.any(|entry| named(&entry.unwrap().path()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_that_asks_for_a_number_keeps_its_value_and_the_others_follow() {
    let lab = Lab::new();
    assert_eq!(lab.put("first-value", "").await["version"], 1);
    let (status, answer) = lab.install("1.0.0", "secretVersions: { KEY: 1 }\n").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let (status, answer) = lab.install("2.0.0", "").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let (value, asks) = lab.visit("/app@1.0.0/").await;
    assert_eq!(value, "first-value");
    let (value, follows) = lab.visit("/app/").await;
    assert_eq!(value, "first-value");

    // Without `recycle` the processes stay as they are.
    let answer = lab.put("second-value", "").await;
    assert_eq!(
        (&answer["version"], &answer["recycled"]),
        (&json!(2), &Value::Null)
    );
    assert_eq!(lab.visit("/app/").await, ("first-value".into(), follows));

    // With it, only the version that follows the secret starts again.
    let answer = lab.put("third-value", "?recycle=true").await;
    assert_eq!(answer["version"], 3);
    let recycled = answer["recycled"].as_array().unwrap();
    assert_eq!(recycled.len(), 1, "{answer}");
    assert_eq!(recycled[0]["version"], "2.0.0");
    assert_eq!(recycled[0]["recycled"], 1);
    let (value, process) = lab.visit("/app/").await;
    assert_eq!(value, "third-value");
    assert_ne!(process, follows);
    assert_eq!(lab.visit("/app@1.0.0/").await, ("first-value".into(), asks));

    // Also after a start of its own.
    let recycle = "/api/admin/workers/app/recycle?version=1.0.0";
    let (status, answer) = lab.call("POST", recycle, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (value, process) = lab.visit("/app@1.0.0/").await;
    assert_eq!(value, "first-value");
    assert_ne!(process, asks);

    // The value of before, that nobody has to know.
    let restore = "/api/admin/workers/app/secrets/KEY/restore?version=2&recycle=true";
    let (status, answer) = lab.call("POST", restore, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        (&answer["version"], &answer["status"]),
        (&json!(4), &json!("restored"))
    );
    assert!(!answer.to_string().contains("second-value"), "{answer}");
    assert_eq!(lab.visit("/app/").await.0, "second-value");
    assert_eq!(lab.versions().await, (4, vec![4, 3, 2, 1]));
    for (uri, expected) in [
        (
            "/api/admin/workers/app/secrets/KEY/restore?version=9",
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/admin/workers/app/secrets/KEY/restore",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, answer) = lab.call("POST", uri, ROOT, Vec::new()).await;
        assert_eq!(status, expected, "{answer}");
    }

    // A rollback of the app is a rollback of its value.
    let promote = "/api/admin/workers/app/promote?version=1.0.0";
    let (status, answer) = lab.call("POST", promote, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(lab.visit("/app/").await.0, "first-value");

    // The number that it asks for never leaves, whatever comes after it.
    for write in 0..12 {
        lab.put(&format!("later-value-{write}"), "").await;
    }
    let (in_use, versions) = lab.versions().await;
    assert_eq!(in_use, 16);
    assert_eq!(versions, [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 1]);
    let delete = "/api/admin/workers/app/secrets/KEY";
    let (status, answer) = lab.call("DELETE", delete, ROOT, Vec::new()).await;
    assert_eq!(
        (status, &answer["code"]),
        (StatusCode::CONFLICT, &json!("SECRET_IN_USE"))
    );
    assert!(
        answer["message"].as_str().unwrap().contains("app 1.0.0 "),
        "{answer}"
    );
}

/// The routes never let it leave, but an older vault file, put back, has no such number.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_app_whose_version_of_a_secret_left_the_vault_does_not_start() {
    let lab = Lab::new();
    lab.put("first-value", "").await;
    lab.put("second-value", "").await;
    let (status, answer) = lab.install("1.0.0", "secretVersions: { KEY: 1 }\n").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let vault = rusqlite::Connection::open(lab.dir.path().join("vault.db")).unwrap();
    let left = vault.execute("DELETE FROM app_secret_versions WHERE version = 1", ());
    assert_eq!(left.unwrap(), 1);
    let (status, answer) = lab.call("GET", "/app/", ROOT, Vec::new()).await;
    assert!(status.is_server_error(), "{status} {answer}");
    let answer = answer.to_string();
    assert!(answer.contains("version 1 of the secret KEY"), "{answer}");
    assert!(!answer.contains("second-value"), "{answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_that_asks_for_a_missing_version_is_undone() {
    let lab = Lab::new();
    lab.put("first-value", "").await;
    let (status, answer) = lab.install("1.0.0", "").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let (status, answer) = lab.install("2.0.0", "secretVersions: { KEY: 7 }\n").await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["code"], "SECRET_VERSION_MISSING");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("KEY (version 7)"),
        "{answer}"
    );
    assert!(lab.is_on_disk("1.0.0"));
    assert!(!lab.is_on_disk("2.0.0"));
    assert_eq!(lab.visit("/app/").await.0, "first-value");
    let (status, _) = lab.call("GET", "/app@2.0.0/", ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The manifest alone says that a number needs its name in `secrets`.
    let (status, answer) = lab.install("2.0.0", "secretVersions: { OTHER: 1 }\n").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .contains("secretVersions"),
        "{answer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_that_cannot_recycle_cannot_ask_a_write_to_do_it() {
    let lab = Lab::new();
    lab.put("first-value", "").await;
    let key = json!({
        "name": "writer", "role": "operator", "permissions": ["secrets:read", "secrets:write"],
        "namespaces": ["*"], "workers": ["app"],
    });
    let body = key.to_string().into_bytes();
    let (status, key) = lab.call("POST", "/api/admin/keys", ROOT, body).await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    let key = key["rawKey"].as_str().unwrap().to_string();
    let write = "/api/admin/workers/app/secrets/KEY";
    let body = || json!({ "value": "second-value" }).to_string().into_bytes();
    for (method, uri) in [
        ("PUT", format!("{write}?recycle=true")),
        ("POST", format!("{write}/restore?version=1&recycle=true")),
    ] {
        let (status, answer) = lab.call(method, &uri, &key, body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    }
    assert_eq!(lab.versions().await, (1, vec![1]));
    let (status, answer) = lab.call("PUT", write, &key, body()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(lab.versions().await, (2, vec![2, 1]));
}
