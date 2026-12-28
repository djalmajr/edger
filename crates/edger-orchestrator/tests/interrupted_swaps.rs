//! EDG-187: a real `edger` start puts back a `previous-` version that had
//! no destination, before the index is loaded.
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use edger_port::{Boot, Port};

const ROOT_KEY: &str = "swaps-root";
const PATIENCE: Duration = Duration::from_secs(30);

struct Edger {
    child: Child,
    port: u16,
    log: PathBuf,
    _held: Port,
    _state: tempfile::TempDir,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    fn start(apps: &PathBuf) -> Self {
        let mut edger = edger_port::start(
            &mut Port::free(),
            PATIENCE,
            |port| Self::spawn_on(port, apps),
            Self::ended,
            Self::log,
        );
        edger.wait_ready();
        edger
    }

    fn spawn_on(held: &Port, apps: &PathBuf) -> Self {
        let state = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(state.path().join("core")).unwrap();
        fs::create_dir_all(state.path().join("overlay")).unwrap();
        let log = state.path().join("edger.log");
        let output = fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", state.path())
            .env("TMPDIR", state.path())
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", held.number().to_string())
            .env("RUNTIME_WORKER_DIRS", apps)
            .env("EDGER_CORE_WORKER_DIR", state.path().join("core"))
            .env(
                "EDGER_CORE_WORKER_OVERLAY_DIR",
                state.path().join("overlay"),
            )
            .env("EDGER_API_KEYS_DB", state.path().join("keys.db"))
            .current_dir(state.path())
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            child,
            port: held.number(),
            log,
            _held: held.clone(),
            _state: state,
        }
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match edger_port::boot(self.ended(), &self.log()) {
                Boot::Listening if self.try_call("/ready").is_some_and(|r| r.0 == 200) => return,
                Boot::Waiting | Boot::Listening => {}
                Boot::PortTaken => panic!("another program has the port:\n{}", self.log()),
            }
            assert!(Instant::now() < deadline, "not ready:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    fn ended(&mut self) -> Option<String> {
        Some(self.child.try_wait().unwrap()?.to_string())
    }

    fn try_call(&self, path: &str) -> Option<(u16, String)> {
        let mut stream =
            TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))).ok()?;
        stream.set_read_timeout(Some(PATIENCE * 2)).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\naccept-encoding: identity\r\nconnection: close\r\n\r\n"
        )
        .ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).ok()?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n")?;
        let status: u16 = head.split(' ').nth(1)?.parse().ok()?;
        Some((status, body.to_string()))
    }
}

#[test]
fn a_previous_version_without_destination_is_served_at_start() {
    let volume = tempfile::tempdir().unwrap();
    let apps = volume.path().join("apps");
    let swaps = apps.join(".edger-swaps");
    let previous = swaps.join("previous-loja-11111111-2222-3333-4444-555555555555");
    fs::create_dir_all(&previous).unwrap();
    fs::write(
        previous.join("manifest.yaml"),
        "name: loja\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    fs::write(previous.join("index.html"), "previous page").unwrap();
    let edger = Edger::start(&apps);
    let (status, body) = edger.try_call("/api/admin/workers").expect("no answer");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("loja"), "{body}");
    assert!(body.contains("1.0.0"), "{body}");
    assert!(previous.join("index.html").exists() || apps.join("loja/index.html").exists());
    assert!(
        apps.join("loja/index.html").exists(),
        "restored at its place"
    );
    assert!(!swaps.exists(), "no leftovers in .edger-swaps");
}
