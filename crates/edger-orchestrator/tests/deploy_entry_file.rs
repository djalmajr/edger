//! EDG-129: an install refuses a package without the file that the runtime
//! opens to start the app, before any write, and refuses nothing that runs.
//!
//! The process, static and WASM backends are the real ones (`deno` on `PATH`
//! or in `EDGER_DENO_BIN`), so an accepted package also has to answer.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use base64::Engine as _;
use edger_core::{ExecutionKind, Isolate, WorkerRef};
use edger_isolation::{DenoProcessIsolate, WasmIsolate};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_roots, ControlAuth, OrchestratorState, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

const WAT: &str = include_str!("../../../workers/examples/wasm-hello/index.wat");
const INSTALL: &str = "/api/admin/workers/install";

struct Factory {
    cache: PathBuf,
}

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        match worker.kind {
            ExecutionKind::WasmModule { .. } => {
                Box::new(WasmIsolate::from_worker_config(&worker.config))
            }
            _ => Box::new(DenoProcessIsolate::new().with_per_worker_deno_cache_root(&self.cache)),
        }
    }
}

struct Lab {
    _tmp: tempfile::TempDir,
    apps: PathBuf,
    app: axum::Router,
}

impl Lab {
    fn new() -> Self {
        Self::with_apps(|_| {})
    }

    fn with_apps(write: impl FnOnce(&Path)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let [bundled, overlay, apps] = ["bundled", "overlay", "apps"].map(|dir| {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            dir
        });
        write(&apps);
        let server = ServerState::new_unready();
        let pool = WorkerPool::with_factory(
            PoolConfig::default(),
            Arc::new(Factory {
                cache: tmp.path().join("deno-cache"),
            }),
        );
        server.mark_ready(pool.clone());
        let index =
            load_manifests_from_roots(&[bundled], Some(&overlay), std::slice::from_ref(&apps))
                .unwrap();
        let app = build_pipeline(OrchestratorState {
            server,
            pool,
            index,
            auth: ControlAuth::with_static_key("test-root"),
        });
        Self {
            _tmp: tmp,
            apps,
            app,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn admin(&self, method: &str, uri: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let headers = [
            ("authorization", "Bearer test-root"),
            ("content-type", "application/zip"),
        ];
        let (status, text) = self.send(method, uri, &headers, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        self.send("GET", path, &[], Vec::new()).await
    }

    async fn versions(&self) -> Vec<String> {
        let (_, body) = self.admin("GET", "/api/admin/workers", Vec::new()).await;
        let mut versions: Vec<_> = body["workers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|worker| {
                let part = |key: &str| worker[key].as_str().unwrap().to_owned();
                format!("{}@{}", part("name"), part("version"))
            })
            .collect();
        versions.sort();
        versions
    }

    /// The files of the install root and its modification time, set here to
    /// one in the past: a staging directory made and removed moves it.
    fn photo(&self) -> (BTreeMap<PathBuf, Vec<u8>>, SystemTime) {
        let past = SystemTime::now() - Duration::from_secs(3600);
        fs::File::open(&self.apps)
            .unwrap()
            .set_modified(past)
            .unwrap();
        self.state()
    }

    fn state(&self) -> (BTreeMap<PathBuf, Vec<u8>>, SystemTime) {
        let mut files = BTreeMap::new();
        read_tree(&self.apps, &self.apps, &mut files);
        let modified = fs::metadata(&self.apps).unwrap().modified().unwrap();
        (files, modified)
    }
}

fn read_tree(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_tree(root, &path, out);
        } else {
            let name = path.strip_prefix(root).unwrap().to_path_buf();
            out.insert(name, fs::read(&path).unwrap());
        }
    }
}

