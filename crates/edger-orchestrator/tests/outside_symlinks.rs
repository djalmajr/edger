//! EDG-106 through the index, the pool and the HTTP pipeline: a version with a
//! symbolic link that leaves its directory is left out of the boot, refuses the
//! rescan and starts nothing when the link appears later.
//!
//! The process and WASM backends are the real ones. Only the `#[ignore]`d test
//! needs `deno`, and it never skips:
//!
//! `EDGER_DENO_BIN=... cargo test -p edger-orchestrator --test outside_symlinks -- --ignored`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use edger_core::{ExecutionKind, Isolate, SerializedRequest, WorkerRef};
use edger_isolation::{DenoFacade, DenoIsolate, DenoProcessIsolate, WasmIsolate};
use edger_orchestrator::manifest_loader::load_manifests_at_boot;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_roots, rescan_workers_and_prewarm, ControlAuth,
    ManifestIndex, OrchestratorState, ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use http::{Request, StatusCode};
use tower::ServiceExt;

const CODE: &str = "WORKER_SYMLINK_OUTSIDE";

/// Answers 200 with an empty body.
const WAT: &str = include_str!("../../../workers/examples/wasm-hello/index.wat");

struct Factory {
    cache: PathBuf,
}

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        match worker.kind {
            ExecutionKind::WasmModule { .. } => {
                Box::new(WasmIsolate::from_worker_config(&worker.config))
            }
            _ if worker.name.starts_with("bridge") => Box::new(DenoIsolate::new(DenoFacade::new())),
            _ => Box::new(DenoProcessIsolate::new().with_per_worker_deno_cache_root(&self.cache)),
        }
    }
}

struct Lab {
    tmp: tempfile::TempDir,
    apps: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        fs::create_dir(&apps).unwrap();
        Self { tmp, apps }
    }

    fn app(&self, dir: &str, manifest: &str, files: &[(&str, &str)]) -> PathBuf {
        write_app(&self.apps, dir, manifest, files)
    }

    fn wasm(&self, name: &str) -> PathBuf {
        self.app(
            &format!("{name}@1.0.0"),
            &format!("name: {name}\nversion: 1.0.0\nentrypoint: index.wat\nkind: wasm\n"),
            &[("index.wat", WAT)],
        )
    }

    fn boot(&self) -> ManifestIndex {
        load_manifests_at_boot(
            &[],
            None,
            std::slice::from_ref(&self.apps),
            ReservedHosts::default(),
        )
        .unwrap()
    }

    fn serve(&self, index: ManifestIndex) -> Served {
        let server = ServerState::new_unready();
        let pool = WorkerPool::with_factory(
            PoolConfig::default(),
            Arc::new(Factory {
                cache: self.tmp.path().join("deno-cache"),
            }),
        );
        server.mark_ready(pool.clone());
        Served {
            app: build_pipeline(OrchestratorState {
                server,
                pool: pool.clone(),
                index: index.clone(),
                auth: ControlAuth::with_static_key("outside-root"),
            }),
            pool,
            index,
        }
    }
}

fn write_app(root: &Path, dir: &str, manifest: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    for (name, text) in files {
        fs::write(dir.join(name), text).unwrap();
    }
    dir
}

struct Served {
    app: axum::Router,
    pool: WorkerPool,
    index: ManifestIndex,
}

impl Served {
    async fn get(&self, path: &str) -> (StatusCode, String) {
        let response = self
            .app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// 500 with the code, the identity and the link, without the destination.
    async fn assert_refused(&self, path: &str, identity: &str, link: &str) {
        let (status, body) = self.get(path).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let error: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["code"], CODE, "{body}");
        for part in [identity, link] {
            assert!(body.contains(part), "{path}: no {part} in {body}");
        }
        assert!(!body.contains("neighbor"), "{body}");
    }
}

fn names(index: &ManifestIndex) -> Vec<String> {
    let mut names: Vec<_> = index
        .worker_refs()
        .into_iter()
        .map(|worker| format!("{}@{}", worker.name, worker.version))
        .collect();
    names.sort();
    names
}

