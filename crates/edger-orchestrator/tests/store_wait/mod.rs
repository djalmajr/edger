//! The binary on a volume of its own, for the tests of what happens while
//! something else keeps one of its SQLite files.
#![allow(dead_code)] // Each test target uses a part of it.

#[path = "../support/clean_env.rs"]
mod clean_env;
#[path = "../support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use edger_port::Port;
use serde_json::{json, Value};

pub const ROOT_KEY: &str = "store-wait-root";
pub const PASSWORD: &str = "Str0ng!Passw0rd";
pub const NEW_PASSWORD: &str = "An0ther!Passw0rd";
/// Also the longest that a call of these tests may take.
pub const PATIENCE: Duration = Duration::from_secs(60);
/// The longest wait of one operation: 5 s to begin and 5 s for the readers.
pub const WAIT: Duration = Duration::from_secs(10);
/// What is not a wait: two passwords in a debug build, with others at once.
pub const MARGIN: Duration = Duration::from_millis(2500);
pub const VISIT: Duration = Duration::from_millis(300);
pub const READ: Duration = Duration::from_secs(1);

pub struct Edger {
    pub child: Child,
    port: Port,
    dir: Arc<tempfile::TempDir>,
    log: &'static str,
}

/// The files of an installation with one app, and nothing in its databases.
pub fn volume() -> Arc<tempfile::TempDir> {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    for name in ["apps/page", "core", "home"] {
        fs::create_dir_all(path(name)).unwrap();
    }
    fs::write(path("password"), PASSWORD).unwrap();
    fs::write(path("master"), [3; 32]).unwrap();
    fs::write(path("apps/page/index.html"), "a page").unwrap();
    fs::write(
        path("apps/page/manifest.yaml"),
        "name: page\nversion: 1.0.0\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    Arc::new(dir)
}

/// The settings of the managed database, whose server nobody answers for.
pub fn managed_database(dir: &tempfile::TempDir) -> Vec<(&'static str, String)> {
    let path = |name: &str| dir.path().join(name);
    let private = |name: &str, mode| {
        fs::set_permissions(path(name), fs::Permissions::from_mode(mode)).unwrap();
    };
    for name in ["registry", "backups"] {
        fs::create_dir(path(name)).unwrap();
        private(name, 0o700);
    }
    fs::write(path("admin-key"), "an-admin-key").unwrap();
    fs::write(path("signer"), [2; 32]).unwrap();
    for name in ["admin-key", "signer", "master"] {
        private(name, 0o600);
    }
    let file = |name: &str| path(name).display().to_string();
    vec![
        ("EDGER_SQLD_ADMIN_URL", "http://127.0.0.1:1".into()),
        ("EDGER_SQLD_ADMIN_KEY_FILE", file("admin-key")),
        ("EDGER_SQLD_USER_URL", "http://127.0.0.1:2".into()),
        ("EDGER_SQLD_REGISTRY_DB", file("registry/registry.db")),
        ("EDGER_SQLD_SIGNER_KEY_FILE", file("signer")),
        ("EDGER_SQLD_MANAGED_BUDGET_BYTES", "67108864".into()),
        ("EDGER_SQLD_BACKUP_DIR", file("backups")),
    ]
}

/// Another connection of the database at `path`, which keeps it.
pub fn kept(path: &Path, how: &str) -> rusqlite::Connection {
    let other = rusqlite::Connection::open(path).unwrap();
    other.busy_timeout(PATIENCE).unwrap();
    other.execute_batch(how).unwrap();
    other
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub took: Duration,
}

impl Edger {
    pub fn start() -> Self {
        Self::with_threads(2)
    }

    pub fn with_threads(threads: usize) -> Self {
        let mut edger = Self::spawn(volume(), "log", threads, &[]);
        edger.ready();
        edger
    }

    /// An instance on the volume `dir`, which may have another one, not ready yet.
    pub fn spawn(
        dir: Arc<tempfile::TempDir>,
        log: &'static str,
        threads: usize,
        more: &[(&str, String)],
    ) -> Self {
        let path = |name: &str| dir.path().join(name);
        let output = fs::File::create(path(log)).unwrap();
        // Not `launch`: some tests keep the instance from listening for a while.
        let port = Port::free();
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", path("home"))
            .env("NO_COLOR", "1")
            .env("TOKIO_WORKER_THREADS", threads.to_string())
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.number().to_string())
            .env("RUNTIME_WORKER_DIRS", path("apps"))
            .env("EDGER_CORE_WORKER_DIR", path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", path("overlay"))
            .env("EDGER_API_KEYS_DB", path("keys.db"))
            .env("EDGER_ROOT_PASSWORD_FILE", path("password"))
            .env("EDGER_APP_SECRETS_DB", path("vault.db"))
            .env("EDGER_SECRETS_KEY_FILE", path("master"))
            .envs(more.iter().map(|(name, value)| (name, value)))
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            child,
            port,
            dir,
            log,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.send(None, "GET", "/ready", "")
            .is_some_and(|reply| reply.status == 200)
    }

    #[track_caller]
    pub fn ready(&mut self) {
        let started = Instant::now();
        while !self.is_ready() {
            let ended = self.child.try_wait().unwrap();
            let waited = started.elapsed();
            assert!(ended.is_none() && waited < PATIENCE, "{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn volume(&self) -> Arc<tempfile::TempDir> {
        Arc::clone(&self.dir)
    }

    pub fn database(&self) -> PathBuf {
        self.dir.path().join("keys.db")
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join(self.log)).unwrap()
    }

    /// The request, written, and the connection where the answer comes.
    pub fn ask(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: &str,
    ) -> Option<TcpStream> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port.number()));
        let mut stream = TcpStream::connect(address).ok()?;
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let auth = token.map_or(String::new(), |it| {
            format!("authorization: Bearer {it}\r\n")
        });
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nhost: localhost\r\n{auth}accept-encoding: identity\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .ok()?;
        Some(stream)
    }

    pub fn send(&self, token: Option<&str>, method: &str, path: &str, body: &str) -> Option<Reply> {
        let mut stream = self.ask(token, method, path, body)?;
        // From the connection: the network can lose the packet that asks for it,
        // which is asked for again only after a second (EDG-173).
        let started = Instant::now();
        let mut text = String::new();
        stream.read_to_string(&mut text).ok()?;
        let (head, body) = text.split_once("\r\n\r\n")?;
        Some(Reply {
            status: head.split(' ').nth(1)?.parse().ok()?,
            body: serde_json::from_str(body).unwrap_or(Value::Null),
            took: started.elapsed(),
        })
    }

    #[track_caller]
    pub fn call(&self, token: &str, method: &str, path: &str, body: &str) -> Reply {
        self.send(Some(token), method, path, body)
            .unwrap_or_else(|| panic!("no answer for {path}:\n{}", self.log()))
    }

    #[track_caller]
    pub fn done(&self, token: &str, method: &str, path: &str, body: &str) -> Value {
        let reply = self.call(token, method, path, body);
        assert!(
            reply.status < 300,
            "{path}: {} {}",
            reply.status,
            reply.body
        );
        reply.body
    }

    #[track_caller]
    pub fn login(&self, name: &str) -> String {
        let body = json!({ "username": name, "password": PASSWORD }).to_string();
        let reply = self.done(ROOT_KEY, "POST", "/api/admin/login", &body);
        reply["token"].as_str().unwrap().into()
    }

    #[track_caller]
    pub fn new_user(&self, name: &str) -> i64 {
        let user = self.done(ROOT_KEY, "POST", "/api/admin/users", &user(name));
        user["user"]["id"].as_i64().unwrap()
    }

    /// Another connection that keeps the file.
    pub fn kept(&self, how: &str) -> rusqlite::Connection {
        kept(&self.database(), how)
    }

    /// The longest visit to the app and the longest reads of the console, while
    /// `work` runs: a visit every 20 ms and three reads per second.
    pub fn meanwhile<T: Send>(
        &self,
        token: &str,
        work: impl FnOnce() -> T + Send,
    ) -> (T, Duration, Duration) {
        let over = AtomicBool::new(false);
        let over = &over;
        let every = |pause: u64, one: &dyn Fn() -> Duration| {
            let mut longest = Duration::ZERO;
            while !over.load(Ordering::Relaxed) {
                longest = longest.max(one());
                std::thread::sleep(Duration::from_millis(pause));
            }
            longest
        };
        std::thread::scope(|scope| {
            let visits = scope.spawn(move || {
                every(20, &|| {
                    // A credential of the app is not one of the console.
                    let reply = self.call("ses-of-the-app", "GET", "/page/", "");
                    assert_eq!(reply.status, 200);
                    reply.took
                })
            });
            let reads: Vec<_> = ["users", "sessions", "keys"]
                .into_iter()
                .enumerate()
                .map(|(turn, what)| {
                    scope.spawn(move || {
                        std::thread::sleep(Duration::from_millis(333 * turn as u64));
                        every(1000, &|| {
                            let path = format!("/api/admin/{what}");
                            let reply = self.call(token, "GET", &path, "");
                            assert_eq!(reply.status, 200, "{path}: {}", reply.body);
                            reply.took
                        })
                    })
                })
                .collect();
            let done = work();
            over.store(true, Ordering::Relaxed);
            let read = reads.into_iter().map(|it| it.join().unwrap()).max();
            (done, visits.join().unwrap(), read.unwrap())
        })
    }
}

pub fn user(name: &str) -> String {
    json!({
        "username": name, "password": PASSWORD,
        "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"],
    })
    .to_string()
}

pub fn key(name: &str) -> String {
    json!({ "name": name, "role": "operator", "permissions": ["workers:read"] }).to_string()
}
