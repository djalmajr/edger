//! An `edger` behind its guardian, for the tests of EDG-164. Which instance is
//! which comes from the log of the guardian.
#![allow(dead_code)]

#[path = "../support/clean_env.rs"]
mod clean_env;
#[path = "../support/edger_port.rs"]
mod edger_port;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clean_env::CleanEnv;
use edger_port::Port;
use serde_json::{json, Value};

pub const ROOT_KEY: &str = "spare-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
/// Generous: the machine may be running other suites.
pub const PATIENCE: Duration = Duration::from_secs(40);

pub fn deno() -> String {
    std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into())
}

pub struct StopOnDrop<'a>(pub &'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[track_caller]
pub fn wait_until(what: &str, mut reached: impl FnMut() -> bool, log: impl Fn() -> String) {
    let deadline = Instant::now() + PATIENCE;
    while !reached() {
        assert!(Instant::now() < deadline, "no {what}:\n{}", log());
        std::thread::sleep(Duration::from_millis(5));
    }
}

// --- packages --------------------------------------------------------------

fn page_manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: {name}\nversion: {version}\nkind: static\nentrypoint: index.html\n{extra}")
}

pub fn page_zip(name: &str, version: &str, text: &str) -> Vec<u8> {
    page_zip_with(name, version, text, "")
}