// [E1] [lifetime] [identity] The link appears after the version was loaded, and
// every backend refuses it before its next start; the neighbor goes on.
#[tokio::test]
async fn a_link_planted_after_the_load_stops_the_next_start() {
    let lab = Lab::new();
    lab.wasm("neighbor");
    lab.wasm("module");
    for name in ["process", "bridge"] {
        for version in ["1.0.0", "2.0.0"] {
            lab.app(
                &format!("{name}@{version}"),
                &format!("name: {name}\nversion: {version}\nentrypoint: index.ts\nkind: fetch\n"),
                &[("index.ts", "Deno.serve(() => new Response('ok'));")],
            );
        }
    }
    lab.app(
        "warm@1.0.0",
        "name: warm\nversion: 1.0.0\nentrypoint: index.ts\nkind: fetch\nminProcesses: 1\n",
        &[("index.ts", "Deno.serve(() => new Response('ok'));")],
    );
    lab.app(
        "panel@1.0.0",
        "name: panel\nversion: 1.0.0\nentrypoint: index.html\nkind: spa\n",
        &[("index.html", "<html>panel</html>")],
    );
    lab.app(
        "full@1.0.0",
        "name: full\nversion: 1.0.0\nkind: fullstack\nadapter: tanstack\nclientDir: client\nssrEntrypoint: index.ts\n",
        &[("index.ts", "Deno.serve(() => new Response('ok'));")],
    );
    fs::create_dir_all(lab.apps.join("full@1.0.0/client/assets")).unwrap();
    let served = lab.serve(lab.boot());
    assert_eq!(names(&served.index).len(), 9);
    let (status, hello) = served.get("/module/").await;
    assert_eq!(status, StatusCode::OK, "{hello}");

    for dir in [
        "module@1.0.0",
        "process@2.0.0",
        "bridge@2.0.0",
        "panel@1.0.0",
        "warm@1.0.0",
    ] {
        symlink(
            "../neighbor@1.0.0/index.wat",
            lab.apps.join(dir).join("out.txt"),
        )
        .unwrap();
    }
    symlink(
        "../../../neighbor@1.0.0/index.wat",
        lab.apps.join("full@1.0.0/client/assets/out.css"),
    )
    .unwrap();

    served
        .assert_refused("/module/", "module@1.0.0", "out.txt")
        .await;
    served
        .assert_refused("/process/", "process@2.0.0", "out.txt")
        .await;
    served
        .assert_refused("/bridge/", "bridge@2.0.0", "out.txt")
        .await;
    served
        .assert_refused("/panel/out.txt", "panel@1.0.0", "out.txt")
        .await;
    served
        .assert_refused(
            "/full/assets/out.css",
            "full@1.0.0",
            "client/assets/out.css",
        )
        .await;
    assert_eq!(served.get("/panel/").await.0, StatusCode::OK);
    assert_eq!(served.get("/neighbor/").await, (StatusCode::OK, hello));

    // The other version of the same app has no link: whatever stops it on a
    // machine without `deno`, it is not this refusal.
    for path in ["/process@1.0.0/", "/bridge@1.0.0/"] {
        assert!(!served.get(path).await.1.contains(CODE), "{path}");
    }

    // The prewarm of a floor names the version too.
    let worker = served
        .index
        .worker_refs()
        .into_iter()
        .find(|worker| worker.name == "warm")
        .unwrap();
    let prewarm = served.pool.prewarm_worker(&worker).await.unwrap_err();
    // So do the dispatch of the health check and the one of the SSE routes.
    let worker = served.index.resolve_worker("module", None).unwrap();
    let health = served
        .pool
        .fetch_worker(&worker, plain_get(), None)
        .await
        .unwrap_err();
    let sse = served
        .pool
        .fetch_worker_completed(&worker, plain_get(), None, 1024)
        .await
        .err()
        .unwrap();
    for (error, identity) in [
        (prewarm, "warm@1.0.0"),
        (health, "module@1.0.0"),
        (sse, "module@1.0.0"),
    ] {
        assert!(error.to_string().contains(CODE), "{error}");
        assert!(error.to_string().contains(identity), "{error}");
    }
}

fn plain_get() -> SerializedRequest {
    SerializedRequest {
        method: "GET".into(),
        uri: "/".into(),
        headers: Vec::new(),
        body: None,
        request_id: "outside-links".into(),
        base_href: None,
    }
}

// [E2] The boot leaves the version out and loads the others; a strict load and
// a rescan refuse the set, naming the version, and change nothing.
#[tokio::test]
async fn the_load_refuses_a_version_with_a_link_that_leaves() {
    let lab = Lab::new();
    lab.wasm("neighbor");
    let bad = lab.wasm("bad");
    symlink("index.wat", bad.join("in")).unwrap();
    assert_eq!(names(&lab.boot()), ["bad@1.0.0", "neighbor@1.0.0"]);

    symlink("../neighbor@1.0.0", bad.join("out")).unwrap();
    let index = lab.boot();
    assert_eq!(names(&index), ["neighbor@1.0.0"]);
    let served = lab.serve(index);
    assert_eq!(served.get("/bad/").await.0, StatusCode::NOT_FOUND);
    assert_eq!(served.get("/neighbor/").await.0, StatusCode::OK);

    let strict = load_manifests_from_roots(&[], None, std::slice::from_ref(&lab.apps))
        .expect_err("the strict load accepted the version");
    lab.wasm("newcomer");
    for dry_run in [true, false] {
        let error = rescan_workers_and_prewarm(&served.index, &served.pool, dry_run)
            .await
            .unwrap_err();
        for error in [&strict, &error] {
            assert_eq!(error.code, CODE);
            assert!(error.message.contains("bad@1.0.0"), "{error}");
            assert!(error.message.contains("\"out\""), "{error}");
            assert!(!error.message.contains("neighbor"), "{error}");
        }
        assert_eq!(names(&served.index), ["neighbor@1.0.0"]);
    }

    fs::remove_file(bad.join("out")).unwrap();
    rescan_workers_and_prewarm(&served.index, &served.pool, false)
        .await
        .unwrap();
    assert_eq!(
        names(&served.index),
        ["bad@1.0.0", "neighbor@1.0.0", "newcomer@1.0.0"]
    );
}