fn zip<N: AsRef<str>, C: AsRef<[u8]>>(files: &[(N, C)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, contents) in files {
        writer
            .start_file(name.as_ref(), zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents.as_ref()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn package(version: &str, manifest: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let manifest = format!("name: demo\nversion: \"{version}\"\n{manifest}");
    let mut all = vec![("manifest.yaml", manifest.as_str())];
    all.extend_from_slice(files);
    zip(&all)
}

/// A valid module for every JS kind.
fn js(text: &str) -> String {
    format!("export default {{ fetch: () => new Response(\"{text}\") }};")
}

fn assert_refused(status: StatusCode, body: &Value, parts: &[&str]) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{body}");
    for part in parts {
        let message = body["message"].as_str().unwrap();
        assert!(message.contains(part), "no {part:?} in {message}");
    }
}

const HOLLOW: &str = "entrypoint: missing.ts\nkind: fetch\n";

// --- E1: every way to install ----------------------------------------------

#[tokio::test]
async fn a_new_app_without_its_file_is_refused_before_any_write() {
    let lab = Lab::new();
    let before = lab.photo();
    for query in ["", "?staged=true"] {
        let (status, body) = lab
            .admin(
                "POST",
                &format!("{INSTALL}{query}"),
                package("1.0.0", HOLLOW, &[]),
            )
            .await;
        assert_refused(status, &body, &["entrypoint", "missing.ts"]);
    }
    assert_eq!(lab.state(), before);
    assert!(lab.versions().await.is_empty());
    assert_eq!(lab.get("/demo").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_new_version_without_its_file_leaves_the_default_answering() {
    let lab = Lab::new();
    let good = package(
        "1.0.0",
        "entrypoint: index.ts\nkind: fetch\n",
        &[("index.ts", &js("one"))],
    );
    let (status, body) = lab.admin("POST", INSTALL, good).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let before = lab.photo();
    for query in ["", "?staged=true"] {
        let (status, body) = lab
            .admin(
                "POST",
                &format!("{INSTALL}{query}"),
                package("2.0.0", HOLLOW, &[]),
            )
            .await;
        assert_refused(status, &body, &["entrypoint", "missing.ts"]);
    }
    assert_eq!(lab.state(), before);
    assert_eq!(lab.versions().await, ["demo@1.0.0"]);
    assert_eq!(lab.get("/demo").await, (StatusCode::OK, "one".into()));
}

#[tokio::test]
async fn a_forced_draft_without_its_file_keeps_the_draft_in_place() {
    let lab = Lab::new();
    let internal = "visibility: internal\n";
    let good = package(
        "1.0.0",
        &format!("{internal}entrypoint: index.ts\nkind: fetch\n"),
        &[("index.ts", &js("draft"))],
    );
    let (status, body) = lab.admin("POST", INSTALL, good).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let before = lab.photo();
    let (status, body) = lab
        .admin(
            "POST",
            &format!("{INSTALL}?force=true"),
            package("1.0.0", &format!("{internal}{HOLLOW}"), &[]),
        )
        .await;
    assert_refused(status, &body, &["entrypoint", "missing.ts"]);
    assert_eq!(lab.state(), before);
    let invoke = "/api/admin/workers/demo/invoke?version=1.0.0";
    let key = [
        ("x-edger-control-authorization", "Bearer test-root"),
        ("x-edger-worker-version", "1.0.0"),
    ];
    let answer = lab.send("GET", invoke, &key, Vec::new()).await;
    assert_eq!(answer, (StatusCode::OK, "draft".into()));
}

#[tokio::test]
async fn an_install_over_mcp_without_its_file_is_refused_before_any_write() {
    let lab = Lab::new();
    let before = lab.photo();
    let call = |zip: Vec<u8>| {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "edger.install_worker",
                "arguments": {
                    "zipBase64": base64::engine::general_purpose::STANDARD.encode(zip)
                }
            }
        })
        .to_string()
        .into_bytes()
    };
    let headers = [
        ("authorization", "Bearer test-root"),
        ("content-type", "application/json"),
    ];
    let hollow = call(package("1.0.0", HOLLOW, &[]));
    let (_, text) = lab.send("POST", "/api/mcp", &headers, hollow).await;
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["result"]["isError"], true, "{text}");
    assert_eq!(body["result"]["_meta"]["status"], 400, "{text}");
    let message = body["result"]["content"][0]["text"].as_str().unwrap();
    for part in ["entrypoint", "missing.ts"] {
        assert!(message.contains(part), "{text}");
    }
    assert_eq!(lab.state(), before);
    assert!(lab.versions().await.is_empty());

    let good = call(package("1.0.0", HOLLOW, &[("missing.ts", &js("mcp"))]));
    let (_, text) = lab.send("POST", "/api/mcp", &headers, good).await;
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["result"]["isError"], false, "{text}");
}