pub fn page_zip_with(name: &str, version: &str, text: &str, extra: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let manifest = page_manifest(name, version, extra);
    for (file, text) in [("manifest.yaml", manifest.as_str()), ("index.html", text)] {
        writer
            .start_file(file, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// What the instances share.
pub struct Volume(tempfile::TempDir);

impl Volume {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["apps", "core"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("password"), PASSWORD).unwrap();
        fs::write(dir.path().join("master"), [42u8; 32]).unwrap();
        Self(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    pub fn app(&self, name: &str, manifest: &str, files: &[(&str, &str)]) {
        let dir = self.path("apps").join(format!("{name}@1.0.0"));
        fs::create_dir_all(&dir).unwrap();
        let manifest = format!("name: {name}\nversion: 1.0.0\n{manifest}");
        fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        for (file, text) in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    pub fn page(&self, name: &str, text: &str) {
        self.app(
            name,
            "kind: static\nentrypoint: index.html\n",
            &[("index.html", text)],
        );
    }

    /// An app that needs a bundle, and `text` as the `deno` that makes it.
    pub fn bundled(&self, text: &str) -> String {
        self.app(
            "bundled",
            "kind: fetch\nentrypoint: index.ts\ntimeout: 60s\n",
            &[
                (
                    "index.ts",
                    "import { a } from \"./a.ts\";\nDeno.serve(() => new Response(a));\n",
                ),
                ("a.ts", "export const a = \"a\";\n"),
            ],
        );
        let path = self.path("deno");
        fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }
}

// --- processes -------------------------------------------------------------

pub fn signal(pid: u32, name: &str) {
    use rustix::process::{kill_process, Pid, Signal};
    let signal = match name {
        "KILL" => Signal::KILL,
        "TERM" => Signal::TERM,
        "INT" => Signal::INT,
        "STOP" => Signal::STOP,
        "CONT" => Signal::CONT,
        _ => panic!("{name}"),
    };
    kill_process(Pid::from_raw(pid as i32).unwrap(), signal).unwrap();
}

/// `(name, state, parent)`; the name may have anything in it.
fn stat(pid: u32) -> Option<(String, String, u32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (start, rest) = stat.rsplit_once(')')?;
    let mut rest = rest.split_ascii_whitespace();
    Some((
        start.split_once('(')?.1.to_string(),
        rest.next()?.to_string(),
        rest.next()?.parse().ok()?,
    ))
}

/// When it started: with the PID, it names one process.
fn start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// A process that ended and nobody reaped is not alive.
pub fn is_alive(pid: u32) -> bool {
    stat(pid).is_some_and(|(_, state, _)| state != "Z" && state != "X")
}

/// Every process below `pid`, not only its children.
pub fn descendants(pid: u32) -> Vec<u32> {
    let all: Vec<(u32, u32)> = fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter_map(|pid| Some((pid, stat(pid)?.2)))
        .collect();
    let mut found = vec![pid];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(
            all.iter()
                .filter(|(_, of)| *of == parent)
                .map(|(pid, _)| *pid),
        );
        next += 1;
    }
    found.remove(0);
    found
}

pub fn name_of(pid: u32) -> Option<String> {
    Some(stat(pid)?.0)
}

pub fn names_below(pid: u32) -> Vec<String> {
    descendants(pid).into_iter().filter_map(name_of).collect()
}

pub fn open_files(pid: u32) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .collect()
}

/// The channel and the port of an instance, by their inodes: it has them for as
/// long as it lives.
pub fn sockets(pid: u32) -> BTreeSet<PathBuf> {
    open_files(pid)
        .into_iter()
        .filter(|file| file.to_string_lossy().starts_with("socket:"))
        .collect()
}

mod sys {
    extern "C" {
        pub fn syscall(number: i64, ...) -> i64;
        pub fn ptrace(request: i32, ...) -> i64;
        pub fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    pub const SEIZE: i32 = 0x4206;
    pub const INTERRUPT: i32 = 0x4207;
    pub const WALL: i32 = 0x4000_0000;
    pub const NOHANG: i32 = 1;
    // The same numbers on every architecture.
    pub const PIDFD_OPEN: i64 = 434;
    pub const PIDFD_GETFD: i64 = 438;
}

/// The threads of another process with one name, held still while the others
/// run. The process must be a descendant of this one.
pub struct StoppedThreads {
    end: std::sync::mpsc::Sender<()>,
    tracer: Option<std::thread::JoinHandle<()>>,
}

impl StoppedThreads {
    pub fn of(pid: u32, name: &str) -> Self {
        let threads: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .flatten()
            .filter(|task| {
                fs::read_to_string(task.path().join("comm")).is_ok_and(|comm| comm.trim() == name)
            })
            .map(|task| task.file_name().to_str().unwrap().parse().unwrap())
            .collect();
        assert!(!threads.is_empty());
        let (end, ended) = std::sync::mpsc::channel();
        let (stopped, all_stopped) = std::sync::mpsc::channel();
        // One thread asks and waits: the kernel knows it as the tracer. It also
        // has to take the end of each of them, or the process never ends.
        let tracer = std::thread::spawn(move || {
            let zero = 0usize;
            let mut status = 0;
            for tid in &threads {
                // SAFETY: plain numbers; the process is a descendant of this one.
                unsafe {
                    assert_eq!(sys::ptrace(sys::SEIZE, *tid, zero, zero), 0);
                    assert_eq!(sys::ptrace(sys::INTERRUPT, *tid, zero, zero), 0);
                    assert_eq!(sys::waitpid(*tid, &mut status, sys::WALL), *tid);
                }
            }
            stopped.send(()).unwrap();
            let mut left = threads;
            while !left.is_empty() && ended.try_recv().is_err() {
                left.retain(|tid| {
                    // SAFETY: as above.
                    let seen = unsafe { sys::waitpid(*tid, &mut status, sys::WALL | sys::NOHANG) };
                    // Exited or killed, or not there any more.
                    seen == 0 || (seen == *tid && status & 0xff == 0x7f)
                });
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        all_stopped.recv().unwrap();
        Self {
            end,
            tracer: Some(tracer),
        }
    }
}

impl Drop for StoppedThreads {
    fn drop(&mut self) {
        let _ = self.end.send(());
        let _ = self.tracer.take().unwrap().join();
    }
}

// --- edger -----------------------------------------------------------------

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    #[track_caller]
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|error| panic!("{error}: {self:?}"))
    }
}

pub struct Edger {
    guardian: Child,
    port: Port,
    log: PathBuf,
    state: tempfile::TempDir,
    /// What was below the guardian when the test killed it.
    left: Vec<(u32, u64)>,
}

impl Drop for Edger {
    fn drop(&mut self) {
        if self.guardian.try_wait().unwrap().is_none() {
            // Both instances end with it, a stopped one too. A `release` does not,
            // out of a container.
            self.kill_guardian();
        }
        for (pid, began) in &self.left {
            if is_alive(*pid) && start_time(*pid) == Some(*began) {
                let pid = rustix::process::Pid::from_raw(*pid as i32).unwrap();
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

impl Edger {
    /// Until the first instance answers.
    #[track_caller]
    pub fn start(volume: &Volume, env: &[(&str, &str)]) -> Self {
        let edger = edger_port::start(
            &mut Port::free(),
            PATIENCE,
            |port| Self::spawn_on(port, volume, env),
            |edger| Some(edger.guardian.try_wait().unwrap()?.to_string()),
            Self::log,
        );
        assert_eq!(edger.ok("GET", "/ready", b"").status, 200);
        edger
    }

    /// Without `EDGER_SPARE`, unless `env` has it.
    #[track_caller]
    pub fn start_alone(volume: &Volume, env: &[(&str, &str)]) -> Self {
        let mut all = vec![("EDGER_SPARE", "")];
        all.extend(env);
        Self::start(volume, &all)
    }

    pub fn spawn(volume: &Volume, env: &[(&str, &str)]) -> Self {
        Self::spawn_on(&Port::free(), volume, env)
    }

    fn spawn_on(port: &Port, volume: &Volume, env: &[(&str, &str)]) -> Self {
        let state = tempfile::tempdir().unwrap();
        let log = state.path().join("edger.log");
        let output = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        // A test that is stopped halfway drops nothing: the guardian ends with
        // the thread that has this value, and everything else with it.
        // SAFETY: one system call, between `fork` and `exec`.
        unsafe {
            command.pre_exec(|| {
                let signal = Some(rustix::process::Signal::KILL);
                Ok(rustix::process::set_parent_process_death_signal(signal)?)
            });
        }
        let guardian = command
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", state.path())
            .env("TMPDIR", state.path())
            .env("NO_COLOR", "1")
            .env("EDGER_SPARE", "on")
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.number().to_string())
            .env("RUNTIME_WORKER_DIRS", volume.path("apps"))
            .env("EDGER_CORE_WORKER_DIR", volume.path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.path("overlay"))
            .env("EDGER_API_KEYS_DB", volume.path("keys.db"))
            .env("EDGER_ROOT_PASSWORD_FILE", volume.path("password"))
            .env("EDGER_SECRETS_KEY_FILE", volume.path("master"))
            .envs(env.iter().copied())
            .current_dir(state.path())
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            guardian,
            port: port.clone(),
            log,
            state,
            left: Vec::new(),
        }
    }

    pub fn port(&self) -> u16 {
        self.port.number()
    }

    pub fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    /// The numbers after `field=` in the lines of the guardian with `text`.
    pub fn fields(&self, text: &str, field: &str) -> Vec<u64> {
        let field = format!(" {field}=");
        self.log()
            .lines()
            .filter(|line| line.contains(text) && line.ends_with(" instance=guardian"))
            .map(|line| {
                let (_, value) = line.split_once(&field).unwrap();
                value.split(' ').next().unwrap().parse().unwrap()
            })
            .collect()
    }

    // --- the instances ---

    pub fn guardian(&self) -> u32 {
        self.guardian.id()
    }

    fn started(&self) -> Vec<(u64, u32)> {
        let numbers = self.fields("instance started", "number");
        let pids = self.fields("instance started", "pid");
        numbers
            .into_iter()
            .zip(pids.into_iter().map(|pid| pid as u32))
            .collect()
    }

    /// The last one that was given the place, or that started in it.
    fn active_number(&self) -> u64 {
        self.log()
            .lines()
            .filter(|line| {
                line.contains("takes the place of the active one")
                    || (line.contains("instance started") && line.contains("start=\"active\""))
            })
            .filter_map(|line| {
                line.split_once(" number=")?
                    .1
                    .split(' ')
                    .next()?
                    .parse()
                    .ok()
            })
            .next_back()
            .expect("the first one started")
    }

    fn pid(&self, number: u64) -> u32 {
        let started = self.started();
        started.iter().find(|(n, _)| *n == number).unwrap().1
    }

    pub fn active(&self) -> u32 {
        self.pid(self.active_number())
    }

    fn spare_number(&self) -> Option<u64> {
        let last = self.started().last()?.0;
        (last != self.active_number()).then_some(last)
    }

    pub fn spare(&self) -> Option<u32> {
        Some(self.pid(self.spare_number()?))
    }

    #[track_caller]
    pub fn wait_spare(&self) {
        wait_until(
            "spare",
            || {
                self.spare_number().is_some_and(|number| {
                    self.fields("spare instance is ready", "number")
                        .contains(&number)
                })
            },
            || self.log(),
        );
    }

    #[track_caller]
    pub fn wait_started(&self, number: usize) {
        wait_until("start", || self.started().len() >= number, || self.log());
    }

    /// Kill the active one; the PID of the one that takes its place.
    #[track_caller]
    pub fn kill_active(&self) -> u32 {
        let killed = self.active();
        signal(killed, "KILL");
        wait_until("takeover", || self.active() != killed, || self.log());
        self.active()
    }

    /// Without the wait for what comes after it; the PID it had.
    pub fn kill_active_now(&self) -> u32 {
        let killed = self.active();
        signal(killed, "KILL");
        killed
    }

    /// Say `line` to the guardian as the active instance does: over its own
    /// channel, which only who may trace it can reach.
    pub fn say_as_active(&self, line: &str) {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let taken = |fd: i64| {
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            // SAFETY: the kernel just gave it to this process.
            unsafe { OwnedFd::from_raw_fd(fd as i32) }
        };
        const CHANNEL: usize = 3;
        let pid = self.active() as usize;
        // SAFETY: plain numbers.
        let process = taken(unsafe { sys::syscall(sys::PIDFD_OPEN, pid, 0usize) });
        // SAFETY: as above.
        let channel = taken(unsafe {
            sys::syscall(
                sys::PIDFD_GETFD,
                process.as_raw_fd() as usize,
                CHANNEL,
                0usize,
            )
        });
        let mut channel = std::os::unix::net::UnixStream::from(channel);
        channel.write_all(line.as_bytes()).unwrap();
    }

    #[track_caller]
    pub fn wait_accepting(&self, pid: u32) {
        let number = self.started().iter().find(|(_, of)| *of == pid).unwrap().0;
        let label = format!(" instance={number}");
        wait_until(
            "port",
            || {
                let log = self.log();
                log.lines()
                    .any(|line| line.contains("edger listening") && line.ends_with(&label))
            },
            || self.log(),
        );
    }

    pub fn signal_guardian(&self, name: &str) {
        signal(self.guardian.id(), name);
    }

    pub fn kill_guardian(&mut self) {
        self.left = descendants(self.guardian.id())
            .into_iter()
            .filter_map(|pid| Some((pid, start_time(pid)?)))
            .collect();
        self.guardian.kill().unwrap();
        self.guardian.wait().unwrap();
    }

    #[track_caller]
    pub fn wait_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + PATIENCE * 2;
        loop {
            if let Some(status) = self.guardian.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "no exit:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// After the exit of the guardian.
    #[track_caller]
    pub fn assert_nobody_left(&self) {
        for (number, pid) in self.started() {
            assert!(!is_alive(pid), "instance {number}:\n{}", self.log());
        }
    }

    // --- visits ---

    pub fn try_call(&self, limit: Duration, method: &str, path: &str) -> Option<Reply> {
        call(self.port(), limit, ROOT_KEY, method, path, b"").ok()
    }

    pub fn call_as(&self, token: &str, method: &str, path: &str, body: &[u8]) -> Option<Reply> {
        call(self.port(), PATIENCE, token, method, path, body).ok()
    }

    /// As root, and it must work. A connection that the dead instance had
    /// accepted is the only one that may be lost: this one is opened now.
    #[track_caller]
    pub fn ok(&self, method: &str, path: &str, body: &[u8]) -> Reply {
        let reply = call(self.port(), PATIENCE, ROOT_KEY, method, path, body)
            .unwrap_or_else(|error| panic!("{method} {path}: {error}\n{}", self.log()));
        assert!(
            reply.status < 300,
            "{method} {path}: {reply:?}\n{}",
            self.log()
        );
        reply
    }

    pub fn status_as(&self, token: &str, path: &str) -> u16 {
        self.call_as(token, "GET", path, b"").unwrap().status
    }

    #[track_caller]
    pub fn install(&self, package: &[u8]) {
        self.ok("POST", "/api/admin/workers/install", package);
    }

    /// The token and the id of a new key.
    #[track_caller]
    pub fn create_key(&self, name: &str) -> (String, u64) {
        let body = json!({ "name": name, "role": "operator", "permissions": ["workers:read"] });
        let made = self
            .ok("POST", "/api/admin/keys", body.to_string().as_bytes())
            .json();
        let token = made["rawKey"].as_str().unwrap().to_string();
        (token, made["key"]["id"].as_u64().unwrap())
    }

    /// The token of a new session of the console.
    #[track_caller]
    pub fn login(&self) -> String {
        let body = json!({ "username": "root", "password": PASSWORD }).to_string();
        let made = self.ok("POST", "/api/admin/login", body.as_bytes()).json();
        made["token"]
            .as_str()
            .unwrap_or_else(|| panic!("{made}"))
            .to_string()
    }

    pub fn metrics(&self) -> String {
        self.ok("GET", "/metrics", b"").body
    }

    #[track_caller]
    pub fn wait_metric(&self, line: &str) {
        let line = format!("\n{line}\n");
        wait_until(&line, || self.metrics().contains(&line), || self.log());
    }

    pub fn home(&self) -> &Path {
        self.state.path()
    }
}

fn call(
    port: u16,
    limit: Duration,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> std::io::Result<Reply> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, limit)?;
    stream.set_read_timeout(Some(limit))?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {token}\r\naccept-encoding: identity\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or(std::io::ErrorKind::UnexpectedEof)?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or(std::io::ErrorKind::InvalidData)?;
    Ok(Reply {
        status,
        body: plain(&head.to_lowercase(), body),
    })
}

/// The text of the app: without the chunk sizes and without the `<base>` that
/// EdgeR adds to a page.
fn plain(head: &str, body: &str) -> String {
    let mut text = String::new();
    let mut rest = body;
    if head.contains("transfer-encoding: chunked") {
        while let Some((size, after)) = rest.split_once("\r\n") {
            let size = usize::from_str_radix(size, 16).unwrap();
            text.push_str(&after[..size]);
            rest = after[size..].strip_prefix("\r\n").unwrap_or("");
            if size == 0 {
                break;
            }
        }
    } else {
        text.push_str(rest);
    }
    match text.strip_prefix("<base ") {
        Some(page) => page.split_once('>').unwrap().1.to_string(),
        None => text,
    }
}
