//! EDG-106: a version directory with a symbolic link that leaves it starts
//! nothing, on every path that reads it. No test here needs `deno`: the refusal
//! comes before the executable is looked up.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use edger_core::{parse_worker_config, SerializedRequest, WorkerConfig, WorkerManifest};
use edger_isolation::static_spa::serve_static_spa;
use edger_isolation::{refuse_outside_links, try_serve_fullstack_asset};

#[cfg(feature = "deno")]
#[path = "support/test_script.rs"]
mod test_script;

const CODE: &str = "WORKER_SYMLINK_OUTSIDE";
const OUTSIDE_TEXT: &str = "text of another app";

/// `<tmp>/app` (the version) next to `<tmp>/app-2` (another app).
struct Lab {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    app: PathBuf,
}

fn lab() -> Lab {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let app = base.join("app");
    fs::create_dir_all(app.join("sub/deep")).unwrap();
    fs::write(
        app.join("index.ts"),
        "Deno.serve(() => new Response('ok'));",
    )
    .unwrap();
    fs::write(app.join("sub/inside.txt"), "inside").unwrap();
    fs::create_dir(base.join("app-2")).unwrap();
    fs::write(base.join("app-2/index.ts"), OUTSIDE_TEXT).unwrap();
    Lab {
        _tmp: tmp,
        base,
        app,
    }
}

fn request(uri: &str) -> SerializedRequest {
    SerializedRequest {
        method: "GET".into(),
        uri: uri.into(),
        headers: vec![],
        body: None,
        request_id: "outside-links".into(),
        base_href: None,
    }
}

fn config(dir: &Path, entrypoint: &str) -> WorkerConfig {
    let mut config = parse_worker_config(&WorkerManifest {
        name: "app".into(),
        entrypoint: Some(entrypoint.into()),
        ..WorkerManifest::default()
    });
    config.worker_dir = Some(dir.to_path_buf());
    config
}

/// The refusal names `link`, as escaped text, and never the destination.
#[track_caller]
fn assert_refused(error: &edger_core::IsolationError, link: &str) {
    assert_eq!(error.code, CODE, "{error}");
    assert!(error.message.contains(&format!("{link:?}")), "{error}");
    assert!(!error.message.contains("app-2"), "{error}");
}

#[test]
fn a_link_that_ends_outside_is_refused() {
    type Plant = fn(&Lab);
    let cases: [(&str, &str, Plant); 9] = [
        ("absolute", "out", |lab| {
            symlink(lab.base.join("app-2/index.ts"), lab.app.join("out")).unwrap()
        }),
        ("relative", "out", |lab| {
            symlink("../app-2/index.ts", lab.app.join("out")).unwrap()
        }),
        ("below a directory", "sub/deep/out", |lab| {
            symlink("../../../app-2/index.ts", lab.app.join("sub/deep/out")).unwrap()
        }),
        ("to a directory", "out", |lab| {
            symlink("../app-2", lab.app.join("out")).unwrap()
        }),
        ("to the parent of the version", "out", |lab| {
            symlink("..", lab.app.join("out")).unwrap()
        }),
        ("name with the version as prefix", "out", |lab| {
            symlink(lab.base.join("app-2"), lab.app.join("out")).unwrap()
        }),
        ("broken", "out", |lab| {
            symlink("../app-2/not-yet", lab.app.join("out")).unwrap()
        }),
        ("broken, back through a missing part", "out", |lab| {
            symlink("missing/../../app-2/x", lab.app.join("out")).unwrap()
        }),
        ("cycle that passes outside", "out", |lab| {
            symlink(lab.base.join("app-2/back"), lab.app.join("out")).unwrap();
            symlink(lab.app.join("out"), lab.base.join("app-2/back")).unwrap();
        }),
    ];
    for (case, link, plant) in cases {
        let lab = lab();
        refuse_outside_links(&lab.app).unwrap_or_else(|error| panic!("{case}: {error}"));
        plant(&lab);
        let error = refuse_outside_links(&lab.app).expect_err(case);
        assert_refused(&error, link);
    }
}

/// `a -> b -> outside`: whichever of the two is found first is named.
#[test]
fn a_chain_that_ends_outside_is_refused() {
    let lab = lab();
    symlink("b", lab.app.join("a")).unwrap();
    symlink("../app-2/index.ts", lab.app.join("b")).unwrap();
    let error = refuse_outside_links(&lab.app).unwrap_err();
    assert_eq!(error.code, CODE);
    assert!(!error.message.contains("app-2"), "{error}");
}

