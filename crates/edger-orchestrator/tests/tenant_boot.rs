//! EDG-182: tenant routing is configured by the real binary at boot.

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use edger_port::Port;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::task::JoinHandle;

const ROOT_KEY: &str = "tenant-boot-root";
const IDENTIFY_URL: &str = "http://127.0.0.1:9/v1/identify";

fn fixture() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn prepare(dir: &Path) {
    for name in ["home", "workers", "core", "overlay"] {
        fs::create_dir_all(dir.join(name)).unwrap();
    }
}

fn write_static_app(dir: &Path, with_policy: bool) {
    let app = dir.join("workers/app@1.0.0");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("manifest.yaml"),
        "name: app\nversion: \"1.0.0\"\nentrypoint: index.html\nkind: static\n",
    )
    .unwrap();
    fs::write(app.join("index.html"), "<p>app-page</p>").unwrap();
    if with_policy {
        let routing = dir.join("workers/.edger-routing");
        fs::create_dir_all(&routing).unwrap();
        fs::write(
            routing.join("617070.json"),
            br#"{"name":"app","tenantAccess":{"mode":"allowlist","tenants":["acme"]}}"#,
        )
        .unwrap();
    }
}

fn command(dir: &Path, port: &Port, settings: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir)
        .env("NO_COLOR", "1")
        .env("EDGER_BIND", "127.0.0.1")
        .env("PORT", port.number().to_string())
        .env("RUNTIME_WORKER_DIRS", dir.join("workers"))
        .env("EDGER_CORE_WORKER_DIR", dir.join("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.join("overlay"))
        .env("EDGER_API_KEYS_DB", dir.join("api-keys.db"))
        .env("EDGER_APP_SECRETS_DB", dir.join("app-secrets.db"))
        .env("ROOT_API_KEY", ROOT_KEY)
        .current_dir(dir)
        .stdin(Stdio::null());
    for (name, value) in settings {
        command.env(name, value);
    }
    command
}

struct Edger {
    child: Child,
    port: Port,
    log: PathBuf,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    fn start(dir: &Path, settings: &[(&str, &str)]) -> Self {
        let mut port = Port::free();
        let log = dir.join("edger.log");
        let mut command = command(dir, &port, settings);
        let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(30));
        Self { child, port, log }
    }

    fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.log).unwrap()).into_owned()
    }

    fn request(&self, host: &str, path: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port.number()))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
        )?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(String::from_utf8_lossy(&response).into_owned())
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if self
                .request("edger.example", "/ready")
                .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
            {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("edger exited before readiness ({status}):\n{}", self.log());
            }
            assert!(Instant::now() < deadline, "not ready:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn status(response: &str) -> u16 {
    response
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("not an HTTP response: {response:?}"))
}

