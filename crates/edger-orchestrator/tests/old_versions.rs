//! EDG-222: when another version starts to answer for an app, the versions that are
//! off and are not among the newest ones leave the disk. Everything goes through
//! the real admin routes.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use edger_isolation::MockIsolate;
use edger_orchestrator::deployments::DeploymentStore;
use edger_orchestrator::observability::OperationalEventQuery;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, load_manifests_from_roots, parse_routing_policy,
    persist_routing_policy, ControlAuth, ManifestIndex, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const CLEANUP: &str = "/api/admin/workers/cleanup";

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(MockIsolate::new())
    }
}

struct Fixture {
    root: tempfile::TempDir,
    state: OrchestratorState,
    app: axum::Router,
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}")
}

fn dir_of(root: &Path, name: &str, version: &str) -> PathBuf {
    root.join(format!("{name}@{version}"))
}

/// A version that is off, as the ones that gave their place to another are.
fn write(root: &Path, name: &str, version: &str, extra: &str) {
    let dir = dir_of(root, name, version);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
    fs::write(dir.join("index.ts"), "export default {}").unwrap();
    fs::write(dir.join(".edger-enabled"), "enabled=false").unwrap();
}

fn turn_on(root: &Path, name: &str, version: &str) {
    fs::write(
        dir_of(root, name, version).join(".edger-enabled"),
        "enabled=true",
    )
    .unwrap();
}

fn start(root: tempfile::TempDir, index: ManifestIndex, keep: Option<u32>) -> Fixture {
    let server = ServerState::new_unready();
    if let Some(keep) = keep {
        server.set_keep_versions(keep);
    }
    server.set_deployments(DeploymentStore::new_at(root.path().join("deployments.db")));
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
    server.mark_ready(pool.clone());
    let state = OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    };
    Fixture {
        root,
        app: build_pipeline(state.clone()),
        state,
    }
}

/// `hello` with these versions, and the last one answers.
fn hello(versions: &[&str], keep: Option<u32>) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    for version in versions {
        write(root.path(), "hello", version, "");
    }
    turn_on(root.path(), "hello", versions.last().unwrap());
    let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
    start(root, index, keep)
}

impl Fixture {
    async fn call(&self, key: &str, method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX);
        let body = serde_json::from_slice(&bytes.await.unwrap()).unwrap_or(Value::Null);
        (status, body)
    }

    async fn ok(&self, method: &str, uri: &str, body: Vec<u8>) -> Value {
        let (status, body) = self.call(ROOT_KEY, method, uri, body).await;
        assert!(status.is_success(), "{uri}: {status} {body}");
        body
    }

    async fn publish(&self, name: &str, version: &str, extra: &str) -> Value {
        use std::io::Write;
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (path, text) in [
            ("manifest.yaml", manifest(name, version, extra).as_str()),
            ("index.ts", "export default {}"),
        ] {
            writer.start_file(path, options).unwrap();
            writer.write_all(text.as_bytes()).unwrap();
        }
        let zip = writer.finish().unwrap().into_inner();
        self.ok("POST", "/api/admin/workers/install", zip).await
    }

    async fn promote(&self, version: &str) -> Value {
        let uri = format!("/api/admin/workers/hello/promote?version={version}");
        self.ok("POST", &uri, Vec::new()).await
    }

    /// The versions in the index. One that is leaving is there for a moment
    /// after its folder is gone.
    fn installed(&self, name: &str) -> BTreeSet<String> {
        let refs = self.state.index.worker_refs().into_iter();
        refs.filter(|worker| worker.name == name)
            .map(|worker| worker.version)
            .collect()
    }

    /// What the folders say: one of them may have only the name of the app.
    fn on_disk(&self, name: &str) -> BTreeSet<String> {
        let index = load_manifests_from_dirs(&[self.root.path().to_path_buf()]).unwrap();
        let refs = index.worker_refs().into_iter();
        refs.filter(|worker| worker.name == name)
            .map(|worker| worker.version)
            .collect()
    }

    /// Wait for the removal in the background.
    async fn left_with(&self, name: &str, versions: &[&str]) {
        let expected: BTreeSet<String> = versions.iter().map(|one| one.to_string()).collect();
        for _ in 0..500 {
            if self.installed(name) == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.installed(name), expected);
        for worker in self.state.index.worker_refs() {
            assert!(worker.dir.is_dir(), "{:?}", worker.dir);
        }
        assert_eq!(self.on_disk(name), expected);
    }

    /// Time for a removal that must not happen.
    async fn stays_with(&self, name: &str, versions: &[&str]) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.left_with(name, versions).await;
    }
}