#[test]
fn a_link_that_ends_inside_is_accepted() {
    let lab = lab();
    let link = |target: &str, name: &str| symlink(target, lab.app.join(name)).unwrap();
    link("sub/inside.txt", "relative");
    link("../index.ts", "sub/up");
    link("relative", "chain");
    link("chain", "longer-chain");
    link("sub", "directory");
    link("directory/deep/../inside.txt", "through-a-link");
    link(".", "itself");
    link("not-yet", "broken");
    link("missing/../sub", "broken-with-parent");
    link("index.ts/x", "through-a-file");
    link("cycle-b", "cycle-a");
    link("cycle-a", "cycle-b");
    link("../app/index.ts", "out-and-back");
    symlink(lab.app.join("index.ts"), lab.app.join("absolute")).unwrap();
    refuse_outside_links(&lab.app).unwrap();
}

/// The operator reaches the version through a link, and absolute links written
/// with either name stay inside.
#[test]
fn the_version_directory_can_be_reached_through_a_link() {
    let lab = lab();
    let alias = lab.base.join("current");
    symlink("app", &alias).unwrap();
    symlink(alias.join("index.ts"), lab.app.join("by-alias")).unwrap();
    symlink(lab.app.join("index.ts"), lab.app.join("by-name")).unwrap();
    refuse_outside_links(&alias).unwrap();
    refuse_outside_links(&lab.app).unwrap();

    symlink("../app-2", lab.app.join("out")).unwrap();
    assert_refused(&refuse_outside_links(&alias).unwrap_err(), "out");
}

/// The directories EdgeR creates in the version are walked like any other.
#[test]
fn the_directories_of_edger_hide_nothing() {
    for dir in [
        ".edger-bundle-cache",
        ".edger-bundle-cache/key",
        ".edger-bundle-x",
        ".edger-bridge-x",
        "node_modules/.bin",
    ] {
        let lab = lab();
        fs::create_dir_all(lab.app.join(dir)).unwrap();
        refuse_outside_links(&lab.app).unwrap();
        let out = format!("{dir}/out");
        symlink(lab.base.join("app-2/index.ts"), lab.app.join(&out)).unwrap();
        assert_refused(&refuse_outside_links(&lab.app).unwrap_err(), &out);
    }
    let lab = lab();
    symlink("../app-2", lab.app.join(".edger-bundle-cache")).unwrap();
    assert_refused(
        &refuse_outside_links(&lab.app).unwrap_err(),
        ".edger-bundle-cache",
    );
}

#[test]
fn a_name_that_is_not_text_is_escaped() {
    let lab = lab();
    let name = OsStr::from_bytes(b"a\xff\nb");
    symlink("sub", lab.app.join(name)).unwrap();
    refuse_outside_links(&lab.app).unwrap();
    fs::remove_file(lab.app.join(name)).unwrap();
    symlink("../app-2", lab.app.join(name)).unwrap();
    let error = refuse_outside_links(&lab.app).unwrap_err();
    assert_eq!(error.code, CODE);
    assert!(error.message.contains(r#""a\xFF\nb""#), "{error}");
}

/// Skipped for root, who reads every directory.
#[test]
fn a_directory_that_cannot_be_read_is_refused() {
    let lab = lab();
    let closed = lab.app.join("sub/deep");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&closed).is_ok();
    let result = refuse_outside_links(&lab.app);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return;
    }
    let error = result.unwrap_err();
    assert_eq!(error.code, CODE);
    assert!(error.message.contains("\"sub/deep\""), "{error}");
}

