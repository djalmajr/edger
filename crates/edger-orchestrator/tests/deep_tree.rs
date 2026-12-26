//! EDG-41: how many directories one inside the other a version may have, and
//! what each route does with a tree that is deeper, which only somebody with
//! access to the volume can have made. An overflow of the stack ends the
//! process, so every deep case runs on a thread of the tokio runtime, and the
//! last test does it in the real binary.

#![cfg(unix)]

#[path = "support/deep_tree.rs"]
mod support;

use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use base64::Engine as _;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ControlAuth, OrchestratorState, ServerState,
};
use serde_json::{json, Value};
use support::Chain;
use tower::ServiceExt;

const LEVELS: usize = 30_000;
const DRAFT: &str =
    "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nvisibility: internal\n";

/// A state export refuses every change of its process while it runs, so the
/// tests that change something wait for the one that exports.
static CHANGES: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

struct StubFactory;

impl edger_worker::IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(edger_isolation::MockIsolate::new())
    }
}

/// `app@1.0.0`, a draft, in a root of its own.
struct Lab {
    tmp: tempfile::TempDir,
    router: axum::Router,
}

impl Lab {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let version = tmp.path().join("apps/app@1.0.0");
        fs::create_dir_all(&version).unwrap();
        fs::write(version.join("manifest.yaml"), DRAFT).unwrap();
        fs::write(version.join("index.ts"), "").unwrap();
        fs::write(version.join(".edger-revision"), "first\n").unwrap();
        let pool = edger_worker::WorkerPool::with_factory(
            edger_worker::PoolConfig::default(),
            std::sync::Arc::new(StubFactory),
        );
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        let router = build_pipeline(OrchestratorState {
            server,
            pool,
            index: load_manifests_from_dirs(&[tmp.path().join("apps")]).unwrap(),
            auth: ControlAuth::with_static_key("test-root"),
        });
        Self { tmp, router }
    }

    fn apps(&self) -> PathBuf {
        self.tmp.path().join("apps")
    }

    fn version(&self) -> PathBuf {
        self.apps().join("app@1.0.0")
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (u16, Vec<u8>) {
        let uri = match uri {
            "mcp" => "/api/mcp".to_owned(),
            route => format!("/api/admin/{route}"),
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer test-root");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = self
            .router
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap());
        tokio::spawn(async move {
            let response = answer.await.unwrap();
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX);
            (status, bytes.await.unwrap().to_vec())
        })
        .await
        .unwrap()
    }

    async fn upload(&self, path: &str, zip: Vec<u8>) -> (u16, String) {
        let uri = format!("workers/app/files?version=1.0.0&path={path}");
        let (status, body) = self.call("POST", &uri, &[], zip).await;
        (status, code(&body))
    }

    async fn install(&self, query: &str, zip: Vec<u8>) -> (u16, String) {
        let headers = [("x-edger-expected-revision", "first")];
        let uri = format!("workers/install{query}");
        let (status, body) = self.call("POST", &uri, &headers, zip).await;
        (status, code(&body))
    }

    /// Every path below the root of the apps, without the revision, which
    /// changes with each upload.
    fn tree(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![self.apps()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path.clone());
                }
                found.push(path);
            }
        }
        found.sort();
        found
    }
}

/// The `code` of an error, or nothing.
fn code(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    body["code"].as_str().unwrap_or_default().to_owned()
}

fn zip(names: &[&str]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for name in names {
        if name.ends_with('/') {
            writer.add_directory(*name, options).unwrap();
            continue;
        }
        writer.start_file(*name, options).unwrap();
        if name.ends_with("manifest.yaml") {
            writer
                .write_all(DRAFT.replace("1.0.0", "2.0.0").as_bytes())
                .unwrap();
        }
    }
    writer.finish().unwrap().into_inner()
}

/// `levels` directories, with the slash at the end.
fn dirs(levels: usize) -> String {
    "d/".repeat(levels)
}

fn package(prefix: &str, deep: &str) -> Vec<u8> {
    zip(&[
        &format!("{prefix}manifest.yaml"),
        &format!("{prefix}index.ts"),
        &format!("{prefix}{deep}"),
    ])
}