#[tokio::test]
async fn publishing_leaves_the_newest_versions_and_says_which_ones_left() {
    let all = ["1.9.0", "1.10.0", "2.0.0", "3.0.0", "4.0.0"];
    let hello = hello(&all, Some(3));
    let answer = hello.publish("hello", "5.0.0", "").await;
    // By version, not by text, and the one that answers is one of the three.
    assert_eq!(answer["removing"], json!(["1.9.0", "1.10.0", "2.0.0"]));
    hello.left_with("hello", &["3.0.0", "4.0.0", "5.0.0"]).await;

    let history = "/api/admin/workers/hello/deployments";
    let mut rows = Vec::new();
    for _ in 0..500 {
        let body = hello.ok("GET", history, Vec::new()).await;
        rows = body["deployments"].as_array().unwrap().clone();
        if rows.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let told: Vec<_> = rows
        .iter()
        .map(|row| {
            let text = |field: &str| row[field].as_str().unwrap().to_owned();
            (
                text("action"),
                text("version"),
                text("via"),
                text("default"),
            )
        })
        .collect();
    let row = |action: &str, version: &str, via: &str| {
        let text = str::to_owned;
        (text(action), text(version), text(via), text("5.0.0"))
    };
    assert_eq!(
        told,
        [
            row("removed", "2.0.0", "cleanup"),
            row("removed", "1.10.0", "cleanup"),
            row("removed", "1.9.0", "cleanup"),
            row("published", "5.0.0", "api"),
        ]
    );
    let events = hello.state.server.operational_events();
    let mut events = events
        .query(OperationalEventQuery {
            kind: Some("worker.version_removed".into()),
            limit: Some(100),
            ..Default::default()
        })
        .events;
    events.sort_by_key(|event| event.id);
    let versions: Vec<_> = events.iter().filter_map(|e| e.version.clone()).collect();
    assert_eq!(versions, ["1.9.0", "1.10.0", "2.0.0"]);
    for event in &events {
        let freed = event.message.as_deref().unwrap();
        assert!(!freed.contains(": 0 bytes"), "{freed}");
    }

    // The next start finds the same versions, and nothing to put back.
    let root = hello.root.path().to_path_buf();
    let again = load_manifests_from_dirs(std::slice::from_ref(&root)).unwrap();
    assert_eq!(again.worker_refs().len(), 3);
    assert_eq!(fs::read_dir(root.join(".edger-swaps")).unwrap().count(), 0);
}

#[tokio::test]
async fn going_back_keeps_the_version_it_came_from() {
    let all = ["1.0.0", "2.0.0", "3.0.0", "4.0.0"];
    let hello = hello(&all, Some(1));
    let answer = hello.promote("2.0.0").await;
    // 4.0.0 is the newest and the one before; 2.0.0 answers.
    assert_eq!(answer["removing"], json!(["1.0.0", "3.0.0"]));
    hello.left_with("hello", &["2.0.0", "4.0.0"]).await;
    // Nothing changes its place, so nothing leaves.
    let answer = hello.promote("2.0.0").await;
    assert_eq!(answer["removing"], json!([]));
}

#[tokio::test]
async fn nothing_leaves_without_a_number_or_without_a_change_of_version() {
    let all = ["1.0.0", "2.0.0", "3.0.0"];
    for keep in [None, Some(0)] {
        let hello = hello(&all, keep);
        let answer = hello.publish("hello", "4.0.0", "").await;
        assert_eq!(answer["removing"], json!([]), "{keep:?}");
        let kept = ["1.0.0", "2.0.0", "3.0.0", "4.0.0"];
        hello.stays_with("hello", &kept).await;
    }
    // A draft does not take the place of the one that answers.
    let hello = hello(&all, Some(1));
    let draft = hello
        .publish("hello", "9.0.0", "visibility: internal\n")
        .await;
    assert_eq!(draft["removing"], json!([]));
    hello
        .stays_with("hello", &["1.0.0", "2.0.0", "3.0.0", "9.0.0"])
        .await;
}

#[tokio::test]
async fn a_version_that_somebody_needs_never_leaves() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    for version in ["0.1.0", "0.2.0", "0.3.0", "0.9.0", "1.0.0"] {
        write(path, "hello", version, "");
    }
    write(path, "hello", "0.4.0", "visibility: internal\n");
    write(path, "hello", "0.5.0", "release: \"true\"\n");
    write(path, "hello", "0.7.0", "");
    let staged = dir_of(path, "hello", "0.7.0").join(".edger-revision");
    fs::write(staged, "r1\nstaged=true\n").unwrap();
    for version in ["0.2.0", "0.3.0", "1.0.0"] {
        turn_on(path, "hello", version);
    }
    let index = load_manifests_from_dirs(&[path.to_path_buf()]).unwrap();
    let policy = json!({
        "name": "hello",
        "tenantAccess": {"mode": "public"},
        "traffic": {"versions": [
            {"version": "1.0.0", "weight": 90}, {"version": "0.3.0", "weight": 10},
        ]},
    });
    let policy = parse_routing_policy(policy.to_string().as_bytes()).unwrap();
    persist_routing_policy(&index, &policy).unwrap();
    let hello = start(root, index, Some(1));
    // It has weight, and somebody turned it off after that.
    let off = "/api/admin/workers/hello/disable?version=0.3.0";
    hello.ok("POST", off, Vec::new()).await;
    let listed = hello.ok("POST", CLEANUP, Vec::new()).await;
    let names: Vec<_> = listed["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["version"].as_str().unwrap())
        .collect();
    // On, with weight, internal, with a release to run and staged: all stay.
    assert_eq!(names, ["0.1.0", "0.9.0"]);
}

#[tokio::test]
async fn the_manifest_of_the_version_that_answers_decides_for_its_app() {
    for (extra, kept) in [
        ("keepVersions: 2\n", vec!["3.0.0", "4.0.0"]),
        (
            "keepVersions: 0\n",
            vec!["1.0.0", "2.0.0", "3.0.0", "4.0.0"],
        ),
    ] {
        let hello = hello(&["1.0.0", "2.0.0", "3.0.0"], Some(3));
        hello.publish("hello", "4.0.0", extra).await;
        hello.stays_with("hello", &kept).await;
        let list = hello.ok("GET", "/api/admin/workers", Vec::new()).await;
        let says = |version: &str| {
            let workers = list["workers"].as_array().unwrap();
            let one = workers.iter().find(|one| one["version"] == version);
            one.unwrap()["keepVersions"].clone()
        };
        let declared: u32 = extra.trim().rsplit(' ').next().unwrap().parse().unwrap();
        assert_eq!(says("4.0.0"), json!(declared));
        // Without one of its own, what the installation says.
        assert_eq!(says("3.0.0"), json!(3));
    }
}

#[tokio::test]
async fn an_app_that_is_off_the_air_keeps_everything() {
    let hello = hello(&["1.0.0", "2.0.0", "3.0.0"], Some(1));
    hello
        .ok(
            "POST",
            "/api/admin/workers/hello/disable?all=true",
            Vec::new(),
        )
        .await;
    let listed = hello.ok("POST", CLEANUP, Vec::new()).await;
    assert_eq!(listed["versions"], json!([]));
    // Back in its place, it took it from nobody.
    let answer = hello.promote("3.0.0").await;
    assert_eq!(answer["removing"], json!([]));
    hello
        .stays_with("hello", &["1.0.0", "2.0.0", "3.0.0"])
        .await;
}

#[tokio::test]
async fn the_list_is_seen_before_anything_leaves() {
    // With the removal turned off, as before it is turned on for the first time.
    let all = [
        "1.0.0", "2.0.0", "3.0.0", "4.0.0", "5.0.0", "6.0.0", "7.0.0",
    ];
    let hello = hello(&all, Some(0));
    for _ in 0..2 {
        let listed = hello.ok("POST", CLEANUP, Vec::new()).await;
        assert_eq!(
            (&listed["keep"], &listed["applied"]),
            (&json!(5), &json!(false))
        );
        let versions = listed["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 2, "{listed}");
        assert_eq!(versions[0]["name"], "hello");
        assert_eq!(versions[0]["version"], "1.0.0");
        let bytes: u64 = versions
            .iter()
            .map(|one| one["bytes"].as_u64().unwrap())
            .sum();
        assert!(bytes > 0 && listed["bytes"] == json!(bytes), "{listed}");
    }
    hello.stays_with("hello", &all).await;

    let (status, body) = hello
        .call(
            ROOT_KEY,
            "POST",
            &format!("{CLEANUP}?keep=0&apply=true"),
            vec![],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let uri = format!("{CLEANUP}?keep=6&apply=true");
    let removed = hello.ok("POST", &uri, Vec::new()).await;
    assert_eq!(removed["applied"], json!(true));
    assert_eq!(removed["versions"][0]["version"], "1.0.0");
    assert_eq!(removed["failures"], json!([]));
    // The answer comes after they left.
    assert_eq!(hello.installed("hello").len(), 6);
    hello.left_with("hello", &all[1..]).await;
}

#[tokio::test]
async fn a_key_removes_only_from_its_apps_and_only_when_it_may_delete() {
    let root = tempfile::tempdir().unwrap();
    for name in ["hello", "other"] {
        for version in ["1.0.0", "2.0.0"] {
            write(root.path(), name, version, "");
        }
        turn_on(root.path(), name, "2.0.0");
    }
    let index = load_manifests_from_dirs(&[root.path().to_path_buf()]).unwrap();
    let keys = edger_orchestrator::api_keys::ApiKeyService::in_memory().unwrap();
    let mut fixture = start(root, index, None);
    fixture.state.auth = ControlAuth::with_static_key(ROOT_KEY).with_key_service(Arc::new(keys));
    fixture.app = build_pipeline(fixture.state.clone());
    let key = async |permissions: &[&str]| {
        let body = json!({
            "name": "k", "permissions": permissions, "namespaces": ["*"], "workers": ["hello"],
        });
        let body = body.to_string().into_bytes();
        let made = fixture.ok("POST", "/api/admin/keys", body).await;
        made["rawKey"].as_str().unwrap().to_owned()
    };
    let uri = format!("{CLEANUP}?keep=1&apply=true");
    let installer = key(&["workers:read", "workers:install"]).await;
    let (status, _) = fixture.call(&installer, "POST", &uri, vec![]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    fixture.stays_with("hello", &["1.0.0", "2.0.0"]).await;

    let remover = key(&["workers:delete"]).await;
    let (status, body) = fixture.call(&remover, "POST", &uri, vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["versions"].as_array().unwrap().len(), 1, "{body}");
    fixture.left_with("hello", &["2.0.0"]).await;
    fixture.left_with("other", &["1.0.0", "2.0.0"]).await;
}

#[tokio::test]
async fn a_core_app_keeps_every_version() {
    let (image, overlay) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = tempfile::tempdir().unwrap();
    write(image.path(), "webide", "1.0.0", "");
    for version in ["2.0.0", "3.0.0", "4.0.0"] {
        write(overlay.path(), "webide", version, "");
    }
    turn_on(overlay.path(), "webide", "4.0.0");
    let index = load_manifests_from_roots(
        &[image.path().to_path_buf()],
        Some(&overlay.path().to_path_buf()),
        &[root.path().to_path_buf()],
    )
    .unwrap();
    let fixture = start(root, index, Some(1));
    let listed = fixture.ok("POST", CLEANUP, Vec::new()).await;
    assert_eq!(listed["versions"], json!([]));
    let list = fixture.ok("GET", "/api/admin/workers", Vec::new()).await;
    assert_eq!(list["workers"][0]["keepVersions"], Value::Null);
}
