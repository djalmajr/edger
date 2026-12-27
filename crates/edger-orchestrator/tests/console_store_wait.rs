//! EDG-156: what the visits to an app, and the rest of the console, feel while
//! something else keeps the SQLite file of the console: a second instance, or a
//! copy of the file that does not end. Every test starts the binary, with two
//! threads in its runtime, as on the smallest machines, or with only one, where
//! a single operation that blocks it stops everything.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const ROOT_KEY: &str = "store-wait-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const NEW_PASSWORD: &str = "An0ther!Passw0rd";
/// Also the longest that a call of these tests may take.
const PATIENCE: Duration = Duration::from_secs(60);
/// The longest wait of one operation: 5 s to begin and 5 s for the readers.
const WAIT: Duration = Duration::from_secs(10);
/// What is not a wait: two passwords in a debug build, with others at once.
const MARGIN: Duration = Duration::from_millis(2500);
const VISIT: Duration = Duration::from_millis(300);
const READ: Duration = Duration::from_secs(1);

struct Edger {
    child: Child,
    port: u16,
    dir: tempfile::TempDir,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    body: Value,
    took: Duration,
}

impl Edger {
    fn start() -> Self {
        Self::with_threads(2)
    }

    fn with_threads(threads: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["apps/page", "core", "home"] {
            fs::create_dir_all(path(name)).unwrap();
        }
        fs::write(path("password"), PASSWORD).unwrap();
        fs::write(path("apps/page/index.html"), "a page").unwrap();
        fs::write(
            path("apps/page/manifest.yaml"),
            "name: page\nversion: 1.0.0\nkind: static\nentrypoint: index.html\n",
        )
        .unwrap();
        let log = fs::File::create(path("log")).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", path("home"))
            .env("NO_COLOR", "1")
            .env("TOKIO_WORKER_THREADS", threads.to_string())
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("RUNTIME_WORKER_DIRS", path("apps"))
            .env("EDGER_CORE_WORKER_DIR", path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", path("overlay"))
            .env("EDGER_API_KEYS_DB", path("keys.db"))
            .env("EDGER_ROOT_PASSWORD_FILE", path("password"))
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut edger = Self { child, port, dir };
        let started = Instant::now();
        while !edger
            .send(None, "GET", "/ready", "")
            .is_some_and(|reply| reply.status == 200)
        {
            let ended = edger.child.try_wait().unwrap();
            let waited = started.elapsed();
            assert!(ended.is_none() && waited < PATIENCE, "{}", edger.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        edger
    }

    fn database(&self) -> PathBuf {
        self.dir.path().join("keys.db")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("log")).unwrap()
    }

    /// The request, written, and the connection where the answer comes.
    fn ask(&self, token: Option<&str>, method: &str, path: &str, body: &str) -> Option<TcpStream> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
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

    fn send(&self, token: Option<&str>, method: &str, path: &str, body: &str) -> Option<Reply> {
        let started = Instant::now();
        let mut text = String::new();
        self.ask(token, method, path, body)?
            .read_to_string(&mut text)
            .ok()?;
        let (head, body) = text.split_once("\r\n\r\n")?;
        Some(Reply {
            status: head.split(' ').nth(1)?.parse().ok()?,
            body: serde_json::from_str(body).unwrap_or(Value::Null),
            took: started.elapsed(),
        })
    }

    #[track_caller]
    fn call(&self, token: &str, method: &str, path: &str, body: &str) -> Reply {
        self.send(Some(token), method, path, body)
            .unwrap_or_else(|| panic!("no answer for {path}:\n{}", self.log()))
    }

    #[track_caller]
    fn done(&self, token: &str, method: &str, path: &str, body: &str) -> Value {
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
    fn login(&self, name: &str) -> String {
        let body = json!({ "username": name, "password": PASSWORD }).to_string();
        let reply = self.done(ROOT_KEY, "POST", "/api/admin/login", &body);
        reply["token"].as_str().unwrap().into()
    }

    #[track_caller]
    fn new_user(&self, name: &str) -> i64 {
        let user = self.done(ROOT_KEY, "POST", "/api/admin/users", &user(name));
        user["user"]["id"].as_i64().unwrap()
    }

    /// Another connection that keeps the file.
    fn kept(&self, how: &str) -> rusqlite::Connection {
        let other = rusqlite::Connection::open(self.database()).unwrap();
        other.busy_timeout(PATIENCE).unwrap();
        other.execute_batch(how).unwrap();
        other
    }

    /// The longest visit to the app and the longest reads of the console, while
    /// `work` runs: a visit every 20 ms and three reads per second.
    fn meanwhile<T: Send>(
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

fn user(name: &str) -> String {
    json!({
        "username": name, "password": PASSWORD,
        "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"],
    })
    .to_string()
}

fn key(name: &str) -> String {
    json!({ "name": name, "role": "operator", "permissions": ["workers:read"] }).to_string()
}

#[track_caller]
fn nobody_waited(what: &str, visit: Duration, read: Duration) {
    println!("{what}: longest visit {visit:?}, longest read {read:?}");
    assert!(visit < VISIT, "{what}: a visit took {visit:?}");
    assert!(read < READ, "{what}: a read took {read:?}");
}

#[test]
fn a_change_that_waits_for_another_instance_does_not_hold_the_visits() {
    let edger = Edger::start();
    let root = edger.login("root");
    let id = edger.new_user("op");
    let other = edger.kept("BEGIN IMMEDIATE");
    let (changed, visit, read) = edger.meanwhile(&root, || {
        let other = other;
        std::thread::scope(|scope| {
            let path = format!("/api/admin/users/{id}");
            let edger = &edger;
            let change =
                scope.spawn(move || edger.call(ROOT_KEY, "PATCH", &path, r#"{"disabled":true}"#));
            std::thread::sleep(Duration::from_secs(4));
            other.execute_batch("COMMIT").unwrap();
            change.join().unwrap()
        })
    });
    println!("the change: {} in {:?}", changed.status, changed.took);
    nobody_waited("one change", visit, read);
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert!(changed.took > Duration::from_secs(3), "{:?}", changed.took);
}

/// Eight changes at once, for longer than any of them waits.
fn eight_changes(what: &str, change: impl Fn(&Edger, usize) -> Reply + Sync) {
    let edger = Edger::start();
    let root = edger.login("root");
    for number in 0..8 {
        edger.new_user(&format!("op-{number}"));
    }
    let other = edger.kept("BEGIN IMMEDIATE");
    let (replies, visit, read) = edger.meanwhile(&root, || {
        let other = other;
        let (edger, change) = (&edger, &change);
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..8)
                .map(|number| scope.spawn(move || change(edger, number)))
                .collect();
            std::thread::sleep(Duration::from_secs(12));
            other.execute_batch("COMMIT").unwrap();
            all.into_iter()
                .map(|one| one.join().unwrap())
                .collect::<Vec<_>>()
        })
    });
    for reply in &replies {
        println!("{what}: {} in {:?}", reply.status, reply.took);
    }
    nobody_waited(what, visit, read);
    for reply in replies {
        assert_eq!(reply.status, 503, "{}", reply.body);
        assert!(reply.took < WAIT + MARGIN, "{what}: {:?}", reply.took);
    }
    // Nothing is left behind.
    edger.done(ROOT_KEY, "POST", "/api/admin/keys", &key("after"));
    edger.new_user("after");
}

#[test]
fn eight_changes_of_users_do_not_hold_the_visits() {
    eight_changes("eight users", |edger, number| {
        let path = format!("/api/admin/users/{}", number + 2);
        edger.call(ROOT_KEY, "PATCH", &path, r#"{"disabled":true}"#)
    });
}

#[test]
fn eight_new_keys_do_not_hold_the_visits() {
    eight_changes("eight keys", |edger, number| {
        let body = key(&format!("key-{number}"));
        edger.call(ROOT_KEY, "POST", "/api/admin/keys", &body)
    });
}

/// A change waits 5 s to begin and 5 s for the readers, the queue included,
/// however many operations its request has.
#[test]
fn twelve_calls_together_with_a_reader_that_does_not_end() {
    let edger = Edger::start();
    let sessions: Vec<_> = (0..12)
        .map(|number| {
            let name = format!("op-{number}");
            edger.new_user(&name);
            edger.login(&name)
        })
        .collect();
    let other = edger.kept("BEGIN; SELECT * FROM console_users; SELECT * FROM api_keys");
    let calls: Vec<(&str, Reply)> = std::thread::scope(|scope| {
        let edger = &edger;
        let all: Vec<_> = sessions
            .iter()
            .enumerate()
            .map(|(number, token)| {
                scope.spawn(move || match number % 4 {
                    0 => ("logout", edger.call(token, "POST", "/api/admin/logout", "")),
                    1 => {
                        let body = json!({ "current": PASSWORD, "new": NEW_PASSWORD }).to_string();
                        let path = "/api/admin/me/password";
                        ("password", edger.call(token, "POST", path, &body))
                    }
                    2 => ("list", edger.call(ROOT_KEY, "GET", "/api/admin/users", "")),
                    _ => {
                        let body = user(&format!("new-{number}"));
                        let path = "/api/admin/users";
                        ("new user", edger.call(ROOT_KEY, "POST", path, &body))
                    }
                })
            })
            .collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    for (what, reply) in &calls {
        println!("{what}: {} in {:?}", reply.status, reply.took);
    }
    for (what, reply) in &calls {
        assert!(reply.took < WAIT + MARGIN, "{what}: {:?}", reply.took);
    }
    other.execute_batch("COMMIT").unwrap();
    edger.new_user("after");
}

/// The client goes away while its change waits: the change ends all the same,
/// and the next one finds the turn free.
#[test]
fn a_change_goes_on_without_its_client() {
    let edger = Edger::start();
    let gone = edger.login("root");
    let other = edger.kept("BEGIN IMMEDIATE");
    let logout = edger.ask(Some(&gone), "POST", "/api/admin/logout", "");
    std::thread::sleep(Duration::from_secs(1));
    drop(logout);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        edger.call(&gone, "GET", "/api/admin/session", "").status,
        200
    );
    other.execute_batch("COMMIT").unwrap();
    let started = Instant::now();
    while edger.call(&gone, "GET", "/api/admin/session", "").status != 401 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "still logged in"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let created = edger.call(ROOT_KEY, "POST", "/api/admin/keys", &key("after"));
    assert_eq!(created.status, 201);
    assert!(created.took < READ, "{:?}", created.took);
}

/// Every call at once, on a runtime with one thread, while `how` keeps the file
/// for 3 s: the answers, and the longest visit meanwhile.
fn all_at_once(
    edger: &Edger,
    how: &str,
    calls: &[(&str, &str, String, String)],
) -> (Vec<Reply>, Duration) {
    let other = edger.kept(how);
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let over = &over;
        let visits = scope.spawn(move || {
            let mut longest = Duration::ZERO;
            while !over.load(Ordering::Relaxed) {
                longest = longest.max(edger.call("ses-of-the-app", "GET", "/page/", "").took);
                std::thread::sleep(Duration::from_millis(20));
            }
            longest
        });
        let all: Vec<_> = calls
            .iter()
            .map(|(token, method, path, body)| {
                scope.spawn(move || edger.call(token, method, path, body))
            })
            .collect();
        std::thread::sleep(Duration::from_secs(3));
        other.execute_batch("COMMIT").unwrap();
        let replies: Vec<_> = all.into_iter().map(|one| one.join().unwrap()).collect();
        over.store(true, Ordering::Relaxed);
        for ((_, method, path, _), reply) in calls.iter().zip(&replies) {
            println!("{method} {path}: {} in {:?}", reply.status, reply.took);
        }
        (replies, visits.join().unwrap())
    })
}

#[test]
fn no_operation_that_writes_blocks_the_runtime() {
    let edger = Edger::with_threads(1);
    let sessions: Vec<_> = (0..6)
        .map(|number| {
            let name = format!("op-{number}");
            (edger.new_user(&name), edger.login(&name))
        })
        .collect();
    let keys: Vec<_> = (0..3)
        .map(|number| {
            let body = key(&format!("key-{number}"));
            let made = edger.done(ROOT_KEY, "POST", "/api/admin/keys", &body);
            made["key"]["id"].as_i64().unwrap()
        })
        .collect();
    edger.done(
        ROOT_KEY,
        "POST",
        &format!("/api/admin/keys/{}/revoke", keys[2]),
        "",
    );
    let open = edger.done(ROOT_KEY, "GET", "/api/admin/sessions", "");
    let last = open["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["username"] == "op-5")
        .unwrap();
    let id = |number: usize| sessions[number].0;
    let admin = |path: String| format!("/api/admin/{path}");
    let login = json!({ "username": "op-5", "password": PASSWORD }).to_string();
    let password = json!({ "current": PASSWORD, "new": NEW_PASSWORD }).to_string();
    let reset = json!({ "password": NEW_PASSWORD }).to_string();
    let calls = [
        (ROOT_KEY, "POST", admin("login".into()), login),
        (
            &sessions[0].1,
            "POST",
            admin("logout".into()),
            String::new(),
        ),
        (
            &sessions[1].1,
            "POST",
            admin("me/password".into()),
            password,
        ),
        (ROOT_KEY, "POST", admin("users".into()), user("new")),
        (
            ROOT_KEY,
            "PATCH",
            admin(format!("users/{}", id(2))),
            r#"{"disabled":true}"#.into(),
        ),
        (
            ROOT_KEY,
            "POST",
            admin(format!("users/{}/reset-password", id(3))),
            reset,
        ),
        (
            ROOT_KEY,
            "DELETE",
            admin(format!("users/{}", id(4))),
            String::new(),
        ),
        (
            ROOT_KEY,
            "DELETE",
            admin(format!("sessions/{}", last["id"].as_str().unwrap())),
            String::new(),
        ),
        (ROOT_KEY, "POST", admin("keys".into()), key("new")),
        (
            ROOT_KEY,
            "PATCH",
            admin(format!("keys/{}", keys[0])),
            r#"{"permissions":["files:read"]}"#.into(),
        ),
        (
            ROOT_KEY,
            "POST",
            admin(format!("keys/{}/revoke", keys[1])),
            String::new(),
        ),
        (
            ROOT_KEY,
            "DELETE",
            admin(format!("keys/{}", keys[2])),
            String::new(),
        ),
    ];
    let (replies, visit) = all_at_once(&edger, "BEGIN IMMEDIATE", &calls);
    println!("longest visit {visit:?}");
    assert!(visit < VISIT, "a visit took {visit:?}");
    for ((_, method, path, _), reply) in calls.iter().zip(&replies) {
        let what = format!("{method} {path}: {} {}", reply.status, reply.body);
        assert!(reply.status < 300, "{what}");
        assert!(reply.took > Duration::from_secs(2), "{what}");
    }
}

/// The other one commits: not even a read begins. The credentials are read from
/// the same file, for each kind of them.
#[test]
fn no_operation_that_reads_blocks_the_runtime() {
    let edger = Edger::with_threads(1);
    let root = edger.login("root");
    let made = json!({ "name": "k", "role": "operator", "permissions": ["workers:read"] });
    let made = edger.done(ROOT_KEY, "POST", "/api/admin/keys", &made.to_string());
    let secret = made["rawKey"].as_str().unwrap().to_string();
    let calls: Vec<_> = [
        (ROOT_KEY, "users"),
        (ROOT_KEY, "sessions"),
        (ROOT_KEY, "keys"),
        (ROOT_KEY, "login-options"),
        (ROOT_KEY, "settings"),
        (&root, "session"),
        (&secret, "workers"),
    ]
    .into_iter()
    .map(|(token, what)| (token, "GET", format!("/api/admin/{what}"), String::new()))
    .collect();
    let (replies, visit) = all_at_once(&edger, "BEGIN EXCLUSIVE", &calls);
    println!("longest visit {visit:?}");
    assert!(visit < VISIT, "a visit took {visit:?}");
    for ((_, method, path, _), reply) in calls.iter().zip(&replies) {
        assert_eq!(reply.status, 200, "{method} {path}: {}", reply.body);
        assert!(reply.took > Duration::from_secs(2), "{method} {path}");
    }
}