// [E2] A refused directory does not own its `name@version`, as one with an
// invalid manifest does not: a healthy copy loads.
#[test]
fn a_refused_directory_does_not_hold_its_version() {
    let lab = Lab::new();
    let bad = lab.wasm("app");
    symlink("..", bad.join("out")).unwrap();
    let copy = lab.app(
        "copy",
        "name: app\nversion: 1.0.0\nentrypoint: index.wat\nkind: wasm\n",
        &[("index.wat", WAT)],
    );
    let index = lab.boot();
    assert_eq!(names(&index), ["app@1.0.0"]);
    assert_eq!(index.worker_refs()[0].dir, copy);
}

// [E4] The version directory of the operator is itself a link.
#[tokio::test]
async fn a_version_reached_through_a_link_is_served() {
    let lab = Lab::new();
    let store = lab.tmp.path().join("store");
    let real = write_app(
        &store,
        "linked",
        "name: linked\nversion: 1.0.0\nentrypoint: index.wat\nkind: wasm\n",
        &[("index.wat", WAT)],
    );
    symlink(&real, lab.apps.join("linked")).unwrap();
    symlink(lab.apps.join("linked/index.wat"), real.join("in")).unwrap();
    let served = lab.serve(lab.boot());
    assert_eq!(served.get("/linked/").await.0, StatusCode::OK);
}

// [E6] `bun install` in `workers/` links `workers/core/<app>/node_modules` to
// the workspace. The bundled core apps still load and are served; an overlay,
// which lives on the volume, is checked.
#[tokio::test]
async fn the_node_modules_of_a_bundled_core_app_do_not_stop_it() {
    let lab = Lab::new();
    let (core, overlay) = (lab.tmp.path().join("core"), lab.tmp.path().join("overlay"));
    fs::create_dir(lab.tmp.path().join("ui")).unwrap();
    fs::create_dir(&overlay).unwrap();
    let plant = |root: &Path, version: &str| {
        let dir = write_app(
            root,
            "cpanel",
            &format!("name: cpanel\nversion: {version}\nentrypoint: index.html\nkind: spa\n"),
            &[("index.html", "<html>console</html>")],
        );
        fs::create_dir_all(dir.join("node_modules/@edger")).unwrap();
        symlink("../../../../ui", dir.join("node_modules/@edger/ui")).unwrap();
    };
    plant(&core, "1.0.0");
    let load = || {
        load_manifests_at_boot(
            std::slice::from_ref(&core),
            Some(&overlay),
            std::slice::from_ref(&lab.apps),
            ReservedHosts::default(),
        )
        .unwrap()
    };
    let served = lab.serve(load());
    let (status, body) = served.get("/cpanel/").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    rescan_workers_and_prewarm(&served.index, &served.pool, false)
        .await
        .unwrap();

    plant(&overlay, "2.0.0");
    assert_eq!(names(&load()), ["cpanel@1.0.0"]);
}

// [E1] [lifetime] With the real runtime: a live process goes on, and the next
// one is refused until the link is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real deno (EDGER_DENO_BIN)"]
async fn a_real_process_is_not_replaced_while_the_link_is_there() {
    std::env::var("EDGER_DENO_BIN").expect("EDGER_DENO_BIN is required");
    let lab = Lab::new();
    for name in ["app", "neighbor"] {
        lab.app(
            name,
            &format!("name: {name}\nversion: 1.0.0\nentrypoint: index.ts\nkind: fetch\nttl: 5m\n"),
            &[
                (
                    "index.ts",
                    "import { text } from './text.ts';\nDeno.serve(() => new Response(text));",
                ),
                ("text.ts", "export const text = 'hello';"),
            ],
        );
    }
    symlink("text.ts", lab.apps.join("app/in.ts")).unwrap();
    let served = lab.serve(lab.boot());
    let hello = (StatusCode::OK, "hello".to_string());
    assert_eq!(served.get("/app/").await, hello);

    let link = lab.apps.join("app/out.ts");
    symlink("../neighbor/text.ts", &link).unwrap();
    assert_eq!(served.get("/app/").await, hello);
    assert_eq!(served.pool.recycle_worker("app", Some("1.0.0")).await, 1);
    served.assert_refused("/app/", "app@1.0.0", "out.ts").await;
    assert_eq!(served.get("/neighbor/").await, hello);

    fs::remove_file(link).unwrap();
    assert_eq!(served.get("/app/").await, hello);
}