#[derive(Clone)]
struct IdentifyState {
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

async fn identify(
    State(state): State<IdentifyState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let hostname = query.get("hostname").cloned().unwrap_or_default();
    state
        .seen
        .lock()
        .unwrap()
        .push((authorization.clone(), hostname.clone()));
    if authorization != "Bearer service-token" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let slug = if hostname == "acme.example" {
        "acme"
    } else {
        "other"
    };
    Json(json!({ "tenantSlug": slug })).into_response()
}

async fn start_identify() -> (String, Arc<Mutex<Vec<(String, String)>>>, JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let state = IdentifyState { seen: seen.clone() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/identify", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/identify", get(identify))
        .with_state(state);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenant_boot_uses_the_file_token_and_enforces_the_allowlist() {
    let dir = fixture();
    prepare(dir.path());
    write_static_app(dir.path(), true);
    let token = dir.path().join("tenant.token");
    fs::write(&token, b"service-token\n").unwrap();
    let (url, seen, task) = start_identify().await;
    let settings = [
        ("EDGER_TENANT_ROUTING_ENABLED", "true"),
        ("EDGER_TENANCIT_IDENTIFY_URL", url.as_str()),
        ("EDGER_TENANCIT_TOKEN_FILE", token.to_str().unwrap()),
    ];
    let mut edger = Edger::start(dir.path(), &settings);
    edger.wait_ready();

    let accepted = edger.request("acme.example", "/app/").unwrap();
    let seen_snapshot = seen.lock().unwrap().clone();
    assert_eq!(status(&accepted), 200, "{accepted}; seen={seen_snapshot:?}");
    assert!(accepted.contains("app-page"), "{accepted}");
    let refused = edger.request("other.example", "/app/").unwrap();
    assert_eq!(status(&refused), 404, "{refused}");
    assert!(refused.contains("TENANT_NOT_FOUND"), "{refused}");

    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&("Bearer service-token".into(), "acme.example".into())));
    assert!(seen.contains(&("Bearer service-token".into(), "other.example".into())));
    task.abort();
    let _ = task.await;
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_failure(dir: &Path, settings: &[(&str, &str)]) -> (ExitStatus, String) {
    let port = Port::free();
    let log = dir.join("edger.log");
    let output = fs::File::create(&log).unwrap();
    let mut command = command(dir, &port, settings);
    command.stdout(output.try_clone().unwrap()).stderr(output);
    let mut child = ChildGuard(command.spawn().unwrap());
    // Only to end the test: a refused configuration ends the program by itself.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            let _ = child.0.wait();
            return (
                status,
                String::from_utf8_lossy(&fs::read(&log).unwrap()).into_owned(),
            );
        }
        if Instant::now() >= deadline {
            let _ = child.0.kill();
            let _ = child.0.wait();
            panic!(
                "edger did not reject the configuration:\n{}",
                String::from_utf8_lossy(&fs::read(&log).unwrap())
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn invalid_tenant_configuration_fails_boot_with_a_specific_message() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        NoUrl,
        NoTokenFile,
        BadUrl,
        MissingFile,
        EmptyToken,
        BadFlag,
    }

    for case in [
        Case::NoUrl,
        Case::NoTokenFile,
        Case::BadUrl,
        Case::MissingFile,
        Case::EmptyToken,
        Case::BadFlag,
    ] {
        let dir = fixture();
        prepare(dir.path());
        let token = dir.path().join("tenant.token");
        fs::write(&token, b"service-token\n").unwrap();
        let missing = dir.path().join("missing.token");
        let flag = if matches!(case, Case::BadFlag) {
            "perhaps"
        } else {
            "true"
        };
        let mut settings = vec![("EDGER_TENANT_ROUTING_ENABLED", flag)];
        let needle = match case {
            Case::NoUrl => {
                settings.push(("EDGER_TENANCIT_TOKEN_FILE", token.to_str().unwrap()));
                "EDGER_TENANCIT_IDENTIFY_URL"
            }
            Case::NoTokenFile => {
                settings.push(("EDGER_TENANCIT_IDENTIFY_URL", IDENTIFY_URL));
                "EDGER_TENANCIT_TOKEN_FILE"
            }
            Case::BadUrl => {
                settings.push(("EDGER_TENANCIT_IDENTIFY_URL", "not a url"));
                settings.push(("EDGER_TENANCIT_TOKEN_FILE", token.to_str().unwrap()));
                "invalid Tenancit identify URL"
            }
            Case::MissingFile => {
                settings.push(("EDGER_TENANCIT_IDENTIFY_URL", IDENTIFY_URL));
                settings.push(("EDGER_TENANCIT_TOKEN_FILE", missing.to_str().unwrap()));
                "cannot read Tenancit token file"
            }
            Case::EmptyToken => {
                fs::write(&token, b"\n").unwrap();
                settings.push(("EDGER_TENANCIT_IDENTIFY_URL", IDENTIFY_URL));
                settings.push(("EDGER_TENANCIT_TOKEN_FILE", token.to_str().unwrap()));
                "invalid Tenancit API client token"
            }
            Case::BadFlag => "EDGER_TENANT_ROUTING_ENABLED must be true or false",
        };
        let (status, log) = run_failure(dir.path(), &settings);
        assert!(!status.success(), "{case:?}: {log}");
        assert!(log.contains(needle), "{case:?}: {log}");
        assert!(!log.contains("service-token"), "{case:?}: {log}");
    }
}

#[test]
fn disabled_tenant_routing_boots_without_url_or_token() {
    let dir = fixture();
    prepare(dir.path());
    write_static_app(dir.path(), false);
    let mut edger = Edger::start(dir.path(), &[("EDGER_TENANT_ROUTING_ENABLED", "false")]);
    edger.wait_ready();
}
