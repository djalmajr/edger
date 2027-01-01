//! What the tests of apps on workerd share (EDG-152, EDG-153): a volume with
//! apps and the real `edger` binary on it.
#![allow(dead_code)] // Each target uses a part of it.

#[path = "../support/clean_env.rs"]
mod clean_env;
#[path = "../support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use edger_port::Port;
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{json, Value};

pub const ROOT_KEY: &str = "workerd-e2e-root";
/// Generous: the machine may be running other suites.
pub const PATIENCE: Duration = Duration::from_secs(20);

pub const APP: &str = r#"
let id, aborted = 0, waiting = 0;
const held = [];
const wait = (ms) => scheduler.wait(ms);
export default {
  async fetch(request, env, ctx) {
    id ??= crypto.randomUUID();
    request.signal.addEventListener("abort", () => { aborted++; });
    const url = new URL(request.url);
    switch (url.pathname) {
      case "/id": return new Response(id);
      case "/aborted": return new Response(String(aborted));
      case "/url": return new Response(request.url);
      case "/twice": return new Response(request.headers.get("x-twice"));
      case "/echo": return new Response(request.body, { status: 418, headers: { "x-method": request.method } });
      case "/cookies": {
        const headers = new Headers({ "x-one": "1" });
        headers.append("set-cookie", "a=1; Path=/");
        headers.append("set-cookie", "b=2; Path=/");
        return new Response("ok", { headers });
      }
      case "/large": {
        const chunk = new Uint8Array(1 << 20).fill(97);
        let left = 20;
        return new Response(new ReadableStream({
          pull(c) { if (left-- > 0) c.enqueue(chunk); else c.close(); },
        }));
      }
      case "/env": {
        const names = (source) => Object.fromEntries(Object.entries(source ?? {})
          .map(([key, value]) => [key, typeof value === "string" ? value : typeof value]));
        return Response.json({ env: names(env), process: names(globalThis.process?.env) });
      }
      case "/events": return new Response(new ReadableStream({
        async pull(c) { await wait(300); c.enqueue(new TextEncoder().encode("data: tick\n\n")); },
      }), { headers: { "content-type": "text/event-stream" } });
      case "/stall": return new Response(new ReadableStream({
        start(c) { c.enqueue(new TextEncoder().encode("first")); },
        async pull() { await wait(60000); },
      }));
      case "/together": {
        waiting++;
        while (waiting < Number(url.searchParams.get("n"))) await wait(5);
        return new Response(id);
      }
      case "/slow": await wait(Number(url.searchParams.get("ms"))); return new Response(id);
      case "/burn": {
        let x = 1;
        for (let left = Number(url.searchParams.get("n")); left > 0; left--) x = (x * 1103515245 + 12345) % 2147483648;
        return new Response(id, { headers: { "x-result": String(x) } });
      }
      case "/loop": for (;;) {}
      case "/leak":
        for (let i = 0; i < 700; i++) { held.push(new Uint8Array(1 << 20).fill(1)); await wait(1); }
        return new Response("leaked");
      case "/log": console.log("a line of the app"); console.error("an error line of the app"); return new Response("ok");
      case "/private": {
        try { return new Response("reached " + (await fetch(url.searchParams.get("to"))).status); }
        catch (error) { return new Response("refused: " + error.message); }
      }
    }
    return new Response("the app answers " + url.pathname);
  },
};
"#;

/// The module above, built: `wrangler` names the file in `dist`.
pub fn wrangler() -> Value {
    json!({
        "$schema": "node_modules/wrangler/config-schema.json",
        "name": "any-name",
        "main": "dist/worker.js",
        "compatibility_date": "2026-12-01",
        "no_bundle": true,
    })
}

pub fn write_app(dir: &Path, name: &str, version: &str, manifest: &str, wrangler: &Value) {
    fs::create_dir_all(dir.join("dist")).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!("name: {name}\nversion: {version}\n{manifest}"),
    )
    .unwrap();
    fs::write(dir.join("dist/worker.js"), APP).unwrap();
    fs::write(dir.join("wrangler.json"), wrangler.to_string()).unwrap();
}

