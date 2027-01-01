//! EDG-152: an installation that runs its JS apps on workerd refuses, at the
//! install and before any write, a package that it cannot run, and leaves such
//! a version out of the boot. No workerd is needed: nothing runs here.
#![cfg(unix)]

#[path = "support/clean_env.rs"]
mod clean_env;
use clean_env::CleanEnv;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use edger_core::{ExecutionKind, Isolate, WorkerRef};
use edger_isolation::MockIsolate;
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot_with_engine, ApiKeyService, ControlAuth, JsEngine,
    ManifestIndex, OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

const INSTALL: &str = "/api/admin/workers/install";

struct Factory;

impl IsolateFactory for Factory {
    fn create_isolate(&self, _worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(MockIsolate::new())
    }
}

struct Lab {
    _tmp: tempfile::TempDir,
    apps: PathBuf,
    index: ManifestIndex,
    app: axum::Router,
}

impl Lab {
    fn new(engine: JsEngine, write: impl FnOnce(&Path)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        fs::create_dir(&apps).unwrap();
        write(&apps);
        let index = load_manifests_at_boot_with_engine(
            &[],
            None,
            std::slice::from_ref(&apps),
            ReservedHosts::default(),
            engine,
        )
        .unwrap();
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory));
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        let app = build_pipeline(OrchestratorState {
            server,
            pool,
            index: index.clone(),
            auth: ControlAuth::with_static_key("test-root")
                .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap())),
        });
        Self {
            _tmp: tmp,
            apps,
            index,
            app,
        }
    }

    async fn post(&self, uri: &str, key: &str, body: Vec<u8>) -> (StatusCode, Value) {
        self.post_over("", uri, key, body).await
    }

    /// `revision` is the one of the draft that the package replaces.
    async fn post_over(
        &self,
        revision: &str,
        uri: &str,
        key: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let kind = if body.starts_with(b"{") {
            "application/json"
        } else {
            "application/zip"
        };
        let request = Request::post(uri)
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", kind)
            .header("x-edger-expected-revision", revision)
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn install(&self, zip: Vec<u8>) -> (StatusCode, Value) {
        self.post(INSTALL, "test-root", zip).await
    }

    fn versions(&self) -> Vec<String> {
        let workers = self.index.worker_refs();
        let names = workers
            .iter()
            .map(|worker| format!("{}@{}", worker.name, worker.version));
        names.collect::<BTreeSet<_>>().into_iter().collect()
    }

    fn files(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.apps).unwrap();
        entries.map(|entry| entry.unwrap().path()).collect()
    }
}

fn wrangler() -> Value {
    json!({
        "main": "dist/worker.js",
        "compatibility_date": "2026-12-01",
        "no_bundle": true,
    })
}

