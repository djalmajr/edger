//! EDG-58: the console root account is `EDGER_ROOT_USERNAME` (default
//! `root`). A real `edger` binary seeds `root`, then a second start with a
//! chosen name serves that account as root, and an unknown name fails the
//! boot naming the variable.
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use edger_port::Port;
use serde_json::{json, Value};

const STRONG: &str = "Str0ng!Passw0rd";
const OP_PASSWORD: &str = "Op3rator!Passw0rd";
const STRONG_2: &str = "An0ther!Passw0rd";

struct Running(Child, Port);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(db: &Path, volume: &Path, extra: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", volume.join("home"))
        .env("EDGER_BIND", "127.0.0.1")
        .env("RUNTIME_WORKER_DIRS", volume.join("apps"))
        .env("EDGER_CORE_WORKER_DIR", volume.join("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.join("overlay"))
        .env("EDGER_API_KEYS_DB", db)
        .env(
            "EDGER_DENO_BIN",
            std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into()),
        );
    for (name, value) in extra {
        command.env(name, value);
    }
    command
}

fn volume(path: &Path) -> PathBuf {
    for dir in ["home", "apps", "core", "overlay"] {
        fs::create_dir_all(path.join(dir)).unwrap();
    }
    path.to_path_buf()
}

fn start(volume: &Path, db: &Path, extra: &[(&str, &str)]) -> Running {
    let mut port = Port::free();
    let mut command = command(db, volume, extra);
    let child = edger_port::launch(
        &mut command,
        &mut port,
        &volume.join("edger.log"),
        Duration::from_secs(60),
    );
    Running(child, port)
}

fn request(
    port: u16,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut head = format!("{method} {uri} HTTP/1.0\r\nhost: 127.0.0.1\r\n");
    if let Some(token) = token {
        head.push_str(&format!("authorization: Bearer {token}\r\n"));
    }
    let payload = body.map(|value| serde_json::to_vec(&value).unwrap());
    if let Some(payload) = &payload {
        head.push_str(&format!(
            "content-type: application/json\r\ncontent-length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    if let Some(payload) = payload {
        stream.write_all(&payload).unwrap();
    }
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let (status_line, rest) = answer.split_once("\r\n").unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = rest.split("\r\n\r\n").nth(1).unwrap_or("");
    let value: Value =
        serde_json::from_str(body).unwrap_or_else(|_| panic!("non-JSON {status} {uri}: {answer}"));
    (status, value)
}

fn login(port: u16, username: &str, password: &str) -> String {
    let (status, value) = request(
        port,
        "POST",
        "/api/admin/login",
        None,
        Some(json!({ "username": username, "password": password })),
    );
    assert_eq!(status, 200, "{value}");
    value["token"].as_str().unwrap().to_string()
}

#[test]
fn configured_root_name_serves_is_root_on_session() {
    let dir = tempfile::tempdir().unwrap();
    let volume = volume(dir.path());
    let db = volume.join("api-keys.db");
    let password_file = volume.join("root-password");
    fs::write(&password_file, format!("{STRONG}\n")).unwrap();

    // First start seeds `root` and creates `boss` through the admin API.
    let running = start(
        &volume,
        &db,
        &[("EDGER_ROOT_PASSWORD_FILE", password_file.to_str().unwrap())],
    );
    let port = running.1.number();
    let root_token = login(port, "root", STRONG);
    let (status, created) = request(
        port,
        "POST",
        "/api/admin/users",
        Some(&root_token),
        Some(json!({
            "username": "boss",
            "password": OP_PASSWORD,
            "role": "operator",
            "permissions": ["workers:read"],
            "namespaces": ["*"],
            "workers": ["*"]
        })),
    );
    assert_eq!(status, 201, "{created}");
    // The new account must choose a different password before it can act.
    let pending = login(port, "boss", OP_PASSWORD);
    let (status, changed) = request(
        port,
        "POST",
        "/api/admin/me/password",
        Some(&pending),
        Some(json!({ "current": OP_PASSWORD, "new": STRONG_2 })),
    );
    assert_eq!(status, 200, "{changed}");
    drop(running);

    // `boss` is the root account, with and without a root token. The password
    // file is still there and no longer valid: it is ignored, and the log says
    // so once.
    fs::write(&password_file, "short").unwrap();
    let root_key = [("ROOT_API_KEY", "test-root")];
    for auth in [&[][..], &root_key[..]] {
        let mut extra = vec![
            ("EDGER_ROOT_USERNAME", "boss"),
            ("EDGER_ROOT_PASSWORD_FILE", password_file.to_str().unwrap()),
        ];
        extra.extend_from_slice(auth);
        let running = start(&volume, &db, &extra);
        let port = running.1.number();
        let boss_token = login(port, "boss", STRONG_2);
        let (status, session) = request(port, "GET", "/api/admin/session", Some(&boss_token), None);
        assert_eq!(status, 200, "{session}");
        assert_eq!(session["principal"]["isRoot"], true, "{session}");
        assert_eq!(session["principal"]["name"], "boss", "{session}");
        assert_eq!(session["principal"]["role"], "admin", "{session}");
        let log = fs::read_to_string(volume.join("edger.log")).unwrap();
        let ignored = log.matches("EDGER_ROOT_PASSWORD_FILE ignored").count();
        assert_eq!(ignored, 1, "{log}");
    }
}

#[test]
fn configured_root_unknown_name_exits_naming_the_variable() {
    let dir = tempfile::tempdir().unwrap();
    let volume = volume(dir.path());
    let db = volume.join("api-keys.db");
    let password_file = volume.join("root-password");
    fs::write(&password_file, format!("{STRONG}\n")).unwrap();
    drop(start(
        &volume,
        &db,
        &[("EDGER_ROOT_PASSWORD_FILE", password_file.to_str().unwrap())],
    ));

    // Refused with the database of the first start, and on a new volume with a
    // root token, where the store of the keys would open the file first.
    let before = fs::read(&db).unwrap();
    refused(&volume, &db, &[]);
    assert!(fs::read(&db).unwrap() == before, "a refused start wrote");
    let absent = volume.join("new").join("api-keys.db");
    refused(&volume, &absent, &[("ROOT_API_KEY", "test-root")]);
    assert!(!absent.parent().unwrap().exists(), "a refused start wrote");
}

/// A start with an account that does not exist ends, and says why.
fn refused(volume: &Path, db: &Path, extra: &[(&str, &str)]) {
    let port = Port::free();
    let log = volume.join("ghost.log");
    let output = fs::File::create(&log).unwrap();
    let mut command = command(db, volume, extra);
    command
        .env("EDGER_ROOT_USERNAME", "ghost")
        .env("PORT", port.number().to_string());
    let mut child = command
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        assert!(Instant::now() < deadline, "edger did not exit");
        std::thread::sleep(Duration::from_millis(50));
    };
    let status = status.expect("child exited");
    assert!(!status.success(), "unknown root name must fail the boot");
    let log = fs::read_to_string(&log).unwrap();
    assert!(log.contains("EDGER_ROOT_USERNAME"), "{log}");
    assert!(log.contains("ghost"), "{log}");
    assert!(!log.contains("edger listening"), "{log}");
}
