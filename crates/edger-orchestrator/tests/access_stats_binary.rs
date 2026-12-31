//! EDG-218 F1: the access statistics are gated by `EDGER_ACCESS_STATS` alone.
//!
//! The real `edger` binary with the console-log capture off (`EDGER_CONSOLE_
//! LOGS_ENABLED=false`): the visits still count, the report answers `enabled:
//! true`, and the console report stays off. The integration suite builds
//! `ServerState` and calls `set_access_stats` directly, so only a test of the
//! binary sees the gate at boot. A static SPA stands for the app: no Deno.

#![cfg(unix)]

#[path = "support/clean_env.rs"]
mod clean_env;
use clean_env::CleanEnv;
#[path = "support/edger_port.rs"]
mod edger_port;
use edger_port::Port;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;

const ROOT_KEY: &str = "edg218-local-root";

struct Edger {
    child: Child,
    port: Port,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    fn start(root: &Path) -> Self {
        let mut port = Port::free();
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        command
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", root.join("home"))
            .env("TMPDIR", root)
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("RUNTIME_WORKER_DIRS", root.join("apps"))
            .env("EDGER_CORE_WORKER_DIR", root.join("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", root.join("overlay"))
            .env("EDGER_API_KEYS_DB", root.join("keys.db"))
            .env("EDGER_CONSOLE_LOGS_ENABLED", "false")
            .env("EDGER_CRON_ENABLED", "false")
            .stdin(Stdio::null());
        let log = root.join("edger.log");
        let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(60));
        Self { child, port }
    }

    async fn json(&self, client: &Client, path: &str) -> (u16, Value) {
        let answer = client
            .get(format!("http://127.0.0.1:{}{path}", self.port.number()))
            .bearer_auth(ROOT_KEY)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let body = answer.text().await.unwrap();
        (
            status,
            serde_json::from_str(&body)
                .unwrap_or_else(|e| panic!("{path} answered {status}: {body} ({e})")),
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_visits_are_counted_with_the_console_capture_off() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for dir in ["apps", "core", "overlay", "home"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let app = root.join("apps").join("spa-app@1.0.0");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("manifest.yaml"),
        "name: spa-app\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: spa\n",
    )
    .unwrap();
    fs::write(
        app.join("index.html"),
        "<!doctype html><html><body>hello</body></html>",
    )
    .unwrap();

    let edger = Edger::start(root);
    let client = Client::new();

    // One visit to the app: no credential of the control plane, the SPA
    // answers it.
    let answer = client
        .get(format!("http://127.0.0.1:{}/spa-app/", edger.port.number()))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    drop(answer.text().await.unwrap());

    // The statistics are on with the default `EDGER_ACCESS_STATS`: the
    // console option does not reach them (F1).
    let (status, report) = edger
        .json(&client, "/api/admin/observability/access?range=24h")
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        report["enabled"], true,
        "access statistics follow their own option: {report}"
    );
    assert_eq!(report["totals"]["requests"], 1, "{report}");

    // The file on the volume proves the writer of the binary is real.
    assert!(
        root.join("apps/.edger/access-stats.db").exists(),
        "the writer wrote to the volume"
    );

    // And the console capture stayed where its option puts it.
    let (status, console) = edger
        .json(&client, "/api/admin/observability/output?worker=spa-app")
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        console["enabled"], false,
        "the console capture is still off: {console}"
    );
}