type Files = Vec<(&'static str, String)>;

fn package(manifest: &str, wrangler: Option<Value>) -> Files {
    let mut files = vec![
        (
            "manifest.yaml",
            format!("name: demo\nversion: 1.0.0\n{manifest}"),
        ),
        ("dist/worker.js", "export default {}".into()),
    ];
    if let Some(wrangler) = wrangler {
        files.push(("wrangler.json", wrangler.to_string()));
    }
    files
}

fn zip(files: &Files) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, contents) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn write(apps: &Path, dir: &str, files: &Files) {
    for (name, contents) in files {
        let path = apps.join(dir).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
}

fn changed(field: &str, value: Value) -> Option<Value> {
    let mut config = wrangler();
    config[field] = value;
    Some(config)
}

#[tokio::test]
async fn a_package_that_workerd_cannot_run_is_refused_before_any_write() {
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let long = "x".repeat(3000);
    for (manifest, config, reason) in [
        ("", None, "wrangler.json"),
        ("", changed("no_bundle", json!(false)), "no_bundle"),
        ("", changed("main", json!("../worker.js")), "main"),
        ("", changed("main", json!("dist/none.js")), "main"),
        (
            "",
            changed("workflows", json!([{ "name": "x" }])),
            "workflows",
        ),
        (
            "",
            changed("assets", json!({ "directory": "/etc" })),
            "assets",
        ),
        (
            "",
            changed("assets", json!({ "directory": "." })),
            "a folder of their own",
        ),
        ("", changed(&long, json!(1)), "is not accepted"),
        ("allowNet: [a/b]\n", Some(wrangler()), "allowNet"),
        (
            "allowNet: []\negress: { enabled: true }\n",
            Some(wrangler()),
            "egress",
        ),
        ("sse: { subscribe: [/events] }\n", Some(wrangler()), "sse"),
        ("kind: routes\n", Some(wrangler()), "kind"),
        (
            "kind: fullstack\nadapter: hono\nssrEntrypoint: dist/worker.js\n",
            Some(wrangler()),
            "kind",
        ),
        // A value is judged even when a release may still create files.
        (
            "release: make\n",
            changed("no_bundle", json!(false)),
            "no_bundle",
        ),
    ] {
        let (status, body) = lab.install(zip(&package(manifest, config))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}: {body}");
        assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains(reason), "{reason}: {message}");
        assert!(message.chars().count() <= 2000, "{}", message.len());
        assert!(lab.files().is_empty(), "{reason}");
        assert!(lab.versions().is_empty());
    }
}