/// 1000 levels, 5000 links and a chain longer than any system follows.
#[test]
fn a_deep_tree_with_many_links_ends() {
    let lab = lab();
    let mut deep = lab.app.clone();
    for _ in 0..1000 {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    for i in 0..5000 {
        symlink(format!("l{}", i + 1), lab.app.join(format!("l{i}"))).unwrap();
    }
    let started = std::time::Instant::now();
    refuse_outside_links(&lab.app).unwrap();
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    symlink(lab.base.join("app-2"), deep.join("out")).unwrap();
    assert_eq!(refuse_outside_links(&lab.app).unwrap_err().code, CODE);
}

#[test]
fn a_static_app_refuses_the_file_and_serves_the_others() {
    let lab = lab();
    fs::write(lab.app.join("index.html"), "<html>home</html>").unwrap();
    symlink("../app-2/index.ts", lab.app.join("out.txt")).unwrap();
    symlink("../app-2", lab.app.join("dir")).unwrap();
    symlink("../app-2/not-yet", lab.app.join("broken.txt")).unwrap();
    symlink("sub/inside.txt", lab.app.join("in.txt")).unwrap();
    symlink("sub", lab.app.join("in-dir")).unwrap();
    let config = config(&lab.app, "index.html");
    let body = |uri: &str| {
        let response = serve_static_spa(uri, None, &config).unwrap();
        String::from_utf8(response.body.unwrap().to_vec()).unwrap()
    };

    assert_refused(
        &serve_static_spa("/out.txt", None, &config).unwrap_err(),
        "out.txt",
    );
    assert_refused(
        &serve_static_spa("/dir/index.ts", None, &config).unwrap_err(),
        "dir",
    );
    assert_refused(
        &serve_static_spa("/broken.txt", None, &config).unwrap_err(),
        "broken.txt",
    );
    assert_eq!(body("/in.txt"), "inside");
    assert_eq!(body("/in-dir/inside.txt"), "inside");
    assert_eq!(body("/"), "<html>home</html>");
    // Client routes that name no file, one of them longer than a file name.
    assert_eq!(body("/orders/42"), "<html>home</html>");
    assert_eq!(body(&format!("/{}", "x".repeat(400))), "<html>home</html>");
}

#[test]
fn a_static_entrypoint_that_leaves_is_refused() {
    let lab = lab();
    symlink("../app-2/index.ts", lab.app.join("index.html")).unwrap();
    let error = serve_static_spa("/", None, &config(&lab.app, "index.html")).unwrap_err();
    assert_refused(&error, "index.html");
}

fn fullstack(dir: &Path, manifest: serde_json::Value) -> WorkerConfig {
    let manifest: WorkerManifest = serde_json::from_value(manifest).unwrap();
    let mut config = parse_worker_config(&manifest);
    config.worker_dir = Some(dir.to_path_buf());
    config
}

#[test]
fn fullstack_assets_refuse_the_file_and_serve_the_others() {
    for (adapter, extra) in [
        ("tanstack", serde_json::json!({})),
        ("lume", serde_json::json!({"assetPrefixes": ["/"]})),
        (
            "wasm",
            serde_json::json!({"wasmBackend": {"entrypoint": "api.wasm", "apiPrefix": "/api"}}),
        ),
    ] {
        let lab = lab();
        fs::create_dir_all(lab.app.join("client/assets")).unwrap();
        fs::write(lab.app.join("client/index.html"), "<html></html>").unwrap();
        fs::write(lab.app.join("client/assets/a.css"), "body{}").unwrap();
        fs::write(lab.app.join("api.wasm"), "").unwrap();
        symlink(
            "../../../app-2/index.ts",
            lab.app.join("client/assets/out.css"),
        )
        .unwrap();
        symlink("../../app-2/index.ts", lab.app.join("client/out.txt")).unwrap();
        let mut manifest = serde_json::json!({
            "name": "app", "kind": "fullstack", "adapter": adapter,
            "clientDir": "client", "ssrEntrypoint": "index.ts",
        });
        manifest
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        if adapter == "wasm" {
            manifest.as_object_mut().unwrap().remove("ssrEntrypoint");
        }
        let config = fullstack(&lab.app, manifest.clone());
        for (uri, link) in [
            ("/assets/out.css", "client/assets/out.css"),
            ("/out.txt", "client/out.txt"),
        ] {
            let error = try_serve_fullstack_asset(&request(uri), &config)
                .expect_err(&format!("{adapter} {uri}"));
            assert_refused(&error, link);
        }
        let asset = try_serve_fullstack_asset(&request("/assets/a.css"), &config)
            .unwrap()
            .unwrap_or_else(|| panic!("{adapter}: the asset is not served"));
        assert_eq!(asset.status, 200, "{adapter}");

        // The page that answers every client route is one.
        if adapter == "wasm" {
            let index = lab.app.join("client/index.html");
            fs::remove_file(&index).unwrap();
            symlink("../../app-2/index.ts", &index).unwrap();
            let error = try_serve_fullstack_asset(&request("/orders"), &config).unwrap_err();
            assert_refused(&error, "client/index.html");
        }

        // The client directory itself is a link that leaves.
        symlink("../app-2", lab.app.join("moved")).unwrap();
        manifest["clientDir"] = "moved".into();
        let error =
            try_serve_fullstack_asset(&request("/assets/a.css"), &fullstack(&lab.app, manifest))
                .expect_err(adapter);
        assert_refused(&error, "moved");
    }
}

#[cfg(feature = "deno")]
mod bridge {
    use super::test_script::write_script;
    use super::*;
    use edger_isolation::deno::DenoCliRunner;

    /// The fake executable leaves a mark, reads the request to the end (the
    /// bridge writes it to a pipe) and answers the bridge protocol.
    #[test]
    fn the_bridge_starts_no_process() {
        let lab = lab();
        let mark = lab.base.join("started");
        let fake = lab.base.join("fake-deno");
        write_script(
            &fake,
            &format!(
                "#!/bin/sh\necho x >> '{}'\ncat > /dev/null\nprintf '__EDGER_RESPONSE__{{\"status\":200,\"headers\":[],\"body\":null}}\\n'\n",
                mark.display()
            ),
        );
        let runner = DenoCliRunner::new(fake.to_string_lossy().into_owned());
        let config = config(&lab.app, "index.ts");

        symlink("sub/inside.txt", lab.app.join("in")).unwrap();
        let response = runner.execute_fetch(request("/"), &config).unwrap();
        assert_eq!(response.status, 200);
        let started = fs::read(&mark).unwrap();

        // Every request is a new process, so the next one sees the link.
        symlink("../app-2/index.ts", lab.app.join("out")).unwrap();
        let error = runner.execute_fetch(request("/"), &config).unwrap_err();
        assert_refused(&error, "out");
        assert_eq!(fs::read(&mark).unwrap(), started, "a process started");
    }
}

/// The first poll of `call` must give the thread back: the walk of the 3000
/// files is not done on it.
#[cfg(any(feature = "multiproc", feature = "wasm"))]
async fn first_poll_is_pending<T>(call: impl std::future::Future<Output = T>) -> T {
    let mut call = std::pin::pin!(call);
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx))).await;
    assert!(first.is_pending(), "the walk ran on the runtime thread");
    call.await
}

