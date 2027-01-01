//! EDG-115: two real `edger` processes on one volume while one replaces the
//! other. Every test starts the binary; the ones that need `deno` are
//! `#[ignore]`d and never skip:
//!
//! `EDGER_DENO_BIN=... cargo test -p edger-orchestrator --test leadership_handover -- --include-ignored`
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use edger_port::{Boot, Port};
use serde_json::{json, Value};

const ROOT_KEY: &str = "handover-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const NEW_PASSWORD: &str = "An0ther!Passw0rd";
/// Generous: the machine may be running other suites.
const PATIENCE: Duration = Duration::from_secs(30);

// --- fixture ---------------------------------------------------------------

/// What the instances share. The API key database is on it too.
struct Volume {
    dir: tempfile::TempDir,
}

impl Volume {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["apps", "core"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("password"), PASSWORD).unwrap();
        fs::write(dir.path().join("master"), [42u8; 32]).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn apps(&self) -> PathBuf {
        self.path("apps")
    }

    /// The app as an install leaves it.
    fn write_app(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.apps().join(format!("{name}@1.0.0"));
        fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        dir
    }
}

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

#[derive(Debug)]
struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    #[track_caller]
    fn is_standby(&self) {
        assert_eq!(self.status, 503, "{self:?}");
        assert_eq!(self.json()["code"], "EDGER_STANDBY", "{self:?}");
        assert!(self.head.contains("retry-after: 5"), "{self:?}");
    }
}

impl Edger {
    /// Starts the binary and waits until it is ready.
    fn start(volume: &Volume) -> Self {
        Self::start_with(volume, &[])
    }

    fn start_with(volume: &Volume, env: &[(&str, &str)]) -> Self {
        let mut edger = edger_port::start(
            &mut Port::free(),
            PATIENCE,
            |port| Self::spawn_on(port, volume, env),
            Self::ended,
            Self::log,
        );
        edger.wait_ready();
        edger
    }

    /// Without the wait: for a test that looks at the boot.
    fn spawn(volume: &Volume, env: &[(&str, &str)]) -> Self {
        Self::spawn_on(&Port::free(), volume, env)
    }