#[tokio::test]
async fn a_package_that_workerd_runs_is_installed_with_no_main_file_in_its_manifest() {
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let (status, body) = lab.install(zip(&package("", Some(wrangler())))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(lab.versions(), ["demo@1.0.0"]);

    // The kinds that do not run on workerd are judged as with Deno.
    let page = vec![
        ("manifest.yaml", "name: page\nversion: 1.0.0\n".to_owned()),
        ("index.html", "<h1>hi</h1>".to_owned()),
    ];
    let (status, body) = lab.install(zip(&page)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn the_other_engines_do_not_look_at_the_wrangler_file() {
    let lab = Lab::new(JsEngine::Deno, |apps| {
        let bad = changed("no_bundle", json!(false));
        write(apps, "demo", &package("entrypoint: dist/worker.js\n", bad));
    });
    assert_eq!(lab.versions(), ["demo@1.0.0"]);
    let without_main = zip(&package("version: 2.0.0\n", Some(wrangler())));
    let (status, body) = lab.install(without_main).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn a_credential_without_the_app_learns_only_that() {
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let key = json!({
        "name": "scoped",
        "permissions": edger_core::security::PERMISSION_CATALOG,
        "workers": ["another"],
        "namespaces": ["*"],
    });
    let (status, created) = lab
        .post("/api/admin/keys", "test-root", key.to_string().into_bytes())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let key = created["rawKey"].as_str().unwrap();
    let (status, body) = lab.post(INSTALL, key, zip(&package("", None))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_version_on_disk_that_workerd_cannot_run_is_left_out_of_the_boot() {
    let named = |name: &str, manifest: &str, config: Option<Value>| {
        let mut files = package(manifest, config);
        files[0].1 = files[0].1.replace("demo", name);
        files
    };
    let lab = Lab::new(JsEngine::Workerd, |apps| {
        write(apps, "good", &named("good", "", Some(wrangler())));
        write(
            apps,
            "deno",
            &named("deno", "entrypoint: dist/worker.js\n", None),
        );
        let flows = changed("workflows", json!([{ "name": "x" }]));
        write(apps, "flows", &named("flows", "", flows));
        write(
            apps,
            "net",
            &named("net", "allowNet: [a/b]\n", Some(wrangler())),
        );
        // Its command may still write what is missing.
        write(apps, "later", &named("later", "release: make\n", None));
        let page = vec![
            ("manifest.yaml", "name: page\nversion: 1.0.0\n".to_owned()),
            ("index.html", "hi".to_owned()),
        ];
        write(apps, "page", &page);
    });
    assert_eq!(lab.versions(), ["good@1.0.0", "later@1.0.0", "page@1.0.0"]);
}

#[tokio::test]
async fn the_index_knows_the_secrets_of_the_wrangler_file() {
    let lab = Lab::new(JsEngine::Workerd, |apps| {
        let config = changed("secrets", json!({ "required": ["TOKEN"] }));
        write(apps, "demo", &package("", config));
    });
    let config = &lab.index.worker_refs()[0].config;
    assert_eq!(config.workerd_secrets, ["TOKEN"]);
    assert_eq!(config.secrets, [""; 0], "the manifest declares none");
    let config = changed("secrets", json!({ "required": ["B", "A"] }));
    let mut other = package("", config);
    other[0].1 = other[0].1.replace("demo", "other");
    let (status, body) = lab.install(zip(&other)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let other = lab.index.resolve_worker("other", None).unwrap();
    assert_eq!(other.config.workerd_secrets, ["A", "B"]);
}

#[tokio::test]
async fn a_package_with_a_wrangler_file_is_a_worker_whatever_its_root_has() {
    let ttl = |engine, files: &Files| {
        let lab = Lab::new(engine, |apps| write(apps, "demo", files));
        let worker = lab.index.worker_refs().remove(0);
        (worker.kind, worker.config.ttl_ms, worker.config.entrypoint)
    };
    let guide = |manifest: &str, more: Files| {
        let mut files = package(manifest, Some(wrangler()));
        files.extend(more);
        files
    };
    let page = || ("index.html", "<h1>hi</h1>".to_owned());
    let worker = (ExecutionKind::FetchHandler, 300_000, None);
    for more in [
        vec![],
        vec![page()],
        vec![("index.js", String::new())],
        vec![("index.wasm", String::new())],
        vec![
            ("package.json", r#"{"main":"index.html"}"#.to_owned()),
            page(),
        ],
        vec![("package.json", r#"{"module":"src/index.ts"}"#.to_owned())],
    ] {
        assert_eq!(
            ttl(JsEngine::Workerd, &guide("", more.clone())),
            worker,
            "{more:?}"
        );
    }
    // Without a manifest `package.json` gives the name, and no more than that.
    let mut unnamed = guide(
        "",
        vec![page(), ("package.json", r#"{"name":"demo"}"#.into())],
    );
    unnamed.remove(0);
    assert_eq!(ttl(JsEngine::Workerd, &unnamed), worker);
    // A release may still write the configuration.
    let later = package("release: make\n", None);
    assert_eq!(ttl(JsEngine::Workerd, &later), worker);

    // What the manifest declares wins.
    assert_eq!(ttl(JsEngine::Workerd, &guide("ttl: 0\n", vec![])).1, 0);
    assert_eq!(ttl(JsEngine::Workerd, &guide("ttl: 9s\n", vec![])).1, 9_000);
    for manifest in ["kind: static\n", "entrypoint: index.html\n"] {
        let (kind, ..) = ttl(JsEngine::Workerd, &guide(manifest, vec![page()]));
        assert!(
            matches!(kind, ExecutionKind::StaticSpa { .. }),
            "{manifest}"
        );
    }

    // Nothing of this is for Deno.
    assert_eq!(ttl(JsEngine::Deno, &guide("", vec![])).1, 0);
    let (kind, _, entrypoint) = ttl(JsEngine::Deno, &guide("", vec![page()]));
    assert!(matches!(kind, ExecutionKind::StaticSpa { .. }));
    assert_eq!(entrypoint.as_deref(), Some("index.html"));
}

/// `maxProcesses` and `minProcesses` in effect for a manifest, at the boot and
/// after an install.
async fn limits(engine: JsEngine, manifest: &str) -> (usize, usize) {
    // Only a draft can be installed again.
    let manifest = format!("visibility: internal\nentrypoint: dist/worker.js\n{manifest}");
    let files = package(&manifest, Some(wrangler()));
    let booted = Lab::new(engine, |apps| write(apps, "demo", &files));
    let installed = Lab::new(engine, |_| {});
    let (status, body) = installed.install(zip(&files)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // A new package in the place of the first one.
    let force = format!("{INSTALL}?force=true");
    let revision = body["revision"].as_str().unwrap();
    let (status, body) = installed
        .post_over(revision, &force, "test-root", zip(&files))
        .await;
    assert!(status.is_success(), "{status}: {body}");
    let [booted, installed] = [booted, installed].map(|lab| {
        let config = &lab.index.worker_refs()[0].config;
        (config.max_processes, config.min_processes)
    });
    assert_eq!(booted, installed, "{manifest}");
    booted
}

#[tokio::test]
async fn a_version_serves_32_requests_at_once_unless_its_manifest_says_otherwise() {
    for (manifest, expected) in [
        ("", (32, 0)),
        ("minProcesses: 4\n", (32, 4)),
        // The declared value wins, also when it is a default.
        ("maxProcesses: 1\n", (1, 0)),
        ("maxProcesses: 32\n", (32, 0)),
        ("maxProcesses: 5\nminProcesses: 9\n", (5, 5)),
        ("concurrency: 3\n", (3, 0)),
    ] {
        let limits = limits(JsEngine::Workerd, manifest).await;
        assert_eq!(limits, expected, "{manifest}");
    }
    for (manifest, expected) in [("", (1, 0)), ("maxProcesses: 5\n", (5, 0))] {
        assert_eq!(limits(JsEngine::Deno, manifest).await, expected);
    }
    // A kind that does not run on workerd keeps its own default.
    let page = Lab::new(JsEngine::Workerd, |apps| {
        let page = vec![
            ("manifest.yaml", "name: page\nversion: 1.0.0\n".to_owned()),
            ("index.html", "hi".to_owned()),
        ];
        write(apps, "page", &page);
    });
    assert_eq!(page.index.worker_refs()[0].config.max_processes, 1);
}

/// The binary with an engine that does not run.
fn boot_with(binary: &str) -> (bool, String) {
    let volume = tempfile::tempdir().unwrap();
    for dir in ["apps", "core"] {
        fs::create_dir(volume.path().join(dir)).unwrap();
    }
    let mut edger = Command::new(env!("CARGO_BIN_EXE_edger"))
        .clean_env()
        .env("PATH", volume.path().join("empty"))
        .env("HOME", volume.path())
        .env("TMPDIR", volume.path())
        .env("NO_COLOR", "1")
        .env("EDGER_JS_RUNTIME", "workerd")
        .env("EDGER_WORKERD_BIN", binary)
        .env("EDGER_BIND", "127.0.0.1")
        .env("PORT", "0")
        .env("RUNTIME_WORKER_DIRS", volume.path().join("apps"))
        .env("EDGER_CORE_WORKER_DIR", volume.path().join("core"))
        .current_dir(volume.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // One that starts would run for ever.
    let deadline = Instant::now() + Duration::from_secs(20);
    while edger.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = edger.kill();
    let output = edger.wait_with_output().unwrap();
    assert!(
        !volume.path().join("apps/.edger").exists(),
        "nothing is written before the engine is known to run"
    );
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn an_engine_that_does_not_run_aborts_the_boot() {
    // Absent on PATH, absent by path, a failure, and a program that is another.
    for binary in ["", "/nonexistent/workerd", "/bin/false", "/bin/echo"] {
        let (started, text) = boot_with(binary);
        assert!(!started, "{binary}: {text}");
        assert!(
            text.contains("EDGER_JS_RUNTIME=workerd") && text.contains("--version failed"),
            "{binary}: {text}"
        );
    }
}

/// (EDG-165) What a build of Cloudflare leaves, with a manifest and the
/// migrations next to it. `config` changes its configuration.
fn built(manifest: &str, config: &[(&str, Value)]) -> Files {
    let mut wrangler = json!({
        "configPath": "/build/of/someone/wrangler.jsonc",
        "topLevelName": "demo",
        "rules": [{ "type": "ESModule", "globs": ["**/*.js", "**/*.mjs"] }],
        "main": "index.js",
        "compatibility_date": "2026-12-01",
        "no_bundle": true,
        "assets": { "directory": "../client" },
        "d1_databases": [{
            "binding": "DB", "database_id": "main", "migrations_dir": "../../migrations",
        }],
        "workflows": [],
        "exports": {},
    });
    for (field, value) in config {
        wrangler[*field] = value.clone();
    }
    vec![
        (
            "manifest.yaml",
            format!("name: demo\nversion: 1.0.0\nwranglerConfig: {PLACE}\n{manifest}"),
        ),
        ("migrations/0001.sql", "SELECT 1".into()),
        ("dist/client/index.html", "<h1>hi</h1>".into()),
        ("dist/server/index.js", "export default {}".into()),
        (PLACE, wrangler.to_string()),
    ]
}

const PLACE: &str = "dist/server/wrangler.json";

/// `files` without the one at `place`.
fn without(mut files: Files, place: &str) -> Files {
    files.retain(|(name, _)| *name != place);
    files
}

#[tokio::test]
async fn the_package_of_a_build_is_judged_the_same_wherever_it_comes_in() {
    // Good ones in the root, which must not stand for the declared one.
    let mut fallback = without(built("", &[]), PLACE);
    fallback.push(("dist/worker.js", "export default {}".into()));
    fallback.push(("wrangler.json", wrangler().to_string()));
    let bad = [
        (fallback, "wranglerConfig"),
        (built("", &[("main", json!("../../../index.js"))]), "main"),
        (
            built("", &[("ai", json!({ "binding": "AI" }))]),
            "\"ai\" is a service of Cloudflare, which EdgeR does not have",
        ),
        (
            built("", &[("send_email", json!([{ "name": "MAIL" }]))]),
            "\"send_email\" is a service of Cloudflare, which EdgeR does not have",
        ),
        (
            built("", &[("workflows", json!([{ "name": "x" }]))]),
            "workflows",
        ),
        (
            built("", &[("assets", json!({ "directory": "." }))]),
            "assets.directory",
        ),
        (
            built(
                "",
                &[(
                    "r2_buckets",
                    json!([{ "binding": "ONE" }, { "binding": "TWO", "bucket_name": "ONE" }]),
                )],
            ),
            "\"ONE\" has no bucket_name, so its name is used, and that is the bucket_name of \"TWO\"",
        ),
    ];
    for (files, reason) in bad {
        let lab = Lab::new(JsEngine::Workerd, |_| {});
        let (status, body) = lab.install(zip(&files)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}: {body}");
        assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{body}");
        assert!(body["message"].as_str().unwrap().contains(reason), "{body}");
        let text = lab.install_over_mcp(&files).await;
        assert!(
            text.contains(r#""isError":true"#)
                && text.contains(r#""status":400"#)
                && text.contains(json!(reason).to_string().trim_matches(['"', '\\']))
                && !text.contains("someone"),
            "{reason}: {text}"
        );
        assert!(lab.files().is_empty(), "{reason}");

        write(&lab.apps, "demo", &files);
        let (status, body) = lab.rescan().await;
        assert!(!status.is_success(), "{reason}: {body}");
        assert_eq!(body["code"], "WORKERD_CONFIG_INVALID", "{body}");
        assert!(body["message"].as_str().unwrap().contains(reason), "{body}");
        assert!(lab.versions().is_empty(), "{reason}");

        let booted = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &files));
        assert!(booted.versions().is_empty(), "{reason}");
    }

    let good = built("", &[]);
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let (status, body) = lab.install(zip(&good)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(lab.versions(), ["demo@1.0.0"]);
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let text = lab.install_over_mcp(&good).await;
    assert_eq!(lab.versions(), ["demo@1.0.0"], "{text}");
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    write(&lab.apps, "demo", &good);
    let (status, body) = lab.rescan().await;
    assert!(status.is_success(), "{body}");
    assert_eq!(lab.versions(), ["demo@1.0.0"]);
    let booted = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &good));
    assert_eq!(booted.versions(), ["demo@1.0.0"]);
}

impl Lab {
    async fn install_over_mcp(&self, files: &Files) -> String {
        use base64::Engine;
        let package = base64::engine::general_purpose::STANDARD.encode(zip(files));
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "edger.install_worker", "arguments": { "zipBase64": package } },
        });
        let (_, body) = self
            .post("/api/mcp", "test-root", call.to_string().into_bytes())
            .await;
        body.to_string()
    }

    async fn rescan(&self) -> (StatusCode, Value) {
        let body = json!({ "dryRun": false }).to_string().into_bytes();
        self.post("/api/admin/workers/rescan", "test-root", body)
            .await
    }

    fn data_use(&self) -> edger_core::WorkerdDataUse {
        self.index.worker_refs()[0].config.workerd_data
    }
}

#[tokio::test]
async fn the_index_follows_the_declared_configuration_when_its_file_changes() {
    let mut files = built("", &[("secrets", json!({ "required": ["TOKEN"] }))]);
    // One that says something else, in the root.
    files.push(("wrangler.json", wrangler().to_string()));
    let lab = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &files));
    let config = lab.index.worker_refs().remove(0).config;
    assert_eq!(config.workerd_secrets, ["TOKEN"]);
    assert!(config.workerd_data.stores && !config.workerd_data.crons);

    let crons = [("triggers", json!({ "crons": ["0 3 * * *"] }))];
    let changed = built("", &crons).pop().unwrap();
    let upload = "/api/admin/workers/demo/files?version=1.0.0";
    let (status, body) = lab.post(upload, "test-root", zip(&vec![changed])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(lab.data_use().crons, "the uploaded file counts");
}

#[tokio::test]
async fn a_declared_configuration_makes_a_worker_and_nothing_of_the_root_does() {
    let page = || ("index.html", "<h1>hi</h1>".to_owned());
    let mut files = built("", &[]);
    files.push(page());
    files.push(("package.json", r#"{"main":"index.html"}"#.into()));
    let lab = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &files));
    let worker = lab.index.worker_refs().remove(0);
    assert_eq!(worker.kind, ExecutionKind::FetchHandler);
    assert_eq!(worker.config.entrypoint, None);
    assert_eq!(worker.config.max_processes, 32);

    // With the file missing it is a broken Worker, and not a page.
    let lab = Lab::new(JsEngine::Workerd, |_| {});
    let (status, body) = lab.install(zip(&without(files, PLACE))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("wranglerConfig"),
        "{body}"
    );
}

#[tokio::test]
async fn before_its_release_a_version_may_still_miss_the_declared_configuration() {
    let release = "release: make\n";
    let lab = Lab::new(JsEngine::Workerd, |apps| {
        write(apps, "later", &without(built(release, &[]), PLACE));
    });
    assert_eq!(lab.versions(), ["demo@1.0.0"]);
    let other = built(release, &[]);
    let mut wrong = without(other, PLACE);
    wrong[0].1 = wrong[0].1.replace(PLACE, "../wrangler.json");
    for files in [
        wrong,
        built(release, &[("no_bundle", json!(false))]),
        built(release, &[("main", json!("../../../later.js"))]),
    ] {
        let lab = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &files));
        assert!(lab.versions().is_empty(), "{files:?}");
    }
}

#[tokio::test]
async fn the_other_engines_do_not_look_at_the_declared_configuration() {
    for engine in [JsEngine::Deno, JsEngine::Bridge] {
        for place in ["none/wrangler.json", "../../x", "1", "[a]", "{ a: 1 }", ""] {
            let files = |declared: String| {
                vec![
                    (
                        "manifest.yaml",
                        format!("name: demo\nversion: 1.0.0\n{declared}"),
                    ),
                    ("index.html", "<h1>hi</h1>".to_owned()),
                ]
            };
            let kind = |files: &Files| {
                let lab = Lab::new(engine, |apps| write(apps, "demo", files));
                let worker = lab.index.worker_refs().remove(0);
                (worker.kind, worker.config.entrypoint)
            };
            let declared = files(format!("wranglerConfig: {place}\n"));
            assert_eq!(kind(&declared), kind(&files(String::new())), "{place}");
            let lab = Lab::new(engine, |_| {});
            let (status, body) = lab.install(zip(&declared)).await;
            assert_eq!(status, StatusCode::CREATED, "{place}: {body}");
        }
    }
}

#[tokio::test]
async fn an_upload_that_only_changes_the_declared_place_is_followed() {
    let files = {
        let mut files = built("", &[]);
        let crons = ("triggers", json!({ "crons": ["0 3 * * *"] }));
        let secrets = ("secrets", json!({ "required": ["TOKEN"] }));
        let other = built("", &[crons, secrets]).pop().unwrap().1;
        files.push(("dist/server/wrangler.jsonc", other));
        files.push(("wrangler.json", wrangler().to_string()));
        files.push(("dist/worker.js", "export default {}".into()));
        files
    };
    let lab = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo", &files));
    let config = || lab.index.worker_refs().remove(0).config;
    assert!(config().workerd_data.stores && !config().workerd_data.crons);
    let place = format!("wranglerConfig: {PLACE}\n");
    let upload = async |line: &str| {
        let manifest = files[0].1.replace(&place, line);
        let uri = "/api/admin/workers/demo/files?version=1.0.0";
        let package = zip(&vec![("manifest.yaml", manifest)]);
        let (status, body) = lab.post(uri, "test-root", package).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };
    upload("wranglerConfig: dist/server/wrangler.jsonc\n").await;
    let now = config();
    assert_eq!(
        now.wrangler_config.as_deref(),
        Some("dist/server/wrangler.jsonc")
    );
    assert!(now.workerd_data.crons);
    assert_eq!(now.workerd_secrets, ["TOKEN"]);
    // Without the line it is the one of the root, which keeps nothing.
    upload("").await;
    let now = config();
    assert_eq!(now.wrangler_config, None);
    assert!(!now.workerd_data.stores && now.workerd_secrets.is_empty());
}

/// (EDG-140) The main file is the one of the wrangler configuration.
#[tokio::test]
async fn the_main_file_of_the_wrangler_configuration_is_not_deleted() {
    let mut files = package("", Some(wrangler()));
    files.push(("index.ts", String::new()));
    let lab = Lab::new(JsEngine::Workerd, |apps| write(apps, "demo@1.0.0", &files));
    let uri = "/api/admin/workers/demo/files/delete?version=1.0.0";
    let body = json!({ "paths": ["dist", "index.ts"] }).to_string();
    let (status, body) = lab.post(uri, "test-root", body.into_bytes()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], json!(["index.ts"]), "{body}");
    assert_eq!(body["errors"][0]["code"], "MAIN_FILE_REQUIRED", "{body}");
}

/// The place that `main` declares and the file where its links end.
#[tokio::test]
async fn a_main_file_of_workerd_behind_a_link_stays_with_the_link() {
    let mut config = wrangler();
    config["main"] = json!("link/worker.js");
    let lab = Lab::new(JsEngine::Workerd, |apps| {
        write(apps, "demo@1.0.0", &package("", Some(config)));
        std::os::unix::fs::symlink("dist", apps.join("demo@1.0.0/link")).unwrap();
    });
    let uri = "/api/admin/workers/demo/files/delete?version=1.0.0";
    let body = json!({ "paths": ["link", "dist", "dist/worker.js"] }).to_string();
    let (status, body) = lab.post(uri, "test-root", body.into_bytes()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], json!([]), "{body}");
}