// [E1] [boundary] The directories of `?path=` and the ones of the zip count
// together; a repeated slash and `.` do not count.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_takes_256_levels_and_refuses_257_before_any_write() {
    let _plane = CHANGES.read().await;
    const PACKAGE: &str = "DEPLOY_INVALID_PACKAGE";
    for (path, entry, refusal) in [
        (String::new(), dirs(256) + "x", None),
        (String::new(), dirs(256), None),
        (String::new(), dirs(257) + "x", Some(PACKAGE)),
        (String::new(), dirs(257), Some(PACKAGE)),
        (dirs(256), "x".into(), None),
        (dirs(256), "e/".into(), Some(PACKAGE)),
        (dirs(100), dirs(156) + "x", None),
        (dirs(100), dirs(157) + "x", Some(PACKAGE)),
        ("d//./".repeat(256), "x".into(), None),
        (dirs(257), "x".into(), Some("BAD_REQUEST")),
        (dirs(3000), "x".into(), Some("BAD_REQUEST")),
        // One of thousands of directories is enough.
        (String::new(), format!("s/{}", dirs(256)), Some(PACKAGE)),
    ] {
        let lab = Lab::new();
        let before = lab.tree();
        let case = format!("{} + {}", path.len(), entry.len());
        let (status, code) = lab.upload(&path, zip(&["first.txt", &entry])).await;
        let Some(refusal) = refusal else {
            assert_eq!((status, code.as_str()), (200, ""), "{case}");
            assert!(lab.tree().len() > before.len() + 100, "{case}");
            continue;
        };
        assert_eq!((status, code.as_str()), (400, refusal), "{case}");
        assert_eq!(lab.tree(), before, "{case}");
    }
}

// [E1] [identity] Who may not write learns only that.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_credential_comes_before_the_limit() {
    let _plane = CHANGES.read().await;
    let lab = Lab::new();
    let path = dirs(3000);
    let request = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/admin/workers/app/files?version=1.0.0&path={path}"
        ))
        .header("authorization", "Bearer wrong")
        .body(Body::from(zip(&["x"])))
        .unwrap();
    let response = lab.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
}

// [E1] [boundary] The folder that wraps a package goes away in the install, so
// it does not count; next to another entry of the root it stays, and counts.
#[tokio::test(flavor = "multi_thread")]
async fn an_install_takes_256_levels_and_refuses_257_before_any_write() {
    let _plane = CHANGES.read().await;
    for (prefix, deep, installs) in [
        ("", dirs(256) + "x", true),
        ("", dirs(257) + "x", false),
        ("", dirs(257), false),
        ("wrap/", dirs(256) + "x", true),
        ("wrap/", dirs(257) + "x", false),
    ] {
        let lab = Lab::new();
        let before = lab.tree();
        let case = format!("{prefix} {}", deep.len());
        let (status, code) = lab.install("", package(prefix, &deep)).await;
        if installs {
            assert!((200..300).contains(&status), "{case}: {status} {code}");
            assert!(lab.apps().join("app").join(&deep).exists(), "{case}");
            continue;
        }
        assert_eq!(
            (status, code.as_str()),
            (400, "DEPLOY_INVALID_PACKAGE"),
            "{case}"
        );
        assert_eq!(lab.tree(), before, "{case}");
    }
    // The file next to `wrap` makes it a directory of the version.
    let lab = Lab::new();
    let before = lab.tree();
    let deep = format!("wrap/{}x", dirs(256));
    let (status, code) = lab.install("", package("", &deep)).await;
    assert_eq!((status, code.as_str()), (400, "DEPLOY_INVALID_PACKAGE"));
    assert_eq!(lab.tree(), before);
}