    fn spawn_on(held: &Port, volume: &Volume, env: &[(&str, &str)]) -> Self {
        let state = tempfile::tempdir().unwrap();
        let log = state.path().join("edger.log");
        let output = fs::File::create(&log).unwrap();
        let port = held.number();
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", state.path())
            .env("TMPDIR", state.path())
            .env("NO_COLOR", "1")
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("RUNTIME_WORKER_DIRS", volume.apps())
            .env("EDGER_CORE_WORKER_DIR", volume.path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.path("overlay"))
            .env("EDGER_API_KEYS_DB", volume.path("keys.db"))
            .env("EDGER_ROOT_PASSWORD_FILE", volume.path("password"))
            .env("EDGER_SECRETS_KEY_FILE", volume.path("master"))
            .env(
                "EDGER_DENO_BIN",
                std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into()),
            )
            .envs(env.iter().copied())
            .current_dir(state.path())
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap();
        Self {
            child,
            port,
            log,
            _held: held.clone(),
            _state: state,
        }
    }

    #[track_caller]
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            // Its own log first: an answer before that line is of another one.
            let ended = self.ended();
            match edger_port::boot(ended, &self.log()) {
                Boot::Waiting => {}
                Boot::PortTaken => panic!("another program has the port:\n{}", self.log()),
                Boot::Listening => {
                    if self
                        .try_call("GET", "/ready", &[])
                        .is_some_and(|reply| reply.status == 200)
                    {
                        return;
                    }
                }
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

    fn try_call(&self, method: &str, path: &str, body: &[u8]) -> Option<Reply> {
        self.try_call_as(ROOT_KEY, method, path, body)
    }

    fn try_call_as(&self, token: &str, method: &str, path: &str, body: &[u8]) -> Option<Reply> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream = TcpStream::connect(address).ok()?;
        stream.set_read_timeout(Some(PATIENCE * 2)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {token}\r\naccept-encoding: identity\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .ok()?;
        stream.write_all(body).ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).ok()?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n")?;
        Some(Reply {
            status: head.split(' ').nth(1)?.parse().ok()?,
            head: head.to_lowercase(),
            body: plain(&head.to_lowercase(), body),
        })
    }

    #[track_caller]
    fn call(&self, method: &str, path: &str, body: &[u8]) -> Reply {
        self.try_call(method, path, body)
            .unwrap_or_else(|| panic!("no answer for {path}:\n{}", self.log()))
    }

    #[track_caller]
    fn get(&self, path: &str) -> Reply {
        self.call("GET", path, &[])
    }

    #[track_caller]
    fn install(&self, package: &[u8]) -> Reply {
        self.call("POST", "/api/admin/workers/install", package)
    }

    fn is_leader(&self) -> bool {
        self.try_call("GET", "/metrics", &[])
            .is_some_and(|reply| reply.body.contains("\nedger_leader 1\n"))
    }

    #[track_caller]
    fn wait_leader(&self) {
        wait_until("leadership", || self.is_leader(), || self.log());
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    fn exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    #[track_caller]
    fn wait_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + PATIENCE * 2;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "no exit:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[track_caller]
fn wait_until(what: &str, mut reached: impl FnMut() -> bool, log: impl Fn() -> String) {
    let deadline = Instant::now() + PATIENCE;
    while !reached() {
        assert!(Instant::now() < deadline, "no {what}:\n{}", log());
        std::thread::sleep(Duration::from_millis(20));
    }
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

fn page(name: &str, extra: &str) -> String {
    format!("name: {name}\nversion: 1.0.0\nkind: static\nentrypoint: index.html\n{extra}")
}

fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn page_zip(name: &str, text: &str, extra: &str) -> Vec<u8> {
    zip(&[("manifest.yaml", &page(name, extra)), ("index.html", text)])
}

/// The files of the volume that are state: not the databases, which even a
/// read of a key touches.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), Vec::new());
                pending.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// A `release` that says it started and waits for `go`. It also ends when the
/// volume is gone: one of the tests leaves it behind on purpose.
fn held_release(volume: &Volume) -> (String, PathBuf, PathBuf) {
    let (started, go) = (volume.path("release-started"), volume.path("release-go"));
    let command = format!(
        "release: \"echo x >> {0}; while [ -e {0} ] && [ ! -e {1} ]; do sleep 0.05; done\"\n",
        started.display(),
        go.display()
    );
    (command, started, go)
}

fn lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

// --- the switch ------------------------------------------------------------

/// E1, E2, E5, E8: the round trip of the brief.
#[test]
fn the_second_instance_serves_waits_and_takes_over() {
    let volume = Volume::new();
    volume.write_app(
        "old",
        &[
            ("manifest.yaml", &page("old", "")),
            ("index.html", "old page"),
        ],
    );
    let mut first = Edger::start(&volume);
    assert!(first.is_leader());
    assert_eq!(
        first.install(&page_zip("before", "before", "")).status,
        201,
        "{}",
        first.log()
    );

    let second = Edger::start(&volume);
    assert!(!second.is_leader());
    assert!(first.is_leader());
    assert!(second.log().contains("starting on standby"));
    assert_eq!(second.get("/old/").body, "old page");
    assert_eq!(second.get("/before/").body, "before");

    let before = tree(&volume.apps());
    second.install(&page_zip("refused", "x", "")).is_standby();
    second
        .call("POST", "/api/admin/workers/old/disable?version=1.0.0", &[])
        .is_standby();
    assert_eq!(tree(&volume.apps()), before);

    // Changes of every kind that the second one has not seen.
    assert_eq!(
        first.install(&page_zip("late", "late page", "")).status,
        201
    );
    let policy =
        json!({ "name": "late", "tenantAccess": { "mode": "allowlist", "tenants": ["acme"] } });
    let policy = first.call(
        "PUT",
        "/api/admin/routing-policy?name=late",
        policy.to_string().as_bytes(),
    );
    assert_eq!(policy.status, 200, "{policy:?}");
    for (version, text) in [("1.0.0", "first"), ("2.0.0", "second")] {
        let manifest = page("two", "").replace("1.0.0", version);
        let package = zip(&[("manifest.yaml", &manifest), ("index.html", text)]);
        assert_eq!(first.install(&package).status, 201);
    }
    let promoted = first.call("POST", "/api/admin/workers/two/promote?version=1.0.0", &[]);
    assert_eq!(promoted.status, 200, "{promoted:?}");
    let disabled = first.call(
        "POST",
        "/api/admin/workers/before/disable?version=1.0.0",
        &[],
    );
    assert_eq!(disabled.status, 200, "{disabled:?}");
    let deleted = first.call("DELETE", "/api/admin/workers/old?version=1.0.0", &[]);
    assert_eq!(deleted.status, 200, "{deleted:?}");
    assert_eq!(second.get("/late/").status, 404);

    first.signal("-TERM");
    second.wait_leader();
    assert_eq!(first.wait_exit(), Some(0), "{}", first.log());
    assert!(first.log().contains("leader lock released"));
    assert!(second.log().contains("leadership changed"));

    assert_eq!(second.get("/late/").body, "late page");
    assert_eq!(second.get("/old/").status, 404);
    assert_eq!(second.get("/before/").status, 404);
    let kept = second.get("/api/admin/routing-policy?name=late").json();
    assert_eq!(kept["policy"]["name"], "late", "{kept}");
    // The promoted version, not the highest one.
    assert_eq!(second.get("/two/").body, "first");
    assert_eq!(second.install(&page_zip("next", "next", "")).status, 201);
    assert_eq!(second.get("/next/").body, "next");
}

/// EDG-187: a swap left interrupted is cleaned only when an instance leads.
/// On standby the folder does not move; after the takeover it is restored
/// and the removed version is gone.
#[test]
fn interrupted_swaps_wait_for_the_leader() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let swaps = volume.apps().join(".edger-swaps");
    let previous = swaps.join("previous-loja-111122223333444455556666");
    fs::create_dir_all(&previous).unwrap();
    fs::write(
        previous.join("manifest.yaml"),
        "name: loja\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    fs::write(previous.join("index.html"), "previous page").unwrap();
    let removed = swaps.join("removed-gone-111122223333444455556666");
    fs::create_dir_all(&removed).unwrap();
    fs::write(removed.join("index.html"), "gone").unwrap();
    // Its start and its wait: neither one touches them.
    let second = Edger::start(&volume);
    assert!(!second.is_leader());
    std::thread::sleep(Duration::from_millis(500));
    assert!(previous.exists());
    assert!(removed.exists());
    assert!(!volume.apps().join("loja").exists());

    first.signal("-TERM");
    second.wait_leader();
    assert!(volume.apps().join("loja/index.html").exists());
    assert_eq!(
        fs::read_to_string(volume.apps().join("loja/index.html")).unwrap(),
        "previous page"
    );
    assert!(!swaps.exists());
    assert!(second.get("/api/admin/workers").body.contains("loja"));
}

/// `name` in this version: a page with its number, and `more` files next to it.
fn numbered(name: &str, version: &str, more: usize) -> Vec<u8> {
    let manifest = page(name, "").replace("1.0.0", version);
    let extra: Vec<_> = (0..more).map(|n| format!("assets/{n}.txt")).collect();
    let mut files = vec![
        ("manifest.yaml", manifest.as_str()),
        ("index.html", version),
    ];
    files.extend(extra.iter().map(|path| (path.as_str(), "x")));
    zip(&files)
}

/// The versions of `name` that the instance has, with every file of each one.
fn versions_of(edger: &Edger, name: &str) -> Vec<String> {
    let list = edger.get("/api/admin/workers").json();
    let workers = list["workers"].as_array().unwrap().iter();
    let mut versions: Vec<_> = workers
        .filter(|worker| worker["name"] == name)
        .map(|worker| {
            let version = worker["version"].as_str().unwrap();
            let dir = Path::new(worker["source"].as_str().unwrap());
            assert_eq!(fs::read_to_string(dir.join("index.html")).unwrap(), version);
            version.to_owned()
        })
        .collect();
    versions.sort();
    versions
}

/// EDG-222: only the leader removes the old versions, and the next one finds what
/// stayed.
#[test]
fn old_versions_leave_only_through_the_leader() {
    let volume = Volume::new();
    let keep = [("EDGER_KEEP_VERSIONS", "2")];
    let first = Edger::start_with(&volume, &keep);
    assert_eq!(first.install(&numbered("shop", "1.0.0", 0)).status, 201);
    assert_eq!(first.install(&numbered("shop", "2.0.0", 0)).status, 201);
    let second = Edger::start_with(&volume, &keep);
    assert_eq!(versions_of(&second, "shop"), ["1.0.0", "2.0.0"]);

    let published = first.install(&numbered("shop", "3.0.0", 0));
    assert_eq!(published.json()["removing"], json!(["1.0.0"]));
    wait_until(
        "the old version to leave",
        || versions_of(&first, "shop") == ["2.0.0", "3.0.0"],
        || first.log(),
    );
    // What it knows is from before, and it still serves and changes nothing.
    second
        .call("POST", "/api/admin/workers/cleanup?keep=1&apply=true", &[])
        .is_standby();
    assert_eq!(second.get("/shop/").body, "2.0.0");

    first.signal("-TERM");
    second.wait_leader();
    assert_eq!(second.get("/shop/").body, "3.0.0");
    assert_eq!(versions_of(&second, "shop"), ["2.0.0", "3.0.0"]);
    let cleaned = second.call("POST", "/api/admin/workers/cleanup?keep=1", &[]);
    // The one before is still on: nobody takes the way back away.
    assert_eq!(cleaned.json()["versions"], json!([]), "{cleaned:?}");
}

/// EDG-222: killed at any moment of the removal, an instance leaves each version
/// whole or out, and the ones that stay are all there.
#[test]
fn a_kill_during_the_removal_leaves_whole_versions() {
    for wait in [0, 2, 5, 15, 40] {
        let volume = Volume::new();
        let keep = [("EDGER_KEEP_VERSIONS", "2")];
        let mut first = Edger::start_with(&volume, &[("EDGER_KEEP_VERSIONS", "0")]);
        for version in ["1.0.0", "1.1.0", "1.2.0", "2.0.0"] {
            let installed = first.install(&numbered("shop", version, 800));
            assert_eq!(installed.status, 201, "{installed:?}");
        }
        first.signal("-TERM");
        first.wait_exit();
        let mut first = Edger::start_with(&volume, &keep);
        let published = first.install(&numbered("shop", "3.0.0", 0));
        let removing = json!(["1.0.0", "1.1.0", "1.2.0"]);
        assert_eq!(published.json()["removing"], removing, "{published:?}");
        std::thread::sleep(Duration::from_millis(wait));
        first.signal("-KILL");
        first.wait_exit();

        let next = Edger::start_with(&volume, &keep);
        assert_eq!(next.get("/shop/").body, "3.0.0");
        let versions = versions_of(&next, "shop");
        assert!(
            versions.ends_with(&["2.0.0".into(), "3.0.0".into()]),
            "{versions:?}"
        );
        let list = next.get("/api/admin/workers").json();
        for worker in list["workers"].as_array().unwrap() {
            if worker["name"] == "shop" && worker["version"] != "3.0.0" {
                let dir = Path::new(worker["source"].as_str().unwrap());
                let assets = fs::read_dir(dir.join("assets")).unwrap().count();
                assert_eq!(assets, 800, "{}", worker["version"]);
            }
        }
        assert!(!volume.apps().join(".edger-swaps").exists());
        // The next look finishes what the kill cut.
        let uri = "/api/admin/workers/cleanup?apply=true";
        assert_eq!(next.call("POST", uri, &[]).status, 200);
        assert_eq!(versions_of(&next, "shop"), ["2.0.0", "3.0.0"]);
    }
}

/// EDG-195: an upload left interrupted is undone only when an instance
/// leads. On standby the new file stays; after the takeover the old one
/// is back and no upload folder is left.
#[test]
fn interrupted_upload_waits_for_the_leader() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let version = volume.apps().join("loja@1.0.0");
    fs::create_dir_all(&version).unwrap();
    fs::write(
        version.join("manifest.yaml"),
        "name: loja\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    fs::write(version.join("index.html"), "new page").unwrap();
    fs::write(version.join(".edger-revision"), "rev-before\n").unwrap();
    let old = volume.apps().join(".edger-upload-old-dead");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("0"), "previous page").unwrap();
    let mut plan = b"EDG-UP1\0".to_vec();
    let field = |out: &mut Vec<u8>, bytes: &[u8]| {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    };
    field(&mut plan, b"loja@1.0.0");
    plan.push(1);
    field(&mut plan, b"rev-before");
    field(&mut plan, b"rev-after");
    plan.extend_from_slice(&1u32.to_le_bytes());
    plan.push(3);
    field(&mut plan, b"index.html");
    field(&mut plan, b"0");
    fs::write(old.join("plan"), plan).unwrap();
    let second = Edger::start(&volume);
    assert!(!second.is_leader());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fs::read_to_string(version.join("index.html")).unwrap(),
        "new page"
    );
    assert!(old.exists());

    first.signal("-TERM");
    second.wait_leader();
    assert_eq!(
        fs::read_to_string(version.join("index.html")).unwrap(),
        "previous page"
    );
    assert!(!old.exists());
    assert!(second.get("/api/admin/workers").body.contains("loja"));
}

/// (EDG-92) The Deno cache of a version that left goes with an instance that
/// starts as the leader and with one that takes over, never on standby, and the
/// one of an app of the image stays.
#[test]
fn deno_cache_waits_for_the_leader() {
    let volume = Volume::new();
    let cache_root = volume.apps().join(".edger/deno-cache");
    let cache = cache_root.to_str().unwrap().to_string();
    let env = [("EDGER_DENO_CACHE_ROOT", cache.as_str())];
    let left = cache_root.join("left-0123456789abcdef");
    fs::create_dir_all(left.join("npm")).unwrap();
    let first = Edger::start_with(&volume, &env);
    wait_until(
        "the old cache goes at the start",
        || fs::read_dir(&cache_root).unwrap().next().is_none(),
        || first.log(),
    );
    let app = volume.write_app(
        "loja",
        &[
            (
                "manifest.yaml",
                "name: loja\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
            ),
            ("index.html", "page"),
        ],
    );
    let core_app = volume.path("core").join("img-app@1.0.0");
    fs::create_dir_all(&core_app).unwrap();
    fs::write(
        core_app.join("manifest.yaml"),
        "name: img-app\nversion: \"1.0.0\"\nkind: static\nentrypoint: index.html\n",
    )
    .unwrap();
    fs::write(core_app.join("index.html"), "image page").unwrap();
    fs::create_dir_all(&cache_root).unwrap();
    for dir in [&app, &core_app] {
        let entry = cache_root.join(edger_isolation::worker_cache_key(
            &fs::canonicalize(dir).unwrap(),
        ));
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("marker"), "cache").unwrap();
    }
    let stale = cache_root.join("stale-0123456789abcdef");
    fs::create_dir_all(&stale).unwrap();
    fs::write(stale.join("marker"), "cache").unwrap();
    let second = Edger::start_with(&volume, &env);
    assert!(!second.is_leader());
    std::thread::sleep(Duration::from_millis(500));
    assert!(stale.is_dir(), "standby must not rename the cache");
    assert!(!cache_root.join("stale-0123456789abcdef.removed").exists());

    first.signal("-TERM");
    second.wait_leader();
    wait_until("stale cache deleted", || !stale.exists(), || second.log());
    wait_until(
        "removed cache deleted",
        || !cache_root.join("stale-0123456789abcdef.removed").exists(),
        || second.log(),
    );
    assert!(
        cache_root
            .join(edger_isolation::worker_cache_key(
                &fs::canonicalize(&app).unwrap()
            ))
            .is_dir(),
        "the app on disk keeps its cache"
    );
    assert!(
        cache_root
            .join(edger_isolation::worker_cache_key(
                &fs::canonicalize(&core_app).unwrap()
            ))
            .is_dir(),
        "the bundled-core app keeps its cache"
    );
}

