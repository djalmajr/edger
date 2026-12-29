//! EDG-64: a known secret value never reaches EdgeR surfaces.
//!
//! The real `edger` binary with real Deno. An app declares `CANARY`,
//! writes it to the console and throws it in an error. After the first
//! visit the value is known, and it must not appear in the process log,
//! the events API, the live tail, the state export, the recent errors
//! or the error answer — while the rest of the message does. Rotation
//! plus recycle keeps the old value redacted too.
//!
//! Canaries are fake test values. Failure messages name only lengths
//! and the expected markers, never the canary.

#![cfg(unix)]

#[path = "support/clean_env.rs"]
mod clean_env;
use clean_env::CleanEnv;
#[path = "support/edger_port.rs"]
mod edger_port;
use edger_port::Port;

use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::Value;

const ROOT_KEY: &str = "edg64-local-root";
const FIRST: &str = "edg64-canary-first-9f27";
const SECOND: &str = "edg64-canary-second-41bc";
const APP: &str = "leaky";

const INDEX_TS: &str = r#"Deno.serve((req) => {
  const secret = Deno.env.get("CANARY") ?? "ABSENT";
  if (new URL(req.url).pathname.endsWith("/boom")) {
    throw new Error(`boom ${secret} marker`);
  }
  if (new URL(req.url).pathname.endsWith("/die")) {
    console.log(`dying ${secret} tail`);
    Deno.exit(1);
  }
  console.log(`canary-line ${secret} tail`);
  return new Response("ok");
});
"#;

struct Edger {
    child: Child,
    port: Port,
    log: std::path::PathBuf,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}