// [E1] The other ways in: `force`, `staged` and MCP.
#[tokio::test(flavor = "multi_thread")]
async fn every_install_has_the_limit() {
    let _plane = CHANGES.read().await;
    let lab = Lab::new();
    let before = lab.tree();
    let deep = package("", &(dirs(257) + "x"));
    for query in ["?force=true", "?staged=true"] {
        let (status, code) = lab.install(query, deep.clone()).await;
        assert_eq!(
            (status, code.as_str()),
            (400, "DEPLOY_INVALID_PACKAGE"),
            "{query}"
        );
    }
    let call = |zip: &[u8]| {
        let zip = base64::engine::general_purpose::STANDARD.encode(zip);
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "edger.install_worker", "arguments": { "zipBase64": zip } },
        })
        .to_string()
        .into_bytes()
    };
    let headers = [("content-type", "application/json")];
    let (_, body) = lab.call("POST", "mcp", &headers, call(&deep)).await;
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("more than 256 folders"), "{text}");
    assert_eq!(lab.tree(), before);
    let fine = package("", &(dirs(256) + "x"));
    let (_, body) = lab.call("POST", "mcp", &headers, call(&fine)).await;
    let text = String::from_utf8(body).unwrap();
    assert!(lab.apps().join("app").exists(), "{text}");
}

// [E1] [hostile] Thousands of empty directories side by side are not a depth,
// and names as long as the system takes are refused by it, not by a crash.
#[tokio::test(flavor = "multi_thread")]
async fn many_directories_and_long_names_do_not_end_the_process() {
    let _plane = CHANGES.read().await;
    let lab = Lab::new();
    let names: Vec<String> = (0..5000).map(|index| format!("e{index}/")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(lab.upload("many", zip(&names)).await.0, 200);
    let before = lab.tree();
    let long = format!("{}/", "n".repeat(255)).repeat(200) + "x";
    let (status, code) = lab.upload("", zip(&[&long])).await;
    assert_eq!((status, code.as_str()), (500, "DEPLOY_IO"));
    assert_eq!(lab.tree(), before);
}

// [E2] [boundary] What the limit accepts can be downloaded whole, from any
// directory of it, and one level more cannot.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_takes_256_levels_and_refuses_257() {
    let _plane = CHANGES.read().await;
    for (levels, status) in [(256, 200), (257, 400)] {
        let lab = Lab::new();
        let _chain = Chain::new(&lab.version(), levels);
        for path in ["", "deep", "deep/d/d"] {
            let uri = format!("workers/app/files/download?version=1.0.0&path={path}");
            let (answered, body) = lab.call("GET", &uri, &[], Vec::new()).await;
            assert_eq!(answered, status, "{levels} {path}");
            if status == 400 {
                assert_eq!(code(&body), "BAD_REQUEST");
                continue;
            }
            let archive = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
            let last = archive
                .file_names()
                .any(|name| name.unwrap().ends_with("d/end"));
            assert!(last, "{path}");
        }
    }
}

// [E2]
#[tokio::test(flavor = "multi_thread")]
async fn a_tree_that_no_path_reaches_is_not_downloaded_and_is_deleted() {
    let _plane = CHANGES.read().await;
    let lab = Lab::new();
    let _chain = Chain::new(&lab.version(), LEVELS);
    let uri = "workers/app/files/download?version=1.0.0&path=deep";
    let (status, body) = lab.call("GET", uri, &[], Vec::new()).await;
    assert_eq!((status, code(&body).as_str()), (400, "BAD_REQUEST"));
    let body = json!({ "paths": ["deep"] }).to_string().into_bytes();
    let uri = "workers/app/files/delete?version=1.0.0";
    let (status, body) = lab.call("POST", uri, &[], body).await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["deleted"], json!(["deep"]), "{body}");
    assert!(!lab.version().join("deep").exists());
    assert!(lab.version().join("index.ts").exists());
}