/// [boundary] Two on standby: one leads, the other one goes on waiting and
/// leads after it. A signal ends an instance on standby at once.
#[test]
fn of_two_on_standby_one_leads_at_a_time() {
    let volume = Volume::new();
    let mut first = Edger::start(&volume);
    let mut waiting = vec![Edger::start(&volume), Edger::start(&volume)];
    let mut idle = Edger::start(&volume);
    let asked = Instant::now();
    idle.signal("-TERM");
    assert_eq!(idle.wait_exit(), Some(0), "{}", idle.log());
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert!(first.is_leader());

    first.signal("-TERM");
    wait_until(
        "new leader",
        || waiting.iter().any(Edger::is_leader),
        || waiting[0].log(),
    );
    first.wait_exit();
    for _ in 0..10 {
        assert_eq!(waiting.iter().filter(|edger| edger.is_leader()).count(), 1);
        std::thread::sleep(Duration::from_millis(100));
    }
    let leader = waiting.iter().position(Edger::is_leader).unwrap();
    waiting.remove(leader).signal("-KILL");
    waiting[0].wait_leader();
}

/// E4: a change in progress ends under the lock, and new ones are refused
/// meanwhile. The visits go on.
#[test]
fn the_leader_ends_its_changes_before_it_leaves() {
    let volume = Volume::new();
    volume.write_app(
        "page",
        &[("manifest.yaml", &page("page", "")), ("index.html", "page")],
    );
    let (release, started, go) = held_release(&volume);
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let reply = std::thread::scope(|scope| {
        let install = scope.spawn(|| first.install(&page_zip("slow", "slow page", &release)));
        wait_until("release", || started.exists(), || first.log());
        first.signal("-TERM");
        wait_until(
            "refusal",
            || {
                first
                    .try_call("POST", "/api/admin/workers/rescan", b"{}")
                    .is_some_and(|reply| reply.json()["code"] == "EDGER_STANDBY")
            },
            || first.log(),
        );
        assert_eq!(first.get("/page/").body, "page");
        std::thread::sleep(Duration::from_secs(1));
        assert!(!second.is_leader(), "{}", second.log());
        assert_eq!(second.get("/page/").body, "page");
        fs::write(&go, "").unwrap();
        install.join().unwrap()
    });
    assert_eq!(reply.status, 201, "{reply:?}");
    second.wait_leader();
    assert_eq!(second.get("/slow/").body, "slow page");
    assert_eq!(lines(&started), 1, "the release ran again");
    assert_eq!(first.wait_exit(), Some(0));
}

/// E4: a change that does not end in time keeps the lock until the process is
/// gone, and the exit is not later for it.
#[test]
fn a_change_that_does_not_end_keeps_the_lock_until_the_exit() {
    let volume = Volume::new();
    let (release, started, _go) = held_release(&volume);
    let mut first = Edger::start_with(&volume, &[("EDGER_HTTP_DRAIN_MS", "1500")]);
    let second = Edger::start(&volume);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            first.try_call(
                "POST",
                "/api/admin/workers/install",
                &page_zip("slow", "slow", &release),
            )
        });
        wait_until("release", || started.exists(), || first.log());
        let asked = Instant::now();
        first.signal("-TERM");
        wait_until(
            "end of the wait",
            || {
                first
                    .log()
                    .contains("the leader lock stays with this process")
            },
            || first.log(),
        );
        assert!(asked.elapsed() >= Duration::from_millis(1400));
        assert!(asked.elapsed() < Duration::from_secs(10));
        assert!(!first.log().contains("leader lock released"));
    });
    assert_eq!(first.wait_exit(), Some(0));
    // The orphan of the release does not hold the lock.
    wait_until(
        "takeover",
        || second.log().contains("the leader left"),
        || second.log(),
    );
}

/// E4: the client of an install goes away. Its `release` goes on, so the change
/// does too, and the lock waits for it.
#[test]
fn a_change_nobody_waits_for_still_holds_the_lock() {
    let volume = Volume::new();
    let (release, started, go) = held_release(&volume);
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let package = page_zip("gone", "gone page", &release);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, first.port)).unwrap();
    write!(
        client,
        "POST /api/admin/workers/install HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\ncontent-length: {}\r\n\r\n",
        package.len()
    )
    .unwrap();
    client.write_all(&package).unwrap();
    wait_until("release", || started.exists(), || first.log());
    drop(client);
    std::thread::sleep(Duration::from_millis(500));
    first.signal("-TERM");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        !second.log().contains("the leader left"),
        "{}",
        second.log()
    );
    fs::write(&go, "").unwrap();
    second.wait_leader();
    assert_eq!(second.get("/gone/").body, "gone page");
}

/// [boundary] A signal while the leader still boots, with another instance
/// already on standby: the release in progress ends first, under the lock.
#[test]
fn a_leader_stopped_during_its_boot_hands_over() {
    let volume = Volume::new();
    let (release, started, go) = held_release(&volume);
    volume.write_app(
        "slow",
        &[
            ("manifest.yaml", &page("slow", &release)),
            ("index.html", "slow page"),
        ],
    );
    let mut first = Edger::spawn(&volume, &[]);
    wait_until("release", || started.exists(), || first.log());
    let second = Edger::start(&volume);
    assert!(second.log().contains("the release did not run yet"));
    first.signal("-TERM");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!second.is_leader());
    fs::write(&go, "").unwrap();
    assert_eq!(first.wait_exit(), Some(143), "{}", first.log());
    second.wait_leader();
    assert_eq!(second.get("/slow/").body, "slow page");
    assert_eq!(lines(&started), 1, "the release ran twice");
}

/// [persist] The leader dies in the middle of an install: the other one leaves
/// the volume as a restart would, with the release run again.
#[test]
fn a_killed_leader_leaves_what_a_restart_would_find() {
    let volume = Volume::new();
    let (release, started, go) = held_release(&volume);
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            first.try_call(
                "POST",
                "/api/admin/workers/install",
                &page_zip("cut", "cut page", &release),
            )
        });
        wait_until("release", || started.exists(), || first.log());
        first.signal("-KILL");
    });
    first.wait_exit();
    wait_until("second release", || lines(&started) == 2, || second.log());
    // Not the leader before the release ends, and the app is not served.
    second.install(&page_zip("early", "x", "")).is_standby();
    assert_eq!(second.get("/cut/").status, 404);
    fs::write(&go, "").unwrap();
    second.wait_leader();
    assert_eq!(second.get("/cut/").body, "cut page");
    assert!(volume.apps().join("cut/.edger-release").exists());
    assert_eq!(second.install(&page_zip("early", "x", "")).status, 201);
}

/// E2: the `release` of the boot is for the leader. [boundary] A signal in the
/// middle of a takeover ends the instance within the drain limit.
#[test]
fn a_release_never_runs_on_standby_and_a_signal_cuts_a_takeover() {
    let volume = Volume::new();
    let (release, started, go) = held_release(&volume);
    let first = Edger::start(&volume);
    volume.write_app(
        "pending",
        &[
            ("manifest.yaml", &page("pending", &release)),
            ("index.html", "ready"),
        ],
    );
    let mut second = Edger::start_with(&volume, &[("EDGER_HTTP_DRAIN_MS", "1000")]);
    let third = Edger::start(&volume);
    assert!(!started.exists());
    assert_eq!(second.get("/pending/").status, 404);

    // Only `second` can take the lock: `third` is stopped meanwhile.
    third.signal("-STOP");
    first.signal("-KILL");
    wait_until("release", || started.exists(), || second.log());
    let asked = Instant::now();
    second.signal("-TERM");
    assert_eq!(second.wait_exit(), Some(0), "{}", second.log());
    assert!(asked.elapsed() < Duration::from_secs(10));
    assert!(
        !second.log().contains("role=\"leader\""),
        "{}",
        second.log()
    );
    assert!(!volume.apps().join("pending@1.0.0/.edger-release").exists());

    fs::write(&go, "").unwrap();
    third.signal("-CONT");
    third.wait_leader();
    assert_eq!(third.get("/pending/").body, "ready");
    assert_eq!(lines(&started), 2);
}

/// E5: what cannot be read again keeps the instance on standby, serving, and it
/// tries again.
#[test]
fn a_failed_reload_keeps_the_instance_serving_on_standby() {
    let volume = Volume::new();
    volume.write_app(
        "page",
        &[("manifest.yaml", &page("page", "")), ("index.html", "page")],
    );
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let policies = volume.apps().join(".edger-routing");
    fs::create_dir_all(&policies).unwrap();
    let broken = policies.join("broken.json");
    fs::write(&broken, "{").unwrap();
    first.signal("-KILL");
    wait_until(
        "warning",
        || second.log().contains("cannot read the state again"),
        || second.log(),
    );
    assert!(!second.is_leader());
    assert_eq!(second.get("/page/").body, "page");
    assert_eq!(second.get("/ready").status, 200);
    second.install(&page_zip("new", "new", "")).is_standby();
    fs::remove_file(&broken).unwrap();
    second.wait_leader();
    assert_eq!(second.install(&page_zip("new", "new", "")).status, 201);
}

