//! EDG-43: what an app writes on its console outlives EdgeR.
//!
//! The real `edger` binary with real Deno, started twice on one volume.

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
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::Value;

const ROOT_KEY: &str = "edg43-local-root";

const INDEX_TS: &str = r#"Deno.serve((req) => {
  const url = new URL(req.url);
  const times = Number(url.searchParams.get("times") ?? "1");
  for (let i = 0; i < times; i++) console.log(`${url.searchParams.get("say")} ${i}`);
  return new Response("ok");
});
"#;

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
    fn start(root: &Path, persist: &str) -> Self {
        let deno = std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into());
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
            .env("EDGER_CONSOLE_LOGS_PERSIST", persist)
            .env("EDGER_DENO_BIN", &deno)
            .env("EDGER_CRON_ENABLED", "false")
            .stdin(Stdio::null());
        let log = root.join("edger.log");
        let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(60));
        Self { child, port }
    }

    /// As a restart of the container does it.
    fn stop(mut self) {
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        let deadline = Instant::now() + Duration::from_secs(40);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "edger did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    async fn get(&self, client: &Client, path: &str) -> (u16, String) {
        let answer = client
            .get(format!("http://127.0.0.1:{}{path}", self.port.number()))
            .bearer_auth(ROOT_KEY)
            .send()
            .await
            .unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    async fn json(&self, client: &Client, path: &str) -> Value {
        let (status, body) = self.get(client, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        serde_json::from_str(&body).unwrap()
    }

    /// The saved lines, once `expected` is one of them.
    async fn saved(&self, client: &Client, query: &str, expected: &str) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let page = self
                .json(client, &format!("/api/admin/observability/output?{query}"))
                .await;
            assert_eq!(page["enabled"], true);
            let lines: Vec<String> = page["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| line["message"].as_str().unwrap().to_string())
                .collect();
            if lines.iter().any(|line| line == expected) {
                return lines;
            }
            assert!(Instant::now() < deadline, "{expected} is not in {lines:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn install(root: &Path, name: &str) {
    let dir = root.join("apps").join(format!("{name}@1.0.0"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!(
            "name: {name}\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\nallowNet: []\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("index.ts"), INDEX_TS).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real Deno: run with EDGER_DENO_BIN"]
async fn the_console_of_an_app_outlives_a_restart_and_a_noisy_neighbour() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for dir in ["core", "overlay", "home"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    install(root, "quiet");
    install(root, "noisy");
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();

    let edger = Edger::start(root, "on");
    let session = edger.json(&client, "/api/admin/session").await;
    assert_eq!(session["savedOutputEnabled"], true);
    edger.get(&client, "/quiet/?say=payment-refused").await;
    edger
        .saved(&client, "worker=quiet", "payment-refused 0")
        .await;
    for _ in 0..5 {
        edger.get(&client, "/noisy/?say=noise&times=500").await;
    }
    edger.saved(&client, "worker=noisy", "noise 0").await;
    let metrics = edger.get(&client, "/metrics").await.1;
    assert!(
        metrics.contains("edger_saved_output_lost_lines_total 0"),
        "{metrics}"
    );
    edger.stop();

    // The memory of the first one is gone, and its lines are not.
    let edger = Edger::start(root, "on");
    let events = edger
        .get(&client, "/api/admin/observability/events?worker=quiet")
        .await;
    assert!(!events.1.contains("payment-refused"));
    let query = "worker=quiet&version=1.0.0&search=PAYMENT";
    let lines = edger.saved(&client, query, "payment-refused 0").await;
    assert_eq!(lines, ["payment-refused 0"]);
    edger.stop();

    // Off, nothing is read and nothing is removed.
    let edger = Edger::start(root, "off");
    let page = edger
        .json(&client, "/api/admin/observability/output?worker=quiet")
        .await;
    assert_eq!(page["enabled"], false);
    assert_eq!(page["lines"], serde_json::json!([]));
    assert!(root.join("apps/.edger/console-logs").is_dir());
}
