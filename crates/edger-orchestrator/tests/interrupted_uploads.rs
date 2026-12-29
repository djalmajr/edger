//! EDG-195: a real `edger` start undoes a files upload that died in
//! phase 2, before the index is loaded, and serves the old version whole.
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

const ROOT_KEY: &str = "uploads-root";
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

fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The plan format of `interrupted_uploads`, written by hand here so the
/// test does not trust the code it exercises: one replaced file.
fn plan_bytes(folder: &str, before: &str, after: &str, target: &str, backup: &str) -> Vec<u8> {
    let mut out = b"EDG-UP1\0".to_vec();
    field(&mut out, folder.as_bytes());
    out.push(1);
    field(&mut out, before.as_bytes());
    field(&mut out, after.as_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.push(3);
    field(&mut out, target.as_bytes());
    field(&mut out, backup.as_bytes());
    out
}

#[test]
fn a_dead_upload_is_undone_at_start_and_the_old_version_answers() {
    let volume = tempfile::tempdir().unwrap();
    let apps = volume.path().join("apps");
    let version = apps.join("loja");
    fs::create_dir_all(&version).unwrap();
    fs::write(
        version.join("manifest.yaml"),
        "name: loja\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    fs::write(version.join("index.html"), "new page").unwrap();
    fs::write(version.join(".edger-revision"), "rev-before\n").unwrap();
    let old = apps.join(".edger-upload-old-dead");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("0"), "previous page").unwrap();
    fs::write(
        old.join("plan"),
        plan_bytes("loja", "rev-before", "rev-after", "index.html", "0"),
    )
    .unwrap();

    let edger = Edger::start(&apps);
    assert_eq!(
        fs::read_to_string(version.join("index.html")).unwrap(),
        "previous page"
    );
    assert!(!old.exists(), "no upload leftover");
    let (status, body) = edger.try_call("/loja/").expect("no answer");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("previous page"), "{body}");
}