/// E5: one app that no longer loads does not go down with the switch, and does
/// not stop it either.
#[test]
fn an_app_that_no_longer_loads_goes_on_as_it_was() {
    let volume = Volume::new();
    let extra = "base: /mounted\n";
    let dir = volume.write_app(
        "page",
        &[
            ("manifest.yaml", &page("page", extra)),
            ("index.html", "page"),
        ],
    );
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let served = second.get("/mounted/");
    assert_eq!(served.status, 200, "{served:?}");
    fs::write(dir.join("manifest.yaml"), "name: [broken").unwrap();
    first.signal("-KILL");
    second.wait_leader();
    assert_eq!(second.get("/mounted/").body, served.body);
    assert!(
        second
            .log()
            .contains("stays as this instance already serves it"),
        "{}",
        second.log()
    );
}

/// E7: where the lock does not work, an instance alone goes on as before it.
#[test]
fn an_instance_alone_leads_where_the_lock_does_not_work() {
    let volume = Volume::new();
    // In the way of the lock directory; the other databases go elsewhere.
    fs::write(volume.apps().join(".edger"), "").unwrap();
    let swap = volume
        .apps()
        .join(".edger-swaps/removed-gone-111122223333444455556666");
    fs::create_dir_all(&swap).unwrap();
    let vault = volume.path("vault.db");
    let edger = Edger::start_with(
        &volume,
        &[("EDGER_APP_SECRETS_DB", vault.to_str().unwrap())],
    );
    assert!(edger.is_leader());
    assert!(
        edger.log().contains("the leader lock does not work here"),
        "{}",
        edger.log()
    );
    assert_eq!(edger.install(&page_zip("app", "app", "")).status, 201);
    assert_eq!(edger.get("/app/").body, "app");
    // Another one could be in the middle of this swap.
    assert!(swap.exists());
    assert!(edger.log().contains("without the leader lock nothing here"));
}

/// F3: a lock file that cannot be opened may be held. The instance stands by,
/// serves, says so now and then, and leads once it can take the lock.
#[test]
#[ignore = "takes over a minute: it waits for the second warning"]
fn a_lock_without_permission_keeps_the_instance_on_standby() {
    let volume = Volume::new();
    volume.write_app(
        "page",
        &[("manifest.yaml", &page("page", "")), ("index.html", "page")],
    );
    let first = Edger::start(&volume);
    let lock = volume.apps().join(".edger/leader.lock");
    let mode = |mode| fs::set_permissions(&lock, fs::Permissions::from_mode(mode)).unwrap();
    mode(0);
    let second = Edger::start(&volume);
    assert!(first.is_leader());
    assert!(!second.is_leader(), "{}", second.log());
    let warned = || second.log().matches("cannot be opened").count();
    assert_eq!(warned(), 1, "{}", second.log());
    second.install(&page_zip("new", "new", "")).is_standby();
    let started = Instant::now();
    while warned() < 2 {
        assert_eq!(second.get("/page/").body, "page");
        assert!(started.elapsed() < Duration::from_secs(70));
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(started.elapsed() > Duration::from_secs(50), "too often");
    first.signal("-KILL");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!second.is_leader());
    mode(0o600);
    second.wait_leader();
    assert_eq!(second.install(&page_zip("new", "new", "")).status, 201);
}

/// E7 and class variants: a first root that is read-only, with a second one.
#[test]
fn a_read_only_root_still_boots_as_the_leader() {
    let volume = Volume::new();
    volume.write_app(
        "page",
        &[("manifest.yaml", &page("page", "")), ("index.html", "page")],
    );
    let other = volume.path("other");
    fs::create_dir(&other).unwrap();
    let vault = volume.path("vault.db");
    let roots = format!("{}:{}", volume.apps().display(), other.display());
    fs::set_permissions(volume.apps(), fs::Permissions::from_mode(0o555)).unwrap();
    let edger = Edger::start_with(
        &volume,
        &[
            ("RUNTIME_WORKER_DIRS", &roots),
            ("EDGER_APP_SECRETS_DB", vault.to_str().unwrap()),
        ],
    );
    let (leader, page) = (edger.is_leader(), edger.get("/page/").body);
    fs::set_permissions(volume.apps(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(leader, "{}", edger.log());
    assert_eq!(page, "page");
}

/// Class variant: instances on other roots do not see each other.
#[test]
fn instances_on_different_roots_all_lead() {
    let volumes = [Volume::new(), Volume::new(), Volume::new()];
    let edgers: Vec<_> = volumes.iter().map(Edger::start).collect();
    assert!(edgers.iter().all(Edger::is_leader));
}

// --- cron ------------------------------------------------------------------

/// E3: only the leader runs the cron, and the next one goes on with it.
#[test]
fn the_cron_runs_only_on_the_leader() {
    let volume = Volume::new();
    volume.write_app(
        "tick",
        &[
            (
                "manifest.yaml",
                &page("tick", "cron:\n  - schedule: \"@every 1s\"\n    path: /\n"),
            ),
            ("index.html", "tick"),
        ],
    );
    let ticks = |edger: &Edger| edger.log().matches("cron dispatched").count();
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let from = ticks(&first);
    wait_until("ticks", || ticks(&first) >= from + 3, || first.log());
    assert_eq!(ticks(&second), 0, "{}", second.log());
    let jobs = second.get("/api/admin/cron/jobs").json();
    assert_eq!(jobs["enabled"], false, "{jobs}");

    first.signal("-TERM");
    let left = Instant::now();
    wait_until("ticks", || ticks(&second) > 0, || second.log());
    assert!(
        left.elapsed() < Duration::from_secs(8),
        "{:?}",
        left.elapsed()
    );
    assert_eq!(first.wait_exit(), Some(0));
}

/// Answers every call of a job and records when it was running.
struct Witness {
    port: u16,
    /// `(job calls in progress, most seen at once, calls ended)`.
    seen: Arc<Mutex<(usize, usize, usize)>>,
}

impl Witness {
    fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new((0, 0, 0)));
        let shared = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut raw = [0; 1024];
                let read = stream.read(&mut raw).unwrap_or(0);
                {
                    let mut seen = shared.lock().unwrap();
                    if raw[..read].starts_with(b"GET /start") {
                        seen.0 += 1;
                        seen.1 = seen.1.max(seen.0);
                    } else {
                        seen.0 -= 1;
                        seen.2 += 1;
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        Self { port, seen }
    }

    fn seen(&self) -> (usize, usize, usize) {
        *self.seen.lock().unwrap()
    }
}

/// E3 and E4: a job in progress at the signal ends before the other instance
/// runs it.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_job_never_runs_in_both_instances() {
    let witness = Witness::start();
    let volume = Volume::new();
    let manifest = "name: job\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\ntimeout: 30s\nallowNet: [127.0.0.1]\ncron:\n  - schedule: \"@every 1s\"\n    path: /run\n";
    let source = format!(
        "Deno.serve(async () => {{
           await fetch('http://127.0.0.1:{port}/start');
           await new Promise((done) => setTimeout(done, 2500));
           await fetch('http://127.0.0.1:{port}/end');
           return new Response('ok');
         }});",
        port = witness.port
    );
    volume.write_app("job", &[("manifest.yaml", manifest), ("index.ts", &source)]);
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    wait_until("a job", || witness.seen().2 >= 1, || first.log());
    wait_until(
        "a job in progress",
        || witness.seen().0 == 1,
        || first.log(),
    );
    first.signal("-TERM");
    let ended = witness.seen().2;
    wait_until(
        "jobs of the second",
        || witness.seen().2 >= ended + 3,
        || second.log(),
    );
    assert_eq!(witness.seen().1, 1, "two jobs at once");
    assert!(second.log().contains("cron dispatched"));
    assert_eq!(first.wait_exit(), Some(0));
}

/// E3 and E4: a job that passes the grace of the cron is aborted, but the app
/// may go on with it: the lock waits for the end of the process.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_job_that_does_not_end_keeps_the_lock_until_the_exit() {
    let witness = Witness::start();
    let volume = Volume::new();
    let manifest = "name: job\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\ntimeout: 60s\nallowNet: [127.0.0.1]\ncron:\n  - schedule: \"@every 1s\"\n    path: /run\n";
    let source = format!(
        "Deno.serve(async () => {{
           await fetch('http://127.0.0.1:{}/start');
           await new Promise((done) => setTimeout(done, 40000));
           return new Response('ok');
         }});",
        witness.port
    );
    volume.write_app("job", &[("manifest.yaml", manifest), ("index.ts", &source)]);
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    wait_until("a job", || witness.seen().0 == 1, || first.log());
    let asked = Instant::now();
    first.signal("-TERM");
    while !first.exited() {
        assert_eq!(witness.seen().1, 1, "two jobs at once");
        assert!(asked.elapsed() < Duration::from_secs(36), "{}", first.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(first
        .log()
        .contains("the leader lock stays with this process"));
    second.wait_leader();
}

// --- processes of the apps ---------------------------------------------------

/// With a `warmup`: without one, a visit that arrives while a prewarm starts the
/// only process is not woken when it is up, and gets its queue timeout.
fn deno_app(text: &str) -> Vec<u8> {
    zip(&[
        (
            "manifest.yaml",
            "name: live\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\nttl: 300s\nminProcesses: 1\nwarmup:\n  path: /\n",
        ),
        (
            "index.ts",
            &format!("Deno.serve(() => new Response('{text}'));"),
        ),
    ])
}

/// E5: a version replaced in place by the last leader. The process the new one
/// has up runs the old files, and the manifest is the same.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_version_replaced_in_place_is_served_by_the_new_leader() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    assert_eq!(first.install(&deno_app("one")).status, 201);
    let second = Edger::start(&volume);
    assert_eq!(second.get("/live/").body, "one");
    let again = first.call(
        "POST",
        "/api/admin/workers/live/files?version=1.0.0",
        &deno_app("two"),
    );
    assert_eq!(again.status, 200, "{again:?}");
    assert_eq!(second.get("/live/").body, "one");
    first.signal("-TERM");
    second.wait_leader();
    let reply = second.get("/live/");
    assert_eq!(reply.body, "two", "{}", second.log());
}

