//! EDG-41: a version directory with 30,000 directories one inside the other
//! never ends the process. Each walk runs on a thread of the tokio runtime, as
//! in the server: a stack overflow there aborts this whole binary. The stack here
//! is a quarter of the one of the server, because a path ends these walks at
//! about 2,000 levels, which a recursive one passes by a small margin.

#![cfg(all(unix, any(feature = "deno", feature = "multiproc")))]

#[path = "../../edger-orchestrator/tests/support/deep_tree.rs"]
mod deep_tree;

use std::fs;
use std::path::{Path, PathBuf};

use deep_tree::Chain;
use edger_core::{parse_worker_config, ExecutionKind, WorkerManifest};

const LEVELS: usize = 30_000;

fn on_a_runtime_thread<T: Send + 'static>(
    prepare: impl FnOnce(&Path),
    walk: impl FnOnce(PathBuf) -> T + Send + 'static,
) -> T {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().canonicalize().unwrap().join("app");
    fs::create_dir(&app).unwrap();
    let _chain = Chain::new(&app, LEVELS);
    prepare(&app);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_stack_size(512 * 1024)
        .build()
        .unwrap();
    runtime
        .block_on(runtime.spawn(async move { walk(app) }))
        .unwrap()
}

#[test]
fn the_check_of_links_refuses_a_tree_that_no_path_reaches() {
    let error =
        on_a_runtime_thread(|_| {}, |app| edger_isolation::refuse_outside_links(&app)).unwrap_err();
    assert_eq!(error.code, "WORKER_SYMLINK_OUTSIDE");
}

// What no path reaches does not count, and the other files do.
#[test]
fn the_key_of_the_bundle_cache_goes_on_after_a_deep_tree() {
    const NO_FILES: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let key = on_a_runtime_thread(
        |app| fs::write(app.join("index.ts"), "").unwrap(),
        |app| edger_isolation::fingerprint_worker_dir(&app),
    )
    .unwrap();
    assert_ne!(key, NO_FILES);
}

// The pre-compression skips what it cannot read, and goes on.
#[test]
fn the_pre_compression_goes_on_after_a_deep_tree() {
    let outcome = on_a_runtime_thread(
        |app| {
            fs::create_dir(app.join("assets")).unwrap();
            let script = "const answer = 42;\n".repeat(500);
            fs::write(app.join("assets/index-B1c2D3e4.js"), script).unwrap();
        },
        |app| {
            edger_isolation::precompress::precompress_worker_assets(
                &app,
                &ExecutionKind::StaticSpa { inject_base: true },
                &parse_worker_config(&WorkerManifest::default()),
                1024 * 1024,
            )
        },
    );
    assert_eq!(outcome.eligible_files, 1);
}
