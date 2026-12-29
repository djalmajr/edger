//! EDG-92: a new Pod reuses the Deno cache the previous one built.
//!
//! The first start writes the per-version cache under
//! `EDGER_DENO_CACHE_ROOT` (the app volume's `.edger/deno-cache`). The
//! second start simulates a new Pod: a fresh state directory (new HOME
//! and TMPDIR, so `/tmp` is empty again) but the same workers root and
//! the same cache root. The app answers from the cache: the cache
//! directory keeps its identity (same inode, same modification time) and
//! no second cache entry appears.
//!
//! The app imports only a local module, so nothing needs the network.
//! Requires a real deno: `#[ignore]`d, in the `runtime` group of
//! `scripts/real-tests.sh`:
//! `EDGER_DENO_BIN=... cargo test -p edger-orchestrator --test deno_cache_persistent -- --ignored`

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use clean_env::CleanEnv;
use edger_port::Port;

const ROOT_KEY: &str = "deno-cache-root";

fn write_app(workers: &Path) {
    let app = workers.join("cache-app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("manifest.yaml"),
        "name: cache-app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\nminProcesses: 1\n",
    )
    .unwrap();
    fs::write(app.join("lib.ts"), "export const greeting = 'cached';\n").unwrap();
    fs::write(
        app.join("index.ts"),
        "import { greeting } from \"./lib.ts\";\nDeno.serve(() => new Response(greeting));\n",
    )
    .unwrap();
}

struct Run {
    child: Child,
    port: u16,
    log: PathBuf,
    _held: Port,
    _state: tempfile::TempDir,
}

impl Run {
    fn spawn(workers: &Path, cache_root: &Path, deno: &str) -> Self {
        let held = Port::free();
        let state = tempfile::tempdir().unwrap();
        let core = state.path().join("core");
        fs::create_dir(&core).unwrap();
        let log = state.path().join("edger.log");
        let output = fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_edger"))
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", state.path())
            .env("TMPDIR", state.path())
            .env("NO_COLOR", "1")
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("PORT", held.number().to_string())
            .env("RUNTIME_WORKER_DIRS", workers)
            .env("EDGER_CORE_WORKER_DIR", &core)
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", state.path().join("ov"))
            .env("EDGER_API_KEYS_DB", state.path().join("keys.db"))
            .env("EDGER_DENO_BIN", deno)
            .env("EDGER_DENO_CACHE_ROOT", cache_root)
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
            _held: held,
            _state: state,
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    fn get(&mut self, path: &str) -> (u16, String) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("edger exited ({status:?}):\n{}", self.log());
            }
            let address = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, self.port));
            if let Ok(mut stream) = TcpStream::connect(address) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let request = format!(
                    "GET {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {ROOT_KEY}\r\naccept-encoding: identity\r\nconnection: close\r\n\r\n"
                );
                if stream.write_all(request.as_bytes()).is_ok() {
                    let mut raw = Vec::new();
                    if stream.read_to_end(&mut raw).is_ok() && !raw.is_empty() {
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        let code: u16 = text.split(' ').nth(1).unwrap().parse().unwrap();
                        return (code, text);
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "no answer for {path}:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "edger already exited:\n{}", self.log());
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                let _ = status;
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("edger did not exit:\n{}", self.log());
    }
}

fn cache_entries(cache_root: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

fn identity(path: &Path) -> (u64, u64, SystemTime) {
    let meta = fs::metadata(path).unwrap();
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.modified().unwrap())
}

#[test]
#[ignore = "needs a real deno (EDGER_DENO_BIN)"]
fn a_new_pod_reuses_the_deno_cache_left_on_the_volume() {
    let deno = std::env::var("EDGER_DENO_BIN").expect("EDGER_DENO_BIN is required");
    let volume = tempfile::tempdir().unwrap();
    let workers = volume.path().join("workers");
    fs::create_dir_all(&workers).unwrap();
    write_app(&workers);
    let cache_root = workers.join(".edger/deno-cache");

    // First Pod: builds the cache.
    let mut first = Run::spawn(&workers, &cache_root, &deno);
    assert_eq!(first.get("/ready").0, 200);
    let (status, body) = first.get("/cache-app/");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("cached"), "{body}");
    let entries = cache_entries(&cache_root);
    assert_eq!(entries.len(), 1, "one per-version cache entry: {entries:?}");
    let before = identity(&entries[0]);
    first.stop();

    // New Pod: fresh HOME/TMPDIR/state, same workers root and cache root.
    let mut second = Run::spawn(&workers, &cache_root, &deno);
    assert_eq!(second.get("/ready").0, 200);
    let (status, body) = second.get("/cache-app/");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("cached"), "{body}");
    let after_entries = cache_entries(&cache_root);
    assert_eq!(
        after_entries.len(),
        1,
        "the second start must reuse the cache, not build a new entry: {after_entries:?}"
    );
    assert_eq!(
        identity(&after_entries[0]),
        before,
        "the cache directory must be the same one, untouched"
    );
    second.stop();
}