/// [hostile] and [lifetime]: an app reaches the lock by no path, its process
/// does not have it open, and does not hold it after the `edger` dies.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn an_app_cannot_touch_the_lock_nor_outlive_it() {
    let volume = Volume::new();
    let source = r#"
        const lock = new URL("../.edger/leader.lock", import.meta.url).pathname;
        const direct = Deno.env.get("LOCK");
        const tries = {
          read: (path) => Deno.readTextFile(path),
          stat: (path) => Deno.stat(path),
          flock: async (path) => { const f = await Deno.open(path); await f.lock(true); },
          write: (path) => Deno.writeTextFile(path, "x"),
          remove: (path) => Deno.remove(path),
          rename: (path) => Deno.rename(path, path + ".old"),
          link: (path) => Deno.symlink(path, "leader"),
          rmdir: (path) => Deno.remove(path.replace(/\/[^/]*$/, ""), { recursive: true }),
        };
        Deno.serve(async () => {
          const out = [];
          for (const path of [lock, direct]) for (const [name, attempt] of Object.entries(tries)) {
            try { await attempt(path); out.push(name + ":done"); }
            catch (error) { out.push(name + ":" + error.name); }
          }
          return Response.json({ pid: Deno.pid, out });
        });
    "#;
    let lock = volume.apps().join(".edger/leader.lock");
    let manifest = format!(
        "name: spy\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\nttl: 300s\nenv:\n  LOCK: {}\n",
        lock.display()
    );
    volume.write_app("spy", &[("manifest.yaml", &manifest), ("index.ts", source)]);
    let mut first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let reply = first.get("/spy/");
    assert_eq!(reply.status, 200, "{reply:?}");
    let reply = reply.json();
    let out = reply["out"].as_array().unwrap();
    assert_eq!(out.len(), 16, "{reply}");
    for attempt in out {
        let attempt = attempt.as_str().unwrap();
        assert!(
            attempt.ends_with(":NotCapable") || attempt.ends_with(":PermissionDenied"),
            "{attempt}"
        );
    }
    assert!(lock.exists());

    let deno = reply["pid"].as_u64().unwrap();
    let open: Vec<_> = fs::read_dir(format!("/proc/{deno}/fd"))
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .collect();
    assert!(!open.is_empty());
    assert!(!open.contains(&lock.canonicalize().unwrap()), "{open:?}");

    first.signal("-KILL");
    first.wait_exit();
    second.wait_leader();
}

/// An app that tells which process answers and the secret it started with.
const SECRET_APP: &str = "const token = Deno.env.get('TOKEN') ?? null;
Deno.serve(() => Response.json({ pid: Deno.pid, token }));";

fn secret_manifest(name: &str, extra: &str) -> String {
    format!(
        "name: \"{name}\"\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\nttl: 300s\nsecrets: [TOKEN]\n{extra}"
    )
}

impl Edger {
    #[track_caller]
    fn put_token(&self, app: &str, value: &str) {
        let path = format!(
            "/api/admin/workers/{}/secrets/TOKEN",
            app.replace('/', "%2F")
        );
        let body = json!({ "value": value }).to_string();
        let reply = self.call("PUT", &path, body.as_bytes());
        assert!(reply.status < 300, "{app}: {reply:?}");
    }

    /// `(pid, token)` of the process that answers for `app`.
    #[track_caller]
    fn process(&self, app: &str) -> (u64, Value) {
        let reply = self.get(&format!("/{app}/"));
        assert_eq!(reply.status, 200, "{app}: {reply:?}\n{}", self.log());
        let body = reply.json();
        (body["pid"].as_u64().unwrap(), body["token"].clone())
    }
}

/// EDG-115 F1: a secret is only in the environment of the process, so the ones
/// that changed while the instance stood by start again, and no other does.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_secret_changed_during_the_standby_reaches_the_new_leader() {
    let volume = Volume::new();
    let apps = [
        "swapped", "back", "created", "removed", "kept", "none", "@a/app", "@b/app", "cold",
    ];
    for app in apps {
        volume.write_app(
            &app.replace(['@', '/'], "-"),
            &[
                ("manifest.yaml", &secret_manifest(app, "")),
                ("index.ts", SECRET_APP),
            ],
        );
    }
    let mut first = Edger::start(&volume);
    let without = ["created", "none"];
    for app in apps.iter().filter(|app| !without.contains(app)) {
        first.put_token(app, "old");
    }
    let second = Edger::start(&volume);
    let before: BTreeMap<_, _> = apps
        .iter()
        .filter(|app| **app != "cold")
        .map(|app| (*app, second.process(app)))
        .collect();
    assert_eq!(before["swapped"].1, "old");
    assert_eq!(before["created"].1, Value::Null);

    first.put_token("swapped", "between");
    first.put_token("swapped", "new");
    let recycled = first.call(
        "POST",
        "/api/admin/workers/swapped/recycle?version=1.0.0",
        &[],
    );
    assert_eq!(recycled.status, 200, "{recycled:?}");
    assert_eq!(first.process("swapped").1, "new");
    first.put_token("back", "other");
    first.put_token("back", "old");
    first.put_token("created", "new");
    first.put_token("@a/app", "new");
    first.put_token("cold", "new");
    let removed = first.call("DELETE", "/api/admin/workers/removed/secrets/TOKEN", &[]);
    assert!(removed.status < 300, "{removed:?}");
    assert_eq!(second.process("swapped"), before["swapped"]);

    // Visits all along: from the moment it leads, none gets the old value, not
    // even from a process that started during the switch.
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for app in ["swapped", "cold"] {
            let (second, done) = (&second, &done);
            scope.spawn(move || {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let leads = second.is_leader();
                    let (_, token) = second.process(app);
                    assert!(!leads || token == "new", "{app}: {token} on the leader");
                }
            });
        }
        first.signal("-TERM");
        second.wait_leader();
        std::thread::sleep(Duration::from_millis(500));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
    });

    let after = |app| second.process(app);
    for (app, token) in [
        ("swapped", json!("new")),
        ("created", json!("new")),
        ("removed", Value::Null),
        ("@a/app", json!("new")),
        ("back", json!("old")),
        ("cold", json!("new")),
    ] {
        assert_eq!(after(app).1, token, "{app}");
    }
    for app in ["kept", "none", "@b/app"] {
        assert_eq!(after(app), before[app], "{app} started again");
    }
    assert_ne!(after("swapped").0, before["swapped"].0);
    assert_eq!(first.wait_exit(), Some(0));
}