// [E3] The routes that remove a whole version: the delete of it, and the
// install that replaces it.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_with_a_deep_tree_can_be_deleted_and_replaced() {
    let _plane = CHANGES.read().await;
    let lab = Lab::new();
    let _chain = Chain::new(&lab.version(), LEVELS);
    let (status, body) = lab
        .call("DELETE", "workers/app?version=1.0.0", &[], Vec::new())
        .await;
    assert_eq!(status, 200, "{}", code(&body));
    assert!(!lab.version().exists());
    let swaps = fs::read_dir(lab.apps().join(".edger-swaps")).unwrap();
    assert_eq!(swaps.count(), 0);

    let lab = Lab::new();
    let _chain = Chain::new(&lab.version(), LEVELS);
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in [("manifest.yaml", DRAFT), ("index.ts", "")] {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    let zip = writer.finish().unwrap().into_inner();
    let (status, code) = lab.install("?force=true", zip).await;
    assert!((200..300).contains(&status), "{status} {code}");
    assert!(!lab.version().join("deep").exists());
    let swaps = fs::read_dir(lab.apps().join(".edger-swaps")).unwrap();
    assert_eq!(swaps.count(), 0);
}

// [E3] The export has to say that a directory which no path reaches is missing:
// a backup without it would pass for a complete one.
#[tokio::test(flavor = "multi_thread")]
async fn a_state_export_with_a_directory_that_it_cannot_read_fails() {
    let _plane = CHANGES.write().await;
    let lab = Lab::new();
    let _chain = Chain::new(&lab.version(), LEVELS);
    let (status, body) = lab.call("GET", "state/export", &[], Vec::new()).await;
    assert_eq!(status, 500);
    assert_eq!(code(&body), "STATE_EXPORT_FAILED");
    let text = String::from_utf8(body).unwrap();
    assert!(
        text.contains("cannot read directory user-roots/0/app@1.0.0/deep"),
        "{text}"
    );
    assert!(text.len() < 1_000, "{} bytes", text.len());
}

struct Edger(Child);

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// [E2] [shared] The real binary: a deep tree in one app, and another app that
// goes on answering.
#[tokio::test(flavor = "multi_thread")]
async fn a_deep_tree_in_one_app_does_not_stop_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name);
    for app in ["mine", "other"] {
        let dir = path("apps").join(format!("{app}@1.0.0"));
        fs::create_dir_all(&dir).unwrap();
        let manifest =
            format!("name: {app}\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n");
        fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        fs::write(dir.join("index.html"), app).unwrap();
    }
    fs::create_dir(path("core")).unwrap();
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut edger = Edger(
        Command::new(env!("CARGO_BIN_EXE_edger"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", path("home"))
            .env("TMPDIR", tmp.path())
            .env("ROOT_API_KEY", "test-root")
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("RUNTIME_WORKER_DIRS", path("apps"))
            .env("EDGER_CORE_WORKER_DIR", path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", path("overlay"))
            .env("EDGER_API_KEYS_DB", path("keys.db"))
            .current_dir(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let at = |uri: &str| format!("http://127.0.0.1:{port}{uri}");
    let status = |uri: &str| client.get(at(uri)).bearer_auth("test-root").send();
    let mut tries = 0;
    while !status("/ready")
        .await
        .is_ok_and(|ready| ready.status() == 200)
    {
        tries += 1;
        assert!(tries < 300, "edger did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mine = path("apps").join("mine@1.0.0");
    let _chain = Chain::new(&mine, LEVELS);

    assert_eq!(status("/other/").await.unwrap().status(), 200);
    let uri = "/api/admin/workers/mine/files/download?version=1.0.0&path=deep";
    assert_eq!(status(uri).await.unwrap().status(), 400);
    let export = status("/api/admin/state/export").await.unwrap();
    assert_eq!(export.status(), 500);
    drop(export);
    assert_eq!(status("/other/").await.unwrap().status(), 200);
    let deleted = client
        .post(at("/api/admin/workers/mine/files/delete?version=1.0.0"))
        .bearer_auth("test-root")
        .json(&json!({ "paths": ["deep"] }))
        .send()
        .await
        .unwrap();
    let deleted: Value = deleted.json().await.unwrap();
    assert_eq!(deleted["deleted"], json!(["deep"]), "{deleted}");
    assert!(!mine.join("deep").exists());
    assert_eq!(status("/other/").await.unwrap().status(), 200);
    assert!(edger.0.try_wait().unwrap().is_none(), "the same process");
}