#[cfg(any(feature = "multiproc", feature = "wasm"))]
fn fill(dir: &Path) {
    for i in 0..3000 {
        fs::write(dir.join(format!("f{i}")), "").unwrap();
    }
}

#[cfg(feature = "multiproc")]
mod process {
    use super::*;
    use edger_core::Isolate;
    use edger_isolation::DenoProcessIsolate;

    #[tokio::test(flavor = "current_thread")]
    async fn the_persistent_backend_starts_no_process() {
        let lab = lab();
        fill(&lab.app);
        let config = config(&lab.app, "index.ts");
        let mut isolate =
            DenoProcessIsolate::new().with_per_worker_deno_cache_root(lab.base.join("cache"));

        symlink("../app-2/index.ts", lab.app.join("out")).unwrap();
        let error = first_poll_is_pending(isolate.prepare(&config))
            .await
            .unwrap_err();
        assert_refused(&error, "out");
        for error in [
            isolate.execute_fetch(request("/"), &config).await.err(),
            isolate.execute_routes(request("/"), &config).await.err(),
            isolate
                .execute_fetch_stream(request("/"), &config)
                .await
                .err(),
        ] {
            assert_refused(&error.unwrap(), "out");
        }
        assert!(!lab.base.join("cache").exists(), "the spawn had begun");

        // Without the link the start goes on. A machine without `deno` stops
        // later, with the error of the missing executable.
        fs::remove_file(lab.app.join("out")).unwrap();
        symlink("sub/inside.txt", lab.app.join("in")).unwrap();
        if let Err(error) = isolate.prepare(&config).await {
            assert_ne!(error.code, CODE, "{error}");
        }
        assert!(lab.base.join("cache").exists(), "the spawn did not begin");
    }
}

#[cfg(feature = "wasm")]
mod wasm {
    use super::*;
    use edger_core::Isolate;
    use edger_isolation::WasmIsolate;

    #[tokio::test(flavor = "current_thread")]
    async fn the_wasm_backend_loads_no_module() {
        let lab = lab();
        fill(&lab.app);
        fs::write(lab.app.join("index.wat"), "(module)").unwrap();
        let config = config(&lab.app, "index.wat");

        symlink("../app-2/index.ts", lab.app.join("out")).unwrap();
        let mut isolate = WasmIsolate::from_worker_config(&config);
        let error = first_poll_is_pending(isolate.execute_wasm(request("/"), &config))
            .await
            .unwrap_err();
        assert_refused(&error, "out");

        // Control: the module is loaded and refused for what it lacks.
        fs::remove_file(lab.app.join("out")).unwrap();
        symlink("sub/inside.txt", lab.app.join("in")).unwrap();
        let error = isolate
            .execute_wasm(request("/"), &config)
            .await
            .unwrap_err();
        assert_ne!(error.code, CODE, "{error}");
        assert_ne!(error.code, "WASM_NOT_LOADED", "{error}");
    }
}

/// E5 measurement: `cargo test --release ... -- --ignored --nocapture cost`.
#[test]
#[ignore = "measurement, run by hand in release"]
fn cost_of_the_check_with_20_thousand_files() {
    for links in [0, 2000] {
        let lab = lab();
        for d in 0..1000 {
            let dir = lab.app.join(format!("node_modules/p{}/d{d}", d % 100));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..20 {
                fs::write(dir.join(format!("f{f}.js")), "x").unwrap();
            }
            for l in 0..links / 1000 {
                symlink("f0.js", dir.join(format!("l{l}"))).unwrap();
            }
        }
        let mut times: Vec<_> = (0..50)
            .map(|_| {
                let started = std::time::Instant::now();
                refuse_outside_links(&lab.app).unwrap();
                started.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "20000 files, 1100 directories, {links} links: p50 {:?} p95 {:?} max {:?}",
            times[25], times[47], times[49]
        );
    }
}