/// A WASM app that answers with its environment (`TOKEN=...` and a NUL).
const SECRET_WASM: &str = r#"(module
  (import "wasi_snapshot_preview1" "environ_sizes_get" (func $sizes (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_get" (func $get (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 40012) "[[\"content-type\",\"text/plain\"]]")
  (func (export "edger_alloc") (param i32) (result i32) (i32.const 49000))
  (func (export "edger_handle") (param i32 i32) (result i64)
    (drop (call $sizes (i32.const 1000) (i32.const 1004)))
    (drop (call $get (i32.const 2000) (i32.const 40043)))
    (i32.store16 (i32.const 40000) (i32.const 200))
    (i32.store (i32.const 40004) (i32.const 31))
    (i32.store (i32.const 40008) (i32.load (i32.const 1004)))
    (i64.or
      (i64.shl
        (i64.extend_i32_u (i32.add (i32.const 43) (i32.load (i32.const 1004))))
        (i64.const 32))
      (i64.const 40000))))"#;

/// F1, class variant: a WASM app reads its secrets at each execution, so the one
/// on standby has the new value before the switch and after it.
#[test]
fn a_wasm_app_reads_the_new_secret_without_a_new_start() {
    let volume = Volume::new();
    let manifest = "name: wasm\nversion: 1.0.0\nkind: wasm\nentrypoint: index.wat\nttl: 300s\nsecrets: [TOKEN]\n";
    volume.write_app(
        "wasm",
        &[("manifest.yaml", manifest), ("index.wat", SECRET_WASM)],
    );
    let first = Edger::start(&volume);
    first.put_token("wasm", "old");
    let second = Edger::start(&volume);
    let token = |edger: &Edger| {
        let reply = edger.get("/wasm/");
        assert_eq!(reply.status, 200, "{reply:?}\n{}", edger.log());
        reply.body
    };
    assert!(token(&second).contains("TOKEN=old"));
    first.put_token("wasm", "new");
    assert!(token(&second).contains("TOKEN=new"));
    first.signal("-KILL");
    second.wait_leader();
    assert!(token(&second).contains("TOKEN=new"));
}

/// F1, [boundary]: the secret changes after the first process of the instance on
/// standby got it and before its boot ends.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_secret_changed_while_the_standby_boots_reaches_the_new_leader() {
    // Each start of the app asks here and waits for the answer.
    let gate = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = gate.local_addr().unwrap().port();
    let open = |mut start: TcpStream| {
        let _ = start.read(&mut [0; 1024]);
        start
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .unwrap();
    };
    let volume = Volume::new();
    let source = format!("await fetch('http://127.0.0.1:{port}/');\n{SECRET_APP}");
    volume.write_app(
        "early",
        &[
            (
                "manifest.yaml",
                &secret_manifest(
                    "early",
                    "minProcesses: 1\ntimeout: 30s\nwarmup:\n  path: /\nallowNet: [127.0.0.1]\n",
                ),
            ),
            ("index.ts", &source),
        ],
    );
    let mut first = Edger::spawn(&volume, &[]);
    open(gate.accept().unwrap().0);
    first.wait_ready();
    first.put_token("early", "old");
    let mut second = Edger::spawn(&volume, &[]);
    let start = gate.accept().unwrap().0;
    first.put_token("early", "new");
    open(start);
    second.wait_ready();
    // Every later start is let through.
    std::thread::spawn(move || {
        for start in gate.incoming() {
            open(start.unwrap());
        }
    });
    assert_eq!(second.process("early").1, "old");
    first.signal("-TERM");
    second.wait_leader();
    assert_eq!(second.process("early").1, "new");
}

/// E1.1: a manifest edited on the volume, with no new revision, changes the
/// environment too.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_manifest_changed_by_hand_reaches_the_new_leader() {
    let volume = Volume::new();
    let source = "Deno.serve(() => new Response(Deno.env.get('MODE')));";
    let manifest = |mode: &str| {
        format!("name: mode\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\nttl: 300s\nenv:\n  MODE: {mode}\n")
    };
    let dir = volume.write_app(
        "mode",
        &[("manifest.yaml", &manifest("one")), ("index.ts", source)],
    );
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    assert_eq!(second.get("/mode/").body, "one");
    fs::write(dir.join("manifest.yaml"), manifest("two")).unwrap();
    first.signal("-KILL");
    second.wait_leader();
    assert_eq!(second.get("/mode/").body, "two");
}

/// F1, [persist]: the vault cannot be read at the comparison. The instance goes
/// on serving on standby, says so, and leads when it can read it.
#[test]
fn a_vault_that_cannot_be_read_holds_the_takeover() {
    let volume = Volume::new();
    volume.write_app(
        "page",
        &[("manifest.yaml", &page("page", "")), ("index.html", "page")],
    );
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let vault = rusqlite::Connection::open(volume.apps().join(".edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    first.signal("-KILL");
    wait_until(
        "warning",
        || second.log().contains("cannot read the state again"),
        || second.log(),
    );
    assert!(!second.is_leader());
    assert_eq!(second.get("/page/").body, "page");
    second.install(&page_zip("new", "new", "")).is_standby();
    vault.execute_batch("ROLLBACK").unwrap();
    second.wait_leader();
    assert_eq!(second.get("/page/").body, "page");
}

/// F1, [persist]: the vault could not be read at the start of the standby, so
/// nothing is known to be the same.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_vault_not_read_at_the_boot_starts_every_process_again() {
    let volume = Volume::new();
    volume.write_app(
        "app",
        &[
            ("manifest.yaml", &secret_manifest("app", "")),
            ("index.ts", SECRET_APP),
        ],
    );
    let first = Edger::start(&volume);
    first.put_token("app", "old");
    let vault = volume.apps().join(".edger/app-secrets.db");
    let hidden = "ALTER TABLE app_secrets RENAME COLUMN nonce TO hidden";
    let shown = "ALTER TABLE app_secrets RENAME COLUMN hidden TO nonce";
    let edit = |sql| {
        rusqlite::Connection::open(&vault)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    };
    edit(hidden);
    let second = Edger::start(&volume);
    assert!(
        second
            .log()
            .contains("cannot read the app secrets or the databases"),
        "{}",
        second.log()
    );
    edit(shown);
    let before = second.process("app");
    assert_eq!(before.1, "old");
    first.signal("-KILL");
    second.wait_leader();
    let after = second.process("app");
    assert_eq!(after.1, "old");
    assert_ne!(after.0, before.0);
}

// --- databases ---------------------------------------------------------------

/// E6: both processes write the same file at the same time (keys on the leader,
/// sessions on both), and each sees the writes of the other.
#[test]
fn keys_and_sessions_are_shared_by_two_live_processes() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let login = |edger: &Edger| {
        let body = json!({ "username": "root", "password": PASSWORD }).to_string();
        let reply = edger.call("POST", "/api/admin/login", body.as_bytes());
        assert_eq!(reply.status, 200, "{reply:?}");
        reply.json()["token"].as_str().unwrap().to_string()
    };
    let key = |name: String| {
        let body = json!({
            "name": name, "role": "operator", "permissions": ["workers:read"],
        });
        let reply = first.call("POST", "/api/admin/keys", body.to_string().as_bytes());
        assert!(reply.status < 300, "{reply:?}");
        reply.json()
    };
    let status = |edger: &Edger, token: &str| {
        edger
            .try_call_as(token, "GET", "/api/admin/workers", &[])
            .unwrap()
            .status
    };
    std::thread::scope(|scope| {
        let keys = scope.spawn(|| {
            for number in 0..40 {
                key(format!("key-{number}"));
            }
        });
        for edger in [&first, &second] {
            scope.spawn(move || {
                for _ in 0..4 {
                    login(edger);
                }
            });
        }
        keys.join().unwrap();
    });
    let session = login(&second);
    assert_eq!(status(&first, &session), 200);
    let listed = second.get("/api/admin/keys").body;
    assert!(listed.contains("key-39"), "{listed}");

    // Never used on the second one: refused there at once.
    let created = key("short".into());
    let token = created["rawKey"].as_str().unwrap();
    let id = created["key"]["id"].as_u64().unwrap();
    assert_eq!(status(&first, token), 200);
    let revoked = first.call("POST", &format!("/api/admin/keys/{id}/revoke"), &[]);
    assert!(revoked.status < 300, "{revoked:?}");
    assert_eq!(status(&first, token), 401);
    assert_eq!(status(&second, token), 401);
}

/// Neither instance stops writing to the file of the console, and another
/// connection holds a change most of the time: nothing is refused for that.
#[test]
fn console_changes_work_while_two_live_processes_write() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let ends = Instant::now() + Duration::from_secs(12);
    let done = AtomicBool::new(false);
    let ok = |reply: Reply| {
        assert!(reply.status < 300, "{reply:?}");
        reply.json()
    };
    let login = |edger: &Edger, name: &str, password: &str| {
        let body = json!({ "username": name, "password": password }).to_string();
        let reply = ok(edger.call("POST", "/api/admin/login", body.as_bytes()));
        reply["token"].as_str().unwrap().to_string()
    };
    std::thread::scope(|scope| {
        // Only the leader changes keys and users; on standby there are logins.
        let keys = scope.spawn(|| {
            for number in 0.. {
                if done.load(Ordering::Relaxed) {
                    return number;
                }
                let name = format!("key-{number}");
                let body =
                    json!({ "name": name, "role": "operator", "permissions": ["workers:read"] });
                let key = ok(first.call("POST", "/api/admin/keys", body.to_string().as_bytes()));
                let path = format!("/api/admin/keys/{}", key["key"]["id"]);
                ok(first.call("POST", &format!("{path}/revoke"), &[]));
                ok(first.call("DELETE", &path, &[]));
            }
            unreachable!()
        });
        let logins = scope.spawn(|| {
            for number in 0.. {
                if done.load(Ordering::Relaxed) {
                    return number;
                }
                let token = login(&second, "root", PASSWORD);
                let reply = second.try_call_as(&token, "POST", "/api/admin/logout", &[]);
                assert!(
                    reply.as_ref().is_some_and(|it| it.status < 300),
                    "{reply:?}"
                );
            }
            unreachable!()
        });
        scope.spawn(|| {
            let other = rusqlite::Connection::open(volume.path("keys.db")).unwrap();
            while !done.load(Ordering::Relaxed) {
                other.execute_batch("BEGIN IMMEDIATE").unwrap();
                std::thread::sleep(Duration::from_millis(60));
                other.execute_batch("COMMIT").unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let changes = scope.spawn(|| {
            let mut round = 0;
            while Instant::now() < ends || round < 3 {
                let name = format!("user-{round}");
                let body = json!({
                    "username": name, "password": PASSWORD,
                    "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"],
                });
                let user = ok(first.call("POST", "/api/admin/users", body.to_string().as_bytes()));
                let temporary = login(&second, &name, PASSWORD);
                let body = json!({ "current": PASSWORD, "new": NEW_PASSWORD }).to_string();
                let path = "/api/admin/me/password";
                let reply = first.try_call_as(&temporary, "POST", path, body.as_bytes());
                ok(reply.unwrap());
                login(&second, &name, NEW_PASSWORD);
                let sessions = ok(first.call("GET", "/api/admin/sessions", &[]));
                for session in sessions["sessions"].as_array().unwrap() {
                    if session["username"] == name.as_str() {
                        let id = session["id"].as_str().unwrap();
                        ok(first.call("DELETE", &format!("/api/admin/sessions/{id}"), &[]));
                    }
                }
                ok(first.call(
                    "DELETE",
                    &format!("/api/admin/users/{}", user["user"]["id"]),
                    &[],
                ));
                round += 1;
            }
            round
        });
        let changes = changes.join();
        done.store(true, Ordering::Relaxed);
        let (keys, logins) = (keys.join().unwrap(), logins.join().unwrap());
        let changes = changes.unwrap();
        eprintln!("{keys} keys, {logins} logins, {changes} users");
        assert!(keys > 0 && logins > 0);
    });
}

/// E6: a revoked key that the instance on standby had in its cache is refused
/// at the end of the cache time (60 s), and at once when it takes over.
#[test]
#[ignore = "takes over a minute: it waits for the key cache"]
fn a_revoked_key_ends_on_standby_with_the_cache_and_at_the_takeover() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let third = Edger::start(&volume);
    let key = |name: &str| {
        let body = json!({ "name": name, "role": "operator", "permissions": ["workers:read"] });
        let created = first
            .call("POST", "/api/admin/keys", body.to_string().as_bytes())
            .json();
        let id = created["key"]["id"].as_u64().unwrap();
        (id, created["rawKey"].as_str().unwrap().to_string())
    };
    let status = |edger: &Edger, token: &str| {
        edger
            .try_call_as(token, "GET", "/api/admin/workers", &[])
            .unwrap()
            .status
    };
    let (id, token) = key("cached");
    let cached = Instant::now();
    assert_eq!(status(&second, &token), 200);
    first.call("POST", &format!("/api/admin/keys/{id}/revoke"), &[]);
    while status(&second, &token) == 200 {
        assert!(cached.elapsed() < Duration::from_secs(62), "still valid");
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!("the revoked key ended after {:?}", cached.elapsed());

    let (id, token) = key("taken-over");
    for edger in [&second, &third] {
        assert_eq!(status(edger, &token), 200);
    }
    first.call("POST", &format!("/api/admin/keys/{id}/revoke"), &[]);
    first.signal("-KILL");
    wait_until(
        "leader",
        || second.is_leader() || third.is_leader(),
        || second.log(),
    );
    let leader = if second.is_leader() { &second } else { &third };
    assert_eq!(status(leader, &token), 401);
}

/// E6 and [boundary]: instances that start together on the file of an older
/// version add its columns and the root user once.
#[test]
fn a_console_store_from_before_is_opened_by_many_at_once() {
    use edger_orchestrator::ConsoleAuthService;
    for _ in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE console_users (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                   password_hash TEXT NOT NULL,
                   active INTEGER NOT NULL DEFAULT 1,
                   created_at INTEGER NOT NULL DEFAULT 0,
                   password_changed_at INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();
        let start = std::sync::Barrier::new(4);
        let seeded = std::thread::scope(|scope| {
            let opened: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let service = ConsoleAuthService::open(&path).unwrap();
                        let seeded = service.seed_root_if_empty(Some(PASSWORD)).unwrap();
                        assert!(service.has_root_user().unwrap());
                        seeded
                    })
                })
                .collect();
            opened
                .into_iter()
                .map(|opened| opened.join().unwrap())
                .filter(|seeded| *seeded)
                .count()
        });
        assert_eq!(seeded, 1);
    }
}