pub struct Volume(pub tempfile::TempDir);

impl Volume {
    pub fn new() -> Self {
        let volume = Self(tempfile::tempdir().unwrap());
        for dir in ["core", "apps", "tmp"] {
            fs::create_dir(volume.path(dir)).unwrap();
        }
        // EdgeR starts here, and can write nothing in it, as in the image.
        fs::create_dir(volume.path("cwd")).unwrap();
        fs::set_permissions(volume.path("cwd"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(volume.path("vault.key"), [7u8; 32]).unwrap();
        volume
    }

    pub fn with_app(manifest: &str) -> Self {
        let volume = Self::new();
        volume.app("w", manifest, &wrangler());
        volume
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// What EdgeR wrote until now.
    #[allow(dead_code)]
    pub fn log(&self) -> String {
        fs::read_to_string(self.path("edger.log")).unwrap()
    }

    pub fn app(&self, name: &str, manifest: &str, wrangler: &Value) {
        write_app(
            &self.path("apps").join(name),
            name,
            "1.0.0",
            manifest,
            wrangler,
        );
    }
}

pub struct Edger {
    pub child: Child,
    pub port: u16,
    _held: Port,
    pub client: Client,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    pub async fn start(volume: &Volume) -> Self {
        Self::start_with(volume, &[]).await
    }

    pub async fn start_with(volume: &Volume, env: &[(&str, String)]) -> Self {
        let binary = std::env::var("EDGER_WORKERD_BIN").expect("EDGER_WORKERD_BIN");
        let mut held = Port::free();
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        command
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", volume.path("home"))
            .env("TMPDIR", volume.path("tmp"))
            .env("NO_COLOR", "1")
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_JS_RUNTIME", "workerd")
            .env("EDGER_WORKERD_BIN", binary)
            .env("EDGER_SECRETS_KEY_FILE", volume.path("vault.key"))
            .env("EDGER_BIND", "127.0.0.1")
            .env("RUNTIME_WORKER_DIRS", volume.path("apps"))
            .env("EDGER_CORE_WORKER_DIR", volume.path("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.path("overlay"))
            .env("EDGER_API_KEYS_DB", volume.path("keys.db"))
            .envs(env.iter().map(|(name, value)| (*name, value)))
            .current_dir(volume.path("cwd"))
            .stdin(Stdio::null());
        let deadline = Instant::now() + PATIENCE;
        let log = volume.path("edger.log");
        let child = edger_port::launch(&mut command, &mut held, &log, PATIENCE);
        let mut edger = Self {
            child,
            port: held.number(),
            _held: held,
            client: Client::builder()
                .no_proxy()
                .timeout(PATIENCE)
                .build()
                .unwrap(),
        };
        loop {
            if let Some(status) = edger.child.try_wait().unwrap() {
                let log = fs::read_to_string(volume.path("edger.log")).unwrap();
                panic!("edger exited at boot ({status}):\n{log}");
            }
            if let Ok(ready) = edger.request(Method::GET, "/ready").send().await {
                if ready.status() == 200 {
                    return edger;
                }
            }
            assert!(Instant::now() < deadline, "edger is not ready");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("http://127.0.0.1:{}{path}", self.port))
    }

    pub async fn open(&self, path: &str) -> Response {
        self.request(Method::GET, path).send().await.unwrap()
    }

    pub async fn get(&self, path: &str) -> (u16, String) {
        let response = self.open(path).await;
        (response.status().as_u16(), response.text().await.unwrap())
    }

    /// The body of a successful `GET`.
    #[track_caller]
    pub fn text(&self, path: &str) -> impl std::future::Future<Output = String> {
        let request = self.request(Method::GET, path);
        let path = path.to_owned();
        async move {
            let response = request.send().await.unwrap();
            let status = response.status();
            let body = response.text().await.unwrap();
            assert_eq!(status, 200, "{path}: {body}");
            body
        }
    }

    /// A `GET` that runs while the test goes on.
    pub fn later(&self, path: &str) -> tokio::task::JoinHandle<(u16, String)> {
        let request = self.request(Method::GET, path);
        tokio::spawn(async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.text().await.unwrap())
        })
    }

    pub fn admin(&self, method: Method, path: &str) -> RequestBuilder {
        self.request(method, &format!("/api/admin{path}"))
            .bearer_auth(ROOT_KEY)
    }

    /// A `POST` of `files` in a ZIP.
    pub fn zipped(&self, path: &str, files: &[(&str, String)]) -> RequestBuilder {
        let mut package = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in files {
            package
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            package.write_all(text.as_bytes()).unwrap();
        }
        self.admin(Method::POST, path)
            .header("content-type", "application/zip")
            .body(package.finish().unwrap().into_inner())
    }

    pub async fn admin_ok(&self, request: RequestBuilder) -> Value {
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        serde_json::from_str(&body).unwrap_or(Value::Null)
    }

    /// Two slots of `w` in use at once, which then stay in the pool.
    pub async fn fill_two_slots(&self) {
        let [one, two] = [(); 2].map(|()| self.later("/w/slow?ms=300"));
        assert_eq!(one.await.unwrap(), two.await.unwrap());
    }

    /// The running workerd processes of this EdgeR.
    pub fn workerds(&self) -> Vec<u32> {
        children_named(self.child.id(), "workerd")
    }

    /// Unix sockets that this EdgeR holds: with one version running, its
    /// connections with workerd and what the runtime always has.
    pub fn unix_sockets(&self) -> usize {
        let table = fs::read_to_string("/proc/net/unix").unwrap();
        let unix: std::collections::HashSet<_> = table
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().nth(6))
            .map(|inode| format!("socket:[{inode}]"))
            .collect();
        fs::read_dir(format!("/proc/{}/fd", self.child.id()))
            .unwrap()
            .flatten()
            .filter_map(|fd| fs::read_link(fd.path()).ok())
            .filter(|link| link.to_str().is_some_and(|link| unix.contains(link)))
            .count()
    }

    pub async fn metric(&self, line: &str) -> Option<String> {
        let metrics = self.request(Method::GET, "/metrics").bearer_auth(ROOT_KEY);
        let metrics = metrics.send().await.unwrap().text().await.unwrap();
        metrics
            .lines()
            .find_map(|found| found.strip_prefix(line))
            .map(|value| value.trim().to_owned())
    }

    pub fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }
}

pub fn children_named(parent: u32, name: &str) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let (start, rest) = stat.rsplit_once(')').unwrap();
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap();
        let ppid = fields.next().unwrap();
        if state != "Z" && ppid == parent.to_string() && start.ends_with(&format!("({name}")) {
            found.push(pid);
        }
    }
    found
}

pub fn is_running(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.rsplit_once(')').unwrap().1.starts_with(" Z"))
}

pub async fn eventually(what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !reached() {
        assert!(Instant::now() < deadline, "no {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Calls an app without a pause, until it is asked how that went.
pub struct Neighbor {
    stop: Arc<AtomicBool>,
    calls: tokio::task::JoinHandle<Vec<(u16, String)>>,
}

impl Neighbor {
    pub fn watch(edger: &Edger, path: &'static str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, client) = (Arc::clone(&stop), edger.client.clone());
        let url = format!("http://127.0.0.1:{}{path}", edger.port);
        let calls = tokio::spawn(async move {
            let mut answers = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                let response = client.get(&url).send().await.unwrap();
                let status = response.status().as_u16();
                answers.push((status, response.text().await.unwrap()));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            answers
        });
        Self { stop, calls }
    }

    pub async fn never_noticed(self) {
        self.stop.store(true, Ordering::SeqCst);
        let answers = self.calls.await.unwrap();
        assert!(answers.len() > 20, "{}", answers.len());
        assert_eq!(answers[0].0, 200, "{:?}", answers[0]);
        assert!(answers.iter().all(|answer| *answer == answers[0]));
    }
}
