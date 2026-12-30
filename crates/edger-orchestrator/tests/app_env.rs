//! The variables of an app version (EDG-60): the real routes, index, pool, disk and
//! Deno. The app answers its environment, and its process.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{Isolate, WorkerRef};
use edger_isolation::DenoProcessIsolate;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ApiKeyService, ControlAuth, OrchestratorState,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT: &str = "app-env-root";
const APP: &str = "export default () => Response.json({ pid: Deno.pid, env: Object.fromEntries(\
    Object.entries(Deno.env.toObject()).filter(([name]) => name.startsWith(\"T_\"))) });";

struct Factory(PathBuf);

impl IsolateFactory for Factory {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(DenoProcessIsolate::new().with_per_worker_deno_cache_root(self.0.clone()))
    }
}

struct Lab {
    app: Router,
    dir: tempfile::TempDir,
}

fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn manifest(version: &str, more: &str) -> String {
    format!("name: app\nversion: {version}\nentrypoint: index.ts\nkind: fetch\nttl: 5m\n{more}")
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let pair = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
    pairs.iter().map(pair).collect()
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("workers")).unwrap();
        let app = Self::start(&dir);
        Self { app, dir }
    }

    fn start(dir: &tempfile::TempDir) -> Router {
        let factory = Factory(dir.path().join("deno-cache"));
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(factory));
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        build_pipeline(OrchestratorState {
            server,
            pool,
            index: load_manifests_from_dirs(&[dir.path().join("workers")]).unwrap(),
            auth: ControlAuth::with_static_key(ROOT)
                .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
        })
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

    async fn install(&self, files: &[(&str, &str)]) -> (StatusCode, Value) {
        let uri = "/api/admin/workers/install";
        self.call("POST", uri, ROOT, zip(files)).await
    }

    async fn installed(&self, version: &str, more: &str, dotenv: Option<&str>) -> Value {
        let manifest = manifest(version, more);
        let mut files = vec![("manifest.yaml", manifest.as_str()), ("index.ts", APP)];
        files.extend(dotenv.map(|text| (".env", text)));
        let (status, answer) = self.install(&files).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        answer
    }

    async fn put(&self, uri: &str, value: &str) -> (StatusCode, Value) {
        let body = json!({ "value": value }).to_string().into_bytes();
        let uri = format!("/api/admin/workers/app/env/{uri}");
        self.call("PUT", &uri, ROOT, body).await
    }

    /// The variables of the test and the process that answer there.
    async fn visit(&self, path: &str) -> (BTreeMap<String, String>, u64) {
        let (status, body) = self.call("GET", path, ROOT, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let env = serde_json::from_value(body["env"].clone()).unwrap();
        (env, body["pid"].as_u64().unwrap())
    }

    async fn list(&self, version: &str) -> Vec<(String, Value, String, bool)> {
        let uri = format!("/api/admin/workers/app/env?version={version}");
        let (status, body) = self.call("GET", &uri, ROOT, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = |it: &Value| {
            let text = |field: &str| it[field].as_str().unwrap().to_string();
            let in_package = it["inPackage"].as_bool().unwrap();
            (
                text("name"),
                it["value"].clone(),
                text("source"),
                in_package,
            )
        };
        body["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(row)
            .collect()
    }

    fn folder(&self, version: &str) -> PathBuf {
        let workers = std::fs::read_dir(self.dir.path().join("workers")).unwrap();
        let text = format!("version: {version}\n");
        let is_it = |dir: &PathBuf| {
            std::fs::read_to_string(dir.join("manifest.yaml")).is_ok_and(|it| it.contains(&text))
        };
        let mut folders = workers.map(|entry| entry.unwrap().path());
        folders.find(is_it).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_reaches_the_next_process_of_that_version_and_survives_a_start() {
    let mut lab = Lab::new();
    let more = "env: { T_A: manifest, T_B: manifest }\nminProcesses: 0\n";
    lab.installed("1.0.0", more, None).await;
    let package = env(&[("T_A", "manifest"), ("T_B", "manifest")]);
    let (seen, first) = lab.visit("/app/").await;
    assert_eq!(seen, package);

    // Without `recycle` the process stays as it is.
    let (status, answer) = lab.put("T_A?version=1.0.0", "operator").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["status"], "written");
    assert!(answer.get("recycled").is_none(), "{answer}");
    assert_eq!(lab.visit("/app/").await, (package.clone(), first));
    let (status, answer) = lab.put("T_NEW?version=1.0.0&recycle=true", "").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["recycled"], 1);
    let (seen, second) = lab.visit("/app/").await;
    assert_eq!(
        seen,
        env(&[("T_A", "operator"), ("T_B", "manifest"), ("T_NEW", "")])
    );
    assert_ne!(second, first);

    // One of the package is taken away, one of the operator is forgotten.
    let remove = "/api/admin/workers/app/env/T_B?version=1.0.0";
    let (status, answer) = lab.call("DELETE", remove, ROOT, Vec::new()).await;
    assert_eq!(
        (status, &answer["status"]),
        (StatusCode::OK, &json!("removed"))
    );
    let (status, _) = lab.call("DELETE", remove, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let remove = "/api/admin/workers/app/env/T_NEW?version=1.0.0&recycle=true";
    let (status, _) = lab.call("DELETE", remove, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lab.visit("/app/").await.0, env(&[("T_A", "operator")]));
    let row = |name: &str, value: Value, source: &str| (name.into(), value, source.into(), true);
    let expected: Vec<(String, Value, String, bool)> = vec![
        row("T_A", json!("operator"), "operator"),
        row("T_B", Value::Null, "operator"),
    ];
    assert_eq!(lab.list("1.0.0").await, expected);

    // The manifest was never rewritten, and only its owner reads the other file.
    let folder = lab.folder("1.0.0");
    let text = std::fs::read_to_string(folder.join("manifest.yaml")).unwrap();
    assert_eq!(text, manifest("1.0.0", more));
    let mode = std::fs::metadata(folder.join(".edger-env")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
        0o600
    );

    // After a start of EdgeR, and back to what the package brought.
    lab.app = Lab::start(&lab.dir);
    assert_eq!(lab.visit("/app/").await.0, env(&[("T_A", "operator")]));
    for name in ["T_A", "T_B"] {
        let uri = format!("/api/admin/workers/app/env/{name}/restore?version=1.0.0&recycle=true");
        let (status, answer) = lab.call("POST", &uri, ROOT, Vec::new()).await;
        assert_eq!(
            (status, &answer["status"]),
            (StatusCode::OK, &json!("restored"))
        );
        let (status, _) = lab.call("POST", &uri, ROOT, Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(lab.visit("/app/").await.0, package);
    assert!(!folder.join(".edger-env").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_version_starts_with_the_choices_of_the_operator_and_then_is_apart() {
    let lab = Lab::new();
    lab.installed(
        "1.0.0",
        "env: { T_A: one, T_B: one }\n",
        Some("T_FILE=one\n"),
    )
    .await;
    for (uri, value) in [("T_A", "operator"), ("T_KEY", "operator")] {
        let (status, _) = lab.put(&format!("{uri}?version=1.0.0"), value).await;
        assert_eq!(status, StatusCode::OK);
    }
    // The `.env` is of the package it came in, and a name that is a secret now is
    // no variable.
    let more = "env: { T_A: two, T_B: two }\nsecrets: [T_KEY]\n";
    lab.installed("2.0.0", more, None).await;
    let two = env(&[("T_A", "operator"), ("T_B", "two")]);
    assert_eq!(lab.visit("/app/").await.0, two);
    let file = std::fs::read_to_string(lab.folder("2.0.0").join(".edger-env")).unwrap();
    assert!(
        !file.contains("T_KEY") && !file.contains("T_FILE"),
        "{file}"
    );
    let (status, answer) = lab.put("T_KEY?version=2.0.0", "x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

    let (status, _) = lab.put("T_B?version=2.0.0&recycle=true", "only two").await;
    assert_eq!(status, StatusCode::OK);
    let one = env(&[
        ("T_A", "operator"),
        ("T_B", "one"),
        ("T_FILE", "one"),
        ("T_KEY", "operator"),
    ]);
    assert_eq!(lab.visit("/app@1.0.0/").await.0, one);
    assert_eq!(lab.visit("/app/").await.0["T_B"], "only two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dotenv_of_a_package_becomes_variables_and_is_not_kept() {
    let lab = Lab::new();
    let more = "env: { T_A: manifest }\nsecrets: [T_SECRET]\n";
    let dotenv =
        "T_A=file\nexport T_B=\"two\\nlines\" # x\nT_C=$(id)\nT_SECRET=s3cret\nEDGER_X=1\n";
    let answer = lab.installed("1.0.0", more, Some(dotenv)).await;
    let expected = json!({
        "imported": ["T_B", "T_C"], "kept": ["T_A"], "ignored": ["EDGER_X", "T_SECRET"],
    });
    assert_eq!(answer["env"], expected);
    let all = env(&[("T_A", "manifest"), ("T_B", "two\nlines"), ("T_C", "$(id)")]);
    assert_eq!(lab.visit("/app/").await.0, all);
    let folder = lab.folder("1.0.0");
    assert!(!folder.join(".env").exists());
    let file = std::fs::read_to_string(folder.join(".edger-env")).unwrap();
    assert!(!file.contains("s3cret"), "{file}");

    // An upload of files: the names that are there keep their value.
    let (status, _) = lab.put("T_OWN?version=1.0.0", "operator").await;
    assert_eq!(status, StatusCode::OK);
    let upload = "/api/admin/workers/app/files?version=1.0.0";
    let files = zip(&[
        (".env", "T_B=other\nT_OWN=other\nT_D=file\n"),
        ("extra.txt", "x"),
    ]);
    let (status, answer) = lab.call("POST", upload, ROOT, files).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let expected = json!({ "imported": ["T_D"], "kept": ["T_B", "T_OWN"], "ignored": [] });
    assert_eq!(answer["env"], expected);
    assert!(folder.join("extra.txt").exists() && !folder.join(".env").exists());
    let recycle = "/api/admin/workers/app/recycle?version=1.0.0";
    let (status, _) = lab.call("POST", recycle, ROOT, Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
    let mut all = all;
    all.extend(env(&[("T_D", "file"), ("T_OWN", "operator")]));
    assert_eq!(lab.visit("/app/").await.0, all);

    // One that cannot be read changes nothing, and the answer has only the line.
    let before = std::fs::read(folder.join(".edger-env")).unwrap();
    let files = zip(&[(".env", "T_E=1\ns3cret text\n"), ("other.txt", "x")]);
    let (status, answer) = lab.call("POST", upload, ROOT, files).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer["message"].as_str().unwrap().contains("line 2"),
        "{answer}"
    );
    assert!(!answer.to_string().contains("s3cret"), "{answer}");
    assert!(!folder.join("other.txt").exists());
    assert_eq!(std::fs::read(folder.join(".edger-env")).unwrap(), before);
    let two = manifest("2.0.0", "");
    let bad = [
        ("manifest.yaml", two.as_str()),
        ("index.ts", APP),
        (".env", "T_E\n"),
    ];
    let (status, answer) = lab.install(&bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let count = std::fs::read_dir(lab.dir.path().join("workers")).unwrap();
    assert_eq!(count.count(), 1);

    // In a folder of the version it is a file as any other.
    let files = zip(&[(".env", "T_F=1\n")]);
    let below = format!("{upload}&path=sub");
    let (status, answer) = lab.call("POST", &below, ROOT, files).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(folder.join("sub/.env").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_package_or_a_file_route_never_touches_the_file_of_edger() {
    let lab = Lab::new();
    let own = r#"{"file":{},"operator":{"T_A":"shipped"}}"#;
    let text = manifest("1.0.0", "");
    let (status, answer) = lab
        .install(&[
            ("app/manifest.yaml", &text),
            ("app/index.ts", APP),
            ("app/.edger-env", own),
            ("app/.env", "T_FILE=wrapped\n"),
        ])
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let wrapped = env(&[("T_FILE", "wrapped")]);
    assert_eq!(lab.visit("/app/").await.0, wrapped);
    let folder = lab.folder("1.0.0");
    let before = std::fs::read(folder.join(".edger-env")).unwrap();
    let files = zip(&[(".edger-env", own), ("a.txt", "x")]);
    let upload = "/api/admin/workers/app/files?version=1.0.0";
    let (status, _) = lab.call("POST", upload, ROOT, files).await;
    assert_eq!(status, StatusCode::OK);
    let delete = "/api/admin/workers/app/files/delete?version=1.0.0";
    let paths = json!({ "paths": [".edger-env"] }).to_string().into_bytes();
    let (status, answer) = lab.call("POST", delete, ROOT, paths).await;
    assert_eq!(status, StatusCode::OK);
    assert!(answer.to_string().contains("FORBIDDEN"), "{answer}");
    assert_eq!(std::fs::read(folder.join(".edger-env")).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_credential_and_the_name_are_checked_before_anything_changes() {
    let lab = Lab::new();
    lab.installed("1.0.0", "env: { T_A: manifest }\n", None)
        .await;
    let mut keys = Vec::new();
    for (permissions, workers) in [
        (json!(["files:read"]), "app"),
        (json!(["files:read", "files:write"]), "app"),
        (json!(["files:read", "files:write"]), "other"),
        (json!(["workers:read"]), "app"),
    ] {
        let key = json!({
            "name": "k", "role": "operator", "permissions": permissions,
            "namespaces": ["*"], "workers": [workers],
        });
        let body = key.to_string().into_bytes();
        let (status, key) = lab.call("POST", "/api/admin/keys", ROOT, body).await;
        assert_eq!(status, StatusCode::CREATED, "{key}");
        keys.push(key["rawKey"].as_str().unwrap().to_string());
    }
    let [reads, writes, other, none] = keys.try_into().unwrap();
    let list = "/api/admin/workers/app/env?version=1.0.0";
    let write = "/api/admin/workers/app/env/T_A?version=1.0.0";
    let recycle = "/api/admin/workers/app/env/T_A?version=1.0.0&recycle=true";
    let body = || br#"{"value":"changed"}"#.to_vec();
    for (method, uri, key, expected) in [
        ("GET", list, &reads, StatusCode::OK),
        ("GET", list, &none, StatusCode::FORBIDDEN),
        ("GET", list, &other, StatusCode::NOT_FOUND),
        ("PUT", write, &reads, StatusCode::FORBIDDEN),
        ("PUT", write, &other, StatusCode::NOT_FOUND),
        ("PUT", recycle, &writes, StatusCode::FORBIDDEN),
        ("DELETE", recycle, &writes, StatusCode::FORBIDDEN),
    ] {
        let (status, answer) = lab.call(method, uri, key, body()).await;
        assert_eq!(status, expected, "{method} {uri}: {answer}");
    }
    for uri in [
        "1A?version=1.0.0",
        "EDGER_X?version=1.0.0",
        "deno_dir?version=1.0.0",
        "T_A",
    ] {
        let (status, answer) = lab.put(uri, "x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {answer}");
    }
    let (status, answer) = lab
        .put("T_A?version=1.0.0", &"x".repeat(16 * 1024 + 1))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let (status, _) = lab.put("T_A?version=9.0.0", "x").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!lab.folder("1.0.0").join(".edger-env").exists());
    let (status, answer) = lab.call("PUT", write, &writes, body()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

/// The release runs out of the sandbox, and only root brings one: it gets what the
/// package has, and not what somebody else chose for the version before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_command_does_not_get_what_the_operator_set() {
    let lab = Lab::new();
    lab.installed("1.0.0", "", None).await;
    let (status, _) = lab.put("T_A?version=1.0.0", "operator").await;
    assert_eq!(status, StatusCode::OK);
    let more = "env: { T_A: manifest }\nrelease: 'env | grep ^T_ | sort > seen.txt'\n";
    lab.installed("2.0.0", more, Some("T_FILE=file\n")).await;
    let seen = std::fs::read_to_string(lab.folder("2.0.0").join("seen.txt")).unwrap();
    assert_eq!(seen, "T_A=manifest\nT_FILE=file\n");
    let expected = env(&[("T_A", "operator"), ("T_FILE", "file")]);
    assert_eq!(lab.visit("/app/").await.0, expected);
}

/// (EDG-208) With `LD_PRELOAD` the loader of the system runs a file of the app before
/// Deno, and so outside its sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_that_the_process_reads_for_itself_never_reaches_it() {
    let mut lab = Lab::new();
    for more in [
        "env: { LD_PRELOAD: ./x.so }\n",
        "env: { DENO_V8_FLAGS: --x }\n",
        "secrets: [LD_AUDIT]\n",
    ] {
        let manifest = manifest("1.0.0", more);
        let files = [("manifest.yaml", manifest.as_str()), ("index.ts", APP)];
        let (status, answer) = lab.install(&files).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["code"], "DEPLOY_INVALID_PACKAGE");
    }
    // One that is on the disk already loads, without them.
    let folder = lab.dir.path().join("workers/app");
    std::fs::create_dir(&folder).unwrap();
    let more = "env: { LD_PRELOAD: /absent.so, DENO_V8_FLAGS: --x, DENO_ENV: test, T_A: one }\n";
    std::fs::write(folder.join("manifest.yaml"), manifest("1.0.0", more)).unwrap();
    let app = "export default () => Response.json({ pid: Deno.pid, env: Object.fromEntries(\
        [\"LD_PRELOAD\", \"DENO_V8_FLAGS\", \"DENO_ENV\", \"T_A\"]\
        .flatMap((name) => Deno.env.has(name) ? [[name, Deno.env.get(name)]] : [])) });";
    std::fs::write(folder.join("index.ts"), app).unwrap();
    lab.app = Lab::start(&lab.dir);
    let expected = env(&[("DENO_ENV", "test"), ("T_A", "one")]);
    assert_eq!(lab.visit("/app/").await.0, expected);

    let (status, _) = lab.put("LD_PRELOAD?version=1.0.0", "x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let upload = "/api/admin/workers/app/files?version=1.0.0";
    let files = zip(&[(".env", "LD_PRELOAD=x\nT_B=two\n")]);
    let (status, answer) = lab.call("POST", upload, ROOT, files).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["env"]["ignored"], json!(["LD_PRELOAD"]));
}

/// Without what the operator chose the app could write to another database.
#[tokio::test]
async fn a_version_whose_variables_cannot_be_read_does_not_load() {
    let lab = Lab::new();
    lab.installed("1.0.0", "", None).await;
    let (status, _) = lab.put("T_A?version=1.0.0", "a-value").await;
    assert_eq!(status, StatusCode::OK);
    let load = || load_manifests_from_dirs(&[lab.dir.path().join("workers")]).map(|_| ());
    load().unwrap();
    let file = lab.folder("1.0.0").join(".edger-env");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, &text[..text.len() - 1]).unwrap();
    let error = load().unwrap_err();
    assert!(error.message.contains(".edger-env is not valid"), "{error}");
    assert!(!error.message.contains("a-value"), "{error}");
    std::fs::remove_file(&file).unwrap();
    let elsewhere = lab.dir.path().join("elsewhere");
    std::fs::write(&elsewhere, &text).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    load().unwrap_err();
}