/// E6: a secret written by the leader is in the vault the other one reads.
#[test]
fn secrets_written_by_the_leader_are_seen_on_standby() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let path = "/api/admin/workers/app/secrets";
    let body = br#"{"value":"hidden"}"#;
    second
        .call("PUT", &format!("{path}/TOKEN"), body)
        .is_standby();
    let before = second.get(path);
    assert!(!before.body.contains("TOKEN"), "{before:?}");
    let written = first.call("PUT", &format!("{path}/TOKEN"), body);
    assert!(written.status < 300, "{written:?}");
    let after = second.get(path);
    assert!(
        after.body.contains("TOKEN"),
        "{after:?}, after {written:?}\n{}",
        second.log()
    );
}

const SQLITE_CHILD: &str = "EDGER_TEST_SQLITE_CHILD";

/// E6: the vault and the sqld ledger, opened and written by two processes at the
/// same time. The child is this same test in another process.
#[test]
fn the_vault_and_the_ledger_take_writes_of_two_processes() {
    use edger_orchestrator::sqld_registry::{SqldProvisionRegistry, SqldRegistryOwner};
    use edger_orchestrator::{load_master_key_file, AppSecretVault};
    const ROUNDS: usize = 40;
    const QUOTA: u64 = 16 * 1024 * 1024;

    let work = |dir: &Path, who: &str| {
        let key = || load_master_key_file(&dir.join("master")).unwrap();
        let vault = AppSecretVault::open(dir.join("vault.db"), key()).unwrap();
        let ledger =
            SqldProvisionRegistry::open(&dir.join("ledger.db"), key(), QUOTA * 1000).unwrap();
        for round in 0..ROUNDS {
            vault.set(who, "TOKEN", &round.to_string()).unwrap();
            let worker = format!("{who}-{round}");
            for worker in [worker.as_str(), &format!("shared-{round}")] {
                let owner = SqldRegistryOwner {
                    worker,
                    rbac_namespace: None,
                };
                ledger.ensure_intent(&owner, QUOTA).unwrap();
            }
            // Both add one to the same value; a lost swap reads again.
            loop {
                let old = vault.get("both", "COUNT");
                let old = old.as_ref().map(|value| value.as_str());
                let next = old.map_or(1, |value| value.parse::<usize>().unwrap() + 1);
                if vault
                    .compare_and_set("both", "COUNT", old, &next.to_string())
                    .unwrap()
                {
                    break;
                }
            }
        }
    };
    if let Some(dir) = std::env::var_os(SQLITE_CHILD) {
        return work(Path::new(&dir), "child");
    }
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.path().join("master"), [42u8; 32]).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_vault_and_the_ledger_take_writes_of_two_processes",
        ])
        .env(SQLITE_CHILD, dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    work(dir.path(), "parent");
    let child = child.wait_with_output().unwrap();
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );

    let key = || load_master_key_file(&dir.path().join("master")).unwrap();
    let vault = AppSecretVault::open(dir.path().join("vault.db"), key()).unwrap();
    let count = vault.get("both", "COUNT").unwrap();
    assert_eq!(count.as_str(), (2 * ROUNDS).to_string());
    let ledger = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    let table: String = ledger
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND sql LIKE '%sql_namespace%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let rows: usize = ledger
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap() as usize;
    assert_eq!(rows, 3 * ROUNDS, "own, own of the child, and shared once");
}

// --- EDG-122 and EDG-142 -----------------------------------------------------------------

impl Edger {
    /// Send the head of an install and `sent` bytes of `package`, and close the
    /// connection after `stay`.
    fn install_and_leave(&self, package: &[u8], sent: usize, stay: Duration) {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        write!(
            client,
            "POST /api/admin/workers/install HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\ncontent-length: {}\r\n\r\n",
            package.len()
        )
        .unwrap();
        client.write_all(&package[..sent]).unwrap();
        std::thread::sleep(stay);
    }
}

/// EDG-142 [E1]: the client leaves 100 ms after it sent the package, during a
/// `release` of two seconds. The version goes on air, and a restart finds it.
#[test]
fn an_install_goes_on_when_its_connection_closes() {
    let volume = Volume::new();
    let mut edger = Edger::start(&volume);
    let package = page_zip("slow", "slow page", "release: sleep 2\n");
    edger.install_and_leave(&package, package.len(), Duration::from_millis(100));
    let served = |edger: &Edger| edger.get("/slow/").body == "slow page";
    assert!(!served(&edger), "before its release");
    wait_until("version on air", || served(&edger), || edger.log());
    let swaps = volume.apps().join(".edger-swaps");
    assert_eq!(fs::read_dir(swaps).map_or(0, |left| left.count()), 0);
    edger.signal("-TERM");
    assert_eq!(edger.wait_exit(), Some(0));
    let again = Edger::start(&volume);
    assert!(served(&again), "{}", again.log());
}

/// [lifetime] A client that leaves with half of its package sent does not hold
/// the change: the exit has nothing to wait for.
#[test]
fn half_a_package_holds_nothing() {
    let volume = Volume::new();
    let mut edger = Edger::start(&volume);
    let package = page_zip("half", "half", "");
    edger.install_and_leave(&package, package.len() / 2, Duration::from_millis(200));
    std::thread::sleep(Duration::from_millis(300));
    edger.signal("-TERM");
    assert_eq!(edger.wait_exit(), Some(0));
    let log = edger.log();
    assert!(log.contains("leader lock released"), "{log}");
    assert!(!log.contains("changes still in progress"), "{log}");
    assert!(!volume.apps().join("half@1.0.0").exists());
}

/// [persist] EdgeR dies during an unattended install: the next start runs the
/// `release` again and serves the version, as with a client.
#[test]
fn a_death_during_an_unattended_install_is_resolved_by_the_next_start() {
    let volume = Volume::new();
    let (release, started, go) = held_release(&volume);
    let first = Edger::start(&volume);
    let package = page_zip("cut", "cut page", &release);
    first.install_and_leave(&package, package.len(), Duration::from_millis(100));
    wait_until("release", || started.exists(), || first.log());
    first.signal("-KILL");
    fs::write(&go, "").unwrap();
    let second = Edger::start(&volume);
    assert_eq!(second.get("/cut/").body, "cut page", "{}", second.log());
    assert_eq!(lines(&started), 2, "the release of the next start");
}