// --- E2 and E3: the file of each kind --------------------------------------

/// The manifest, the other files of the package and what is expected.
type Case<'a, T> = (&'a str, &'a [(&'a str, &'a str)], T);

/// Installs each case in its own app and checks the first answer.
async fn assert_answers(cases: &[Case<'_, &str>]) {
    for (manifest, files, expected) in cases {
        let lab = Lab::new();
        let (status, body) = lab
            .admin("POST", INSTALL, package("1.0.0", manifest, files))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{manifest}: {body}");
        let (status, text) = lab.get("/demo/").await;
        assert_eq!(status, StatusCode::OK, "{manifest}: {text}");
        assert!(text.contains(expected), "{manifest}: {text}");
    }
}

async fn assert_all_refused(cases: &[Case<'_, &[&str]>]) {
    let lab = Lab::new();
    let before = lab.photo();
    for (manifest, files, parts) in cases {
        let (status, body) = lab
            .admin("POST", INSTALL, package("1.0.0", manifest, files))
            .await;
        assert_refused(status, &body, parts);
    }
    assert_eq!(lab.state(), before);
    assert!(lab.versions().await.is_empty());
}

#[tokio::test]
async fn each_kind_is_refused_without_the_file_its_runtime_opens() {
    let page = [("index.html", "<p>home</p>")];
    let server = [("server.ts", "")];
    assert_all_refused(&[
        (
            "kind: routes\nentrypoint: gone.ts\n",
            &server,
            &["entrypoint", "gone.ts"],
        ),
        (
            "kind: static\nentrypoint: dist/index.html\n",
            &page,
            &["entrypoint", "dist/index.html"],
        ),
        (
            "entrypoint: dist/index.html\n",
            &page,
            &["entrypoint", "dist/index.html"],
        ),
        (
            "kind: wasm\nentrypoint: gone.wasm\n",
            &server,
            &["entrypoint", "gone.wasm"],
        ),
        (
            "entrypoint: gone.wat\n",
            &server,
            &["entrypoint", "gone.wat"],
        ),
        // `ssrEntrypoint` starts nothing outside a fullstack app.
        (
            "kind: fetch\nssrEntrypoint: server.ts\n",
            &server,
            &["ssrEntrypoint"],
        ),
        (
            "kind: static\nssrEntrypoint: server.ts\n",
            &server,
            &["ssrEntrypoint"],
        ),
        (
            "kind: wasm\nssrEntrypoint: server.ts\n",
            &server,
            &["ssrEntrypoint"],
        ),
        (
            "kind: fetch\n",
            &[
                ("package.json", "{\"main\": \"gone.js\"}"),
                ("index.ts", ""),
            ],
            &["package.json", "gone.js"],
        ),
    ])
    .await;
}

#[tokio::test]
async fn a_js_fullstack_is_judged_by_the_file_its_process_opens() {
    const HONO: &str = "kind: fullstack\nadapter: hono\n";
    let ssr = format!("{HONO}ssrEntrypoint: ssr.ts\n");
    let alias = format!("{HONO}entrypoint: entry.ts\n");
    let both = format!("{ssr}entrypoint: entry.ts\n");
    assert_all_refused(&[
        (&ssr, &[("other.ts", "")], &["ssrEntrypoint", "ssr.ts"]),
        (&alias, &[("other.ts", "")], &["entrypoint", "entry.ts"]),
        (&both, &[("ssr.ts", "")], &["entrypoint", "entry.ts"]),
    ])
    .await;
    let (from_ssr, from_entry) = (js("from ssr"), js("from entry"));
    assert_answers(&[
        (&ssr, &[("ssr.ts", &from_ssr)], "from ssr"),
        (&alias, &[("entry.ts", &from_entry)], "from entry"),
        // The process starts with `entrypoint`: the other file is not opened.
        (&both, &[("entry.ts", &from_entry)], "from entry"),
    ])
    .await;
}

// A Lume site is answered by EdgeR alone: no process opens `ssrEntrypoint`.
#[tokio::test]
async fn a_site_whose_assets_cover_every_path_needs_no_ssr_file() {
    let manifest = "kind: fullstack\nadapter: lume\nssrEntrypoint: gone.html\nclientDir: _site\n";
    let site = [("_site/index.html", "<p>lume</p>")];
    assert_answers(&[(manifest, &site, "<p>lume</p>")]).await;
    // Without the site there is nothing to answer with.
    assert_all_refused(&[(manifest, &[], &["ssrEntrypoint", "gone.html"])]).await;
}

#[tokio::test]
async fn every_spelling_that_the_runtime_opens_is_accepted() {
    let ok = js("ok");
    assert_answers(&[
        (
            "kind: fetch\nentrypoint: ./index.ts\n",
            &[("index.ts", &ok)],
            "ok",
        ),
        (
            "kind: fetch\nentrypoint: src//index.ts\n",
            &[("src/index.ts", &ok)],
            "ok",
        ),
        (
            "kind: routes\nentrypoint: src/./index.ts\n",
            &[("src/index.ts", &ok)],
            "ok",
        ),
        (
            "kind: fullstack\nadapter: hono\nssrEntrypoint: ./ssr.ts\n",
            &[("ssr.ts", &ok)],
            "ok",
        ),
        (
            "kind: static\nentrypoint: ./dist/index.html\n",
            &[("dist/index.html", "<p>home</p>")],
            "<p>home</p>",
        ),
        (
            "kind: wasm\nentrypoint: ./index.wat\n",
            &[("index.wat", WAT)],
            "wasm path: /",
        ),
        // Only the WASM loader takes `..` inside a name.
        (
            "kind: wasm\nentrypoint: a..b.wat\n",
            &[("a..b.wat", WAT)],
            "wasm path: /",
        ),
    ])
    .await;
}

#[tokio::test]
async fn hostile_paths_are_refused() {
    let files = [("index.ts", ""), ("src/index.ts", ""), ("a..b.ts", "")];
    for entry in [
        "../index.ts",
        "src/../index.ts",
        "a..b.ts",
        "/index.ts",
        "/etc/hostname",
        "src\\index.ts",
        "src",
        ".",
        "",
        " index.ts",
        "index.ts/",
        "index.ts\0",
    ] {
        for kind in ["fetch", "routes", "static", "wasm"] {
            if (kind, entry) == ("wasm", "a..b.ts") {
                continue;
            }
            let manifest = format!("kind: {kind}\nentrypoint: {}\n", json!(entry));
            assert_all_refused(&[(&manifest, &files, &["entrypoint"])]).await;
        }
    }
}

#[tokio::test]
async fn a_package_inside_one_folder_is_judged_from_that_folder() {
    let lab = Lab::new();
    let manifest = "name: demo\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\n";
    let wrapped = [("site/manifest.yaml", manifest), ("site/other.ts", "")];
    let (status, body) = lab.admin("POST", INSTALL, zip(&wrapped)).await;
    assert_refused(status, &body, &["entrypoint", "index.ts"]);

    let module = js("wrapped");
    let wrapped = [wrapped[0], ("site/index.ts", module.as_str())];
    let (status, body) = lab.admin("POST", INSTALL, zip(&wrapped)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(lab.get("/demo").await, (StatusCode::OK, "wrapped".into()));
}

// The extraction writes a link of the zip as a plain file with the text of the
// link, so a main file that is a link is still installed.
#[tokio::test]
async fn a_link_in_the_zip_is_installed_as_the_plain_file_it_becomes() {
    for target in ["real.ts", "/etc/hostname"] {
        let lab = Lab::new();
        let options = zip::write::SimpleFileOptions::default();
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file("manifest.yaml", options).unwrap();
        writer
            .write_all(b"name: demo\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\n")
            .unwrap();
        writer.add_symlink("index.ts", target, options).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let (status, body) = lab.admin("POST", INSTALL, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let installed = Path::new(body["source"].as_str().unwrap()).join("index.ts");
        assert!(fs::symlink_metadata(&installed).unwrap().is_file());
        assert_eq!(fs::read_to_string(&installed).unwrap(), target);
    }
}

#[tokio::test]
async fn every_example_and_core_app_is_accepted() {
    // Built, not versioned: the file is added here when it is not there.
    const BUILT: [(&str, &str); 6] = [
        ("examples/go-wasm-http", "index.wasm"),
        ("examples/sse-go-wasm", "index.wasm"),
        ("examples/go-wasm-fullstack", "backend/index.wasm"),
        ("examples/go-wasm-fullstack", "dist/index.html"),
        ("core/cpanel", "dist/index.html"),
        ("core/webide", "dist/index.html"),
    ];
    const LOCAL: [&str; 3] = ["node_modules", ".edger-bundle-cache", "target"];
    fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if LOCAL.iter().any(|name| entry.file_name() == *name) {
                continue;
            }
            if path.is_dir() {
                collect(root, &path, files);
            } else if path.is_file() {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                // Only what the manifest is read from: the install compresses
                // the assets, which takes over a minute with their contents.
                let contents = match name {
                    "manifest.yaml" | "package.json" => fs::read(&path).unwrap(),
                    _ => Vec::new(),
                };
                files.insert(name.to_owned(), contents);
            }
        }
    }

    let workers = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers");
    let lab = Lab::new();
    let mut accepted = 0;
    for group in ["examples", "core"] {
        for entry in fs::read_dir(workers.join(group)).unwrap() {
            let dir = entry.unwrap().path();
            let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
            if !dir.is_dir() || name.starts_with('.') {
                continue;
            }
            let id = format!("{group}/{name}");
            let mut files = BTreeMap::new();
            collect(&dir, &dir, &mut files);
            for (_, built) in BUILT.iter().filter(|(app, _)| *app == id) {
                files.entry((*built).to_owned()).or_default();
            }
            // `release` skips the check, so it must not hide an example.
            if let Some(manifest) = files.get_mut("manifest.yaml") {
                let text = String::from_utf8(manifest.clone()).unwrap();
                *manifest = text.replace("\nrelease:", "\nx-release:").into_bytes();
            }
            let files: Vec<_> = files.into_iter().collect();
            let bytes = zip(&files);
            let headers = [
                ("authorization", "Bearer test-root"),
                ("content-type", "application/zip"),
                ("x-edger-package-name", name.as_str()),
            ];
            let (status, body) = lab.send("POST", INSTALL, &headers, bytes).await;
            assert_eq!(status, StatusCode::CREATED, "{id}: {body}");
            accepted += 1;
        }
    }
    assert!(accepted > 40, "only {accepted} apps were found");
}

// --- E4: a release may create the file --------------------------------------

#[tokio::test]
async fn a_release_may_create_the_file() {
    let lab = Lab::new();
    let manifest = "kind: fetch\nentrypoint: built.ts\nrelease: cp source.txt built.ts\n";
    let bytes = package("1.0.0", manifest, &[("source.txt", &js("built"))]);
    let (status, body) = lab.admin("POST", INSTALL, bytes).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["release"], "completed", "{body}");
    assert_eq!(lab.get("/demo").await, (StatusCode::OK, "built".into()));
}

// A blank command never runs, so it cannot create anything.
#[tokio::test]
async fn a_blank_release_does_not_excuse_the_file() {
    let manifest = format!("{HOLLOW}release: \"  \"\n");
    assert_all_refused(&[(&manifest, &[], &["entrypoint", "missing.ts"])]).await;
}

// --- E5: what is already installed ------------------------------------------

#[tokio::test]
async fn a_version_already_on_disk_without_its_file_loads_and_switches_as_before() {
    let lab = Lab::with_apps(|apps| {
        for version in ["1.0.0", "2.0.0"] {
            let dir = apps.join(format!("demo@{version}"));
            fs::create_dir(&dir).unwrap();
            let manifest = format!("name: demo\nversion: \"{version}\"\n{HOLLOW}");
            fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        }
    });
    assert_eq!(lab.versions().await, ["demo@1.0.0", "demo@2.0.0"]);
    for uri in [
        "/api/admin/workers/rescan",
        "/api/admin/workers/demo/promote?version=1.0.0",
    ] {
        let (status, body) = lab.admin("POST", uri, Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    assert_eq!(lab.versions().await, ["demo@1.0.0", "demo@2.0.0"]);
}