async fn wait_ready(client: &Client, edger: &Edger) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(response) = client
            .get(format!("http://127.0.0.1:{}/ready", edger.port.number()))
            .send()
            .await
        {
            if response.status().is_success() {
                return;
            }
        }
        assert!(Instant::now() < deadline, "edger did not become ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn call(
    client: &Client,
    edger: &Edger,
    method: reqwest::Method,
    path: &str,
    json: Option<Value>,
) -> (u16, Vec<u8>) {
    let mut request = client
        .request(
            method,
            format!("http://127.0.0.1:{}{path}", edger.port.number()),
        )
        .bearer_auth(ROOT_KEY);
    if let Some(body) = json {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.bytes().await.unwrap().to_vec())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

async fn put_secret(client: &Client, edger: &Edger, value: &str) {
    let (status, body) = call(
        client,
        edger,
        reqwest::Method::PUT,
        &format!("/api/admin/workers/{APP}/secrets/CANARY"),
        Some(serde_json::json!({ "value": value })),
    )
    .await;
    assert_eq!(status, 200, "secret write: {}", text(&body));
}

async fn recycle(client: &Client, edger: &Edger) {
    let (status, body) = call(
        client,
        edger,
        reqwest::Method::POST,
        &format!("/api/admin/workers/{APP}/recycle?version=1.0.0"),
        None,
    )
    .await;
    assert_eq!(status, 200, "recycle: {}", text(&body));
}

async fn visit(client: &Client, edger: &Edger, path: &str) -> (u16, String) {
    let (status, body) = call(
        client,
        edger,
        reqwest::Method::GET,
        &format!("/{APP}{path}"),
        None,
    )
    .await;
    (status, text(&body))
}

fn log_text(edger: &Edger) -> String {
    fs::read_to_string(&edger.log).unwrap_or_default()
}

async fn events_contain(client: &Client, edger: &Edger, needle: &str) -> bool {
    let (_, body) = call(
        client,
        edger,
        reqwest::Method::GET,
        &format!("/api/admin/observability/events?worker={APP}&limit=200"),
        None,
    )
    .await;
    text(&body).contains(needle)
}

async fn wait_events(client: &Client, edger: &Edger, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if events_contain(client, edger, needle).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("event {needle:?} never arrived");
}

fn assert_absent(haystack: &str, canary: &str, surface: &str) {
    assert!(
        !haystack.contains(canary),
        "canary leaked to {surface} ({} bytes)",
        haystack.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real Deno: run with EDGER_DENO_BIN"]
async fn a_known_canary_stays_out_of_every_edger_surface() {
    let root = tempfile::tempdir().unwrap();
    let apps = root.path().join("apps");
    let app_dir = apps.join(format!("{APP}@1.0.0"));
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(
        app_dir.join("manifest.yaml"),
        format!(
            "name: {APP}\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\nsecrets:\n  - CANARY\n"
        ),
    )
    .unwrap();
    fs::write(app_dir.join("index.ts"), INDEX_TS).unwrap();
    for dir in ["core", "overlay", "home"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    let deno = std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into());
    let log = root.path().join("edger.log");
    let mut port = Port::free();
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", root.path().join("home"))
        .env("TMPDIR", root.path())
        .env("ROOT_API_KEY", ROOT_KEY)
        .env("EDGER_BIND", "127.0.0.1")
        .env("RUNTIME_WORKER_DIRS", &apps)
        .env("EDGER_CORE_WORKER_DIR", root.path().join("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", root.path().join("overlay"))
        .env("EDGER_API_KEYS_DB", root.path().join("keys.db"))
        .env("EDGER_APP_SECRETS_DB", root.path().join("app-secrets.db"))
        .env("EDGER_SECRETS_KEY_FILE", {
            let key = root.path().join("secrets.key");
            fs::write(&key, [3u8; 32]).unwrap();
            key
        })
        .env("EDGER_DENO_BIN", &deno)
        .env("EDGER_CRON_ENABLED", "false")
        .stdin(Stdio::null());
    let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(60));
    let edger = Edger {
        child,
        port,
        log: log.clone(),
    };
    let client = client();
    wait_ready(&client, &edger).await;

    put_secret(&client, &edger, FIRST).await;
    assert_eq!(visit(&client, &edger, "/").await.0, 200);
    // The error answer keeps the rest of the message, not the value.
    let (status, boom) = visit(&client, &edger, "/boom").await;
    assert_eq!(status, 500, "{boom}");
    assert_absent(&boom, FIRST, "error answer");

    wait_events(&client, &edger, "canary-line").await;
    wait_events(&client, &edger, "marker").await;
    let (_, events) = call(
        &client,
        &edger,
        reqwest::Method::GET,
        &format!("/api/admin/observability/events?worker={APP}&limit=200"),
        None,
    )
    .await;
    let events_text = text(&events);
    assert_absent(&events_text, FIRST, "events API");
    assert!(events_text.contains("[redacted]"), "{events_text}");
    assert!(events_text.contains("canary-line"), "{events_text}");
    // The handler error reached the console as well: its rest survives,
    // the value does not.
    assert!(
        events_text.contains("boom") && events_text.contains("marker"),
        "{events_text}"
    );

    // Live tail: the console event arrives redacted.
    let mut stream = client
        .get(format!(
            "http://127.0.0.1:{}/api/admin/observability/events/stream?worker={APP}",
            edger.port.number()
        ))
        .bearer_auth(ROOT_KEY)
        .send()
        .await
        .unwrap();
    assert!(stream.status().is_success());
    let mut tail = String::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !tail.contains("canary-line") {
        assert!(
            Instant::now() < deadline,
            "live tail never showed the console event"
        );
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.chunk())
            .await
            .expect("tail chunk")
            .expect("tail chunk ok")
            .expect("tail chunk bytes");
        tail.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert_absent(&tail, FIRST, "live tail");
    assert!(tail.contains("[redacted]"), "{tail}");

    // A process death is an isolation error: it lands in recent errors.
    assert_eq!(visit(&client, &edger, "/die").await.0, 500);
    let (_, recent) = call(
        &client,
        &edger,
        reqwest::Method::GET,
        &format!("/api/admin/workers/{APP}/errors"),
        None,
    )
    .await;
    let recent_text = text(&recent);
    assert_absent(&recent_text, FIRST, "recent errors");
    assert!(recent_text.contains("WORKER_ERROR"), "{recent_text}");

    let (_, export) = call(
        &client,
        &edger,
        reqwest::Method::GET,
        "/api/admin/state/export",
        None,
    )
    .await;
    assert_absent(&text(&export), FIRST, "state export");

    // Rotation + recycle: the old value is still known, the new one too.
    put_secret(&client, &edger, SECOND).await;
    recycle(&client, &edger).await;
    assert_eq!(visit(&client, &edger, "/").await.0, 200);
    let (status, boom) = visit(&client, &edger, "/boom").await;
    assert_eq!(status, 500, "{boom}");
    assert_absent(&boom, FIRST, "error answer after rotation");
    assert_absent(&boom, SECOND, "error answer after rotation");

    // Give the console and the log a moment to catch up.
    wait_events(&client, &edger, "[redacted]").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = log_text(&edger);
    assert_absent(&log, FIRST, "process log");
    assert_absent(&log, SECOND, "process log");
    assert!(
        log.contains("[redacted]"),
        "log has no redaction: {}",
        log.len()
    );
}