/// EDG-122 [E4]: the vault breaks during the standby and stays broken. The
/// instance leads a minute after the leader left, and no old process goes on.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN), and takes over a minute"]
fn a_vault_that_stays_unreadable_holds_the_takeover_for_a_minute() {
    let volume = Volume::new();
    let manifest = secret_manifest("app", "").replace("secrets: [TOKEN]\n", "");
    let files = [
        ("manifest.yaml", manifest.as_str()),
        ("index.ts", SECRET_APP),
    ];
    volume.write_app("app", &files);
    let first = Edger::start(&volume);
    let second = Edger::start(&volume);
    let old = second.process("app").0;
    fs::write(
        volume.apps().join(".edger/app-secrets.db"),
        "not a database",
    )
    .unwrap();
    for sidecar in ["app-secrets.db-wal", "app-secrets.db-shm"] {
        let _ = fs::remove_file(volume.apps().join(".edger").join(sidecar));
    }
    let left = Instant::now();
    first.signal("-KILL");
    std::thread::sleep(Duration::from_secs(50));
    assert!(!second.is_leader(), "{}", second.log());
    assert_eq!(second.process("app").0, old, "it serves meanwhile");
    second.install(&page_zip("new", "new", "")).is_standby();
    second.wait_leader();
    let took = left.elapsed().as_secs();
    assert!((60..75).contains(&took), "{took}");
    assert!(
        second.log().contains("leading without them"),
        "{}",
        second.log()
    );
    assert_ne!(second.process("app").0, old);
    wait_until(
        "end of the old process",
        || !Path::new(&format!("/proc/{old}")).exists(),
        || second.log(),
    );
    assert_eq!(second.install(&page_zip("new", "new", "")).status, 201);
}

// --- a file put in the place of the vault (EDG-147) --------------------------

fn vault_file(volume: &Volume) -> PathBuf {
    volume.apps().join(".edger/app-secrets.db")
}

/// A copy of the vault as it is, in a file that a `mv` can put back.
fn copy_vault(volume: &Volume, name: &str) -> PathBuf {
    let copy = volume.path(name);
    rusqlite::Connection::open(vault_file(volume))
        .unwrap()
        .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    copy
}

fn secret_names(edger: &Edger, app: &str) -> Vec<String> {
    let reply = edger.get(&format!("/api/admin/workers/{app}/secrets"));
    assert_eq!(reply.status, 200, "{reply:?}");
    let reply = reply.json();
    let names = reply.as_array().unwrap().iter();
    names
        .map(|secret| secret["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The admin routes, with the same process from the start to the end.
#[test]
fn a_vault_put_in_place_is_used_without_another_start() {
    let volume = Volume::new();
    let edger = Edger::start(&volume);
    edger.put_token("app", "backup");
    let backup = copy_vault(&volume, "backup.db");
    let path = "/api/admin/workers/app/secrets/TOKEN";
    assert_eq!(edger.call("DELETE", path, &[]).status, 200);
    assert!(secret_names(&edger, "app").is_empty());

    fs::remove_file(vault_file(&volume)).unwrap();
    let body = json!({ "value": "lost" }).to_string();
    let refused = edger.call("PUT", path, body.as_bytes());
    assert_eq!(refused.status, 503, "{refused:?}");
    assert_eq!(refused.json()["code"], "STORE_ERROR", "{refused:?}");
    assert!(!vault_file(&volume).exists());

    fs::rename(backup, vault_file(&volume)).unwrap();
    assert_eq!(secret_names(&edger, "app"), ["TOKEN"]);
    edger.put_token("later", "new");
    let count: i64 = rusqlite::Connection::open(vault_file(&volume))
        .unwrap()
        .query_row("SELECT count(*) FROM app_secrets", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

/// F1: a `-wal` left by the previous file stops the vault, and is still there. The
/// log says once what to do.
#[test]
fn a_wal_next_to_a_replaced_vault_is_reported_once_and_kept() {
    let volume = Volume::new();
    let edger = Edger::start(&volume);
    edger.put_token("app", "backup");
    let backup = copy_vault(&volume, "backup.db");
    let writer = rusqlite::Connection::open(vault_file(&volume)).unwrap();
    writer
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    edger.put_token("pending", "x");
    let wal = volume.apps().join(".edger/app-secrets.db-wal");
    let before = fs::read(&wal).unwrap();
    assert!(!before.is_empty());

    fs::rename(backup, vault_file(&volume)).unwrap();
    let body = json!({ "value": "lost" }).to_string();
    for _ in 0..20 {
        let path = "/api/admin/workers/app/secrets/TOKEN";
        assert_eq!(edger.call("PUT", path, body.as_bytes()).status, 503);
    }
    assert!(fs::read(&wal).unwrap() == before);
    let log = edger.log();
    let said = "every operation fails until it can";
    assert_eq!(log.matches(said).count(), 1, "{log}");
    assert!(log.contains("VACUUM INTO"), "{log}");

    fs::remove_file(&wal).unwrap();
    assert_eq!(secret_names(&edger, "app"), ["TOKEN"]);
    drop(writer);
}

/// The whole way: the process of the app has the secret of the backup.
#[test]
#[ignore = "requires deno (EDGER_DENO_BIN)"]
fn a_restored_vault_gives_the_secret_back_after_a_recycle() {
    let volume = Volume::new();
    volume.write_app(
        "app",
        &[
            ("manifest.yaml", &secret_manifest("app", "")),
            ("index.ts", SECRET_APP),
        ],
    );
    let edger = Edger::start(&volume);
    edger.put_token("app", "backup");
    let backup = copy_vault(&volume, "backup.db");
    edger.put_token("app", "wrong");
    let before = edger.process("app");
    assert_eq!(before.1, "wrong");
    fs::rename(backup, vault_file(&volume)).unwrap();
    let recycled = edger.call("POST", "/api/admin/workers/app/recycle?version=1.0.0", &[]);
    assert_eq!(recycled.status, 200, "{recycled:?}");
    let after = edger.process("app");
    assert_eq!(after.1, "backup", "{}", edger.log());
    assert_ne!(after.0, before.0);
}

/// EDG-148: the vault is locked by another process, so each read of an instance
/// on standby holds the leader lock for 5 s. Two of them do not keep each other
/// from leading.
#[test]
#[ignore = "takes over a minute: it waits for the vault as two instances do"]
fn two_on_standby_with_a_locked_vault_do_not_wait_for_each_other() {
    let volume = Volume::new();
    let first = Edger::start(&volume);
    let waiting = [Edger::start(&volume), Edger::start(&volume)];
    let vault = rusqlite::Connection::open(vault_file(&volume)).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let left = Instant::now();
    first.signal("-KILL");
    let log = || format!("{}\n---\n{}", waiting[0].log(), waiting[1].log());
    while !waiting.iter().any(Edger::is_leader) {
        assert!(left.elapsed() < Duration::from_secs(90), "{}", log());
        std::thread::sleep(Duration::from_millis(100));
    }
    let took = left.elapsed().as_secs();
    assert!((60..80).contains(&took), "{took}\n{}", log());
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(waiting.iter().filter(|edger| edger.is_leader()).count(), 1);
}

// --- the port of the binary (tests/support/edger_port.rs) -------------------

/// While a test holds a port, only a program that asks for that number with
/// `SO_REUSEADDR`, as EdgeR does, gets it. The kernel refuses it to the others,
/// and by the same rule it does not choose it for one that asks for any port.
#[test]
fn a_held_port_is_only_for_the_binary() {
    let held = Port::free();
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, held.number()));
    let bind = |reuse: bool| {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(reuse).unwrap();
        socket.bind(address)
    };
    assert!(TcpStream::connect(address).is_err(), "nobody listens yet");
    assert_eq!(
        bind(false).unwrap_err().kind(),
        std::io::ErrorKind::AddrInUse
    );
    drop(TcpListener::bind(address).unwrap());
    let clone = held.clone();
    drop(held);
    assert!(bind(false).is_err(), "a clone holds it as well");
    drop(clone);
    // A child that another test starts has a copy of the socket until its `exec`.
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Err(error) = bind(false) {
        assert!(Instant::now() < deadline, "{error}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Another EdgeR, ready, has the port: its answers are not taken for the ones of
/// the process that the test started, which then gets another port.
#[test]
fn an_edger_that_finds_its_port_taken_starts_on_another_one() {
    let (volume, neighbour) = (Volume::new(), Edger::start(&Volume::new()));
    let mut taken = neighbour._held.clone();
    let mut tried = Vec::new();
    let edger = edger_port::start(
        &mut taken,
        PATIENCE,
        |port| {
            tried.push(port.number());
            Edger::spawn_on(port, &volume, &[])
        },
        Edger::ended,
        Edger::log,
    );
    assert_eq!(tried, [neighbour.port, edger.port]);
    assert_ne!(edger.port, neighbour.port);
    assert_eq!(taken.number(), edger.port);
    assert_eq!(edger.get("/ready").status, 200);
}

#[test]
fn the_boot_is_read_from_the_log_of_the_process() {
    let listening = "INFO edger listening config.addr=127.0.0.1:4000";
    let taken = "Error: Address already in use (os error 98)";
    assert_eq!(edger_port::boot(None, "INFO index loaded"), Boot::Waiting);
    assert_eq!(edger_port::boot(None, listening), Boot::Listening);
    let ended = || Some("exit status: 1".to_owned());
    assert_eq!(edger_port::boot(ended(), taken), Boot::PortTaken);
    for log in ["Error: no engine", listening] {
        let failed = std::panic::catch_unwind(|| edger_port::boot(ended(), log));
        assert!(failed.is_err(), "{log}");
    }
}

/// The rule of `CLAUDE.md`: who starts the binary takes the port from there, or
/// lets the kernel choose and asks nothing.
#[test]
fn every_test_of_the_binary_takes_its_port_from_the_helper() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut seen = 0;
    let mut left = vec![tests];
    while let Some(path) = left.pop() {
        if path.is_dir() {
            left.extend(fs::read_dir(path).unwrap().map(|it| it.unwrap().path()));
            continue;
        }
        if path.extension().is_none_or(|kind| kind != "rs") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        if text.contains("env!(\"CARGO_BIN_EXE_edger\")") {
            seen += 1;
            assert!(
                text.contains("mod edger_port;") || text.contains(".env(\"PORT\", \"0\")"),
                "{} starts the binary on a port of its own",
                path.display()
            );
        }
    }
    assert!(seen > 10, "{seen}");
}
