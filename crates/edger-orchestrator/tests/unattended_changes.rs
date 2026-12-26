//! EDG-142 [E1]: a change of the administration goes to its end when its client
//! goes away, as if the client had stayed.
//!
//! The router is the production one. Dropping the future of a request is what
//! `hyper` does when the connection closes; `leadership_handover.rs` has the
//! real socket and the real binary.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::leadership::Leadership;
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ConsoleAuthService, ControlAuth, OrchestratorState,
    ReservedHosts, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "unattended-root";
const PASSWORD: &str = "Str0ng!Passw0rd";
const INSTALL: &str = "/api/admin/workers/install";

/// Answers 503 for a version with `unhealthy.txt`.
struct Factory;

struct Healthy(bool);

impl IsolateFactory for Factory {
    fn create_isolate(&self, worker: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(Healthy(!worker.dir.join("unhealthy.txt").exists()))
    }
}

#[async_trait::async_trait]
impl Isolate for Healthy {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: if self.0 { 200 } else { 503 },
            headers: Vec::new(),
            body: None,
        })
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.execute_fetch(req, config).await
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no static app here")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("no wasm app here")
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    signals: PathBuf,
    app: Router,
    state: OrchestratorState,
    console: Arc<ConsoleAuthService>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (root, signals) = (dir.path().join("apps"), dir.path().join("signals"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(&signals).unwrap();
        let index = load_manifests_at_boot(
            &[],
            None,
            std::slice::from_ref(&root),
            ReservedHosts::default(),
        )
        .unwrap();
        let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory));
        let server = ServerState::new_unready();
        server.mark_ready(pool.clone());
        let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
        assert!(console.seed_root_if_empty(Some(PASSWORD)).unwrap());
        let state = OrchestratorState {
            server,
            pool,
            index,
            auth: ControlAuth::with_static_key(ROOT_KEY).with_console_service(Arc::clone(&console)),
        };
        Self {
            _dir: dir,
            root,
            signals,
            app: build_pipeline(state.clone()),
            state,
            console,
        }
    }

    fn leadership(&self) -> Leadership {
        self.state.server.leadership()
    }

    fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> impl Future<Output = (StatusCode, Value)> + Send + 'static {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "edger.local")
            .header("authorization", format!("Bearer {ROOT_KEY}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(body.into()).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 54321))));
        let app = self.app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }
    }

    /// A `release` that says it started, waits for `go` and ends with `code`.
    fn held_release(&self, code: u8) -> String {
        format!(
            "release: \"echo x >> {0}/started; while [ -e {0} ] && [ ! -e {0}/go ]; do sleep 0.02; done; exit {code}\"\n",
            self.signals.display()
        )
    }

    fn started(&self) -> usize {
        fs::read_to_string(self.signals.join("started")).map_or(0, |text| text.lines().count())
    }

    fn go(&self) {
        fs::write(self.signals.join("go"), "").unwrap();
    }

    /// Every change ended, without a client.
    async fn settled(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        assert!(
            self.leadership().changes_ended(Some(deadline)).await,
            "a change never ended"
        );
    }

    /// The files of the apps, without what differs between two equal installs,
    /// and what the index has.
    fn outcome(&self) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<String>) {
        let mut files = BTreeMap::new();
        let mut pending = vec![self.root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let key = path.strip_prefix(&self.root).unwrap().to_path_buf();
                if path.is_dir() {
                    files.insert(key, Vec::new());
                    pending.push(path);
                } else {
                    let mut text = fs::read(&path).unwrap();
                    if path.ends_with(".edger-revision") {
                        // The first line is a new UUID each time.
                        text = text.splitn(2, |byte| *byte == b'\n').nth(1).unwrap().into();
                    } else if path.ends_with("manifest.yaml") {
                        // Its `release` has the directory of the fixture.
                        text = String::from_utf8(text)
                            .unwrap()
                            .replace(self.signals.to_str().unwrap(), "signals")
                            .into();
                    }
                    files.insert(key, text);
                }
            }
        }
        let mut index: Vec<_> = self
            .state
            .index
            .admin_workers()
            .into_iter()
            .map(|worker| format!("{}@{} {}", worker.name, worker.version, worker.status))
            .collect();
        index.sort();
        index.push(format!("default {:?}", self.default()));
        (files, index)
    }

    fn default(&self) -> Option<String> {
        let worker = self.state.index.resolve_public_worker("app", None);
        worker.ok().map(|worker| worker.version)
    }

    fn nothing_left_behind(&self, case: &str) {
        let swaps = self.root.join(".edger-swaps");
        let left = fs::read_dir(swaps).map_or(0, |entries| entries.count());
        assert_eq!(left, 0, "{case}: .edger-swaps");
        for entry in fs::read_dir(&self.root).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.starts_with(".edger-install-"), "{case}: {name}");
        }
    }
}

fn package(version: &str, text: &str, extra: &str) -> Vec<u8> {
    let manifest =
        format!("name: app\nversion: \"{version}\"\nkind: fetch\nentrypoint: index.ts\n{extra}");
    let mut files = vec![("manifest.yaml", manifest.as_str()), ("index.ts", text)];
    if text == "unhealthy" {
        files.push(("unhealthy.txt", ""));
    }
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (file, text) in files {
        writer
            .start_file(file, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

async fn wait_until(what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !reached() {
        assert!(tokio::time::Instant::now() < deadline, "no {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const HEALTH: &str = "healthCheck:\n  path: /\n  mode: on-deploy\n";
const INTERNAL: &str = "visibility: internal\n";

struct Case {
    name: &'static str,
    query: &'static str,
    mcp: bool,
    /// Of the installed package, before its `release`.
    text: &'static str,
    extra: &'static str,
    release_exit: u8,
    status: u16,
}

const CASES: [Case; 9] = {
    const NEW: Case = Case {
        name: "new",
        query: "",
        mcp: false,
        text: "new",
        extra: HEALTH,
        release_exit: 0,
        status: 201,
    };
    const FORCE: Case = Case {
        name: "force",
        query: "?force=true",
        extra: INTERNAL,
        status: 200,
        ..NEW
    };
    [
        NEW,
        FORCE,
        Case {
            name: "staged",
            query: "?staged=true",
            ..NEW
        },
        Case {
            name: "MCP",
            mcp: true,
            ..NEW
        },
        Case {
            name: "MCP force",
            mcp: true,
            ..FORCE
        },
        Case {
            name: "failed release",
            release_exit: 3,
            status: 400,
            ..NEW
        },
        Case {
            name: "failed release, force",
            release_exit: 3,
            status: 400,
            ..FORCE
        },
        Case {
            name: "failed health",
            text: "unhealthy",
            status: 400,
            ..NEW
        },
        Case {
            name: "failed release, MCP force",
            mcp: true,
            release_exit: 3,
            status: 400,
            ..FORCE
        },
    ]
};

/// Run the install of `case`; the client leaves during the `release` or stays.
async fn run(case: &Case, client_leaves: bool) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<String>) {
    let fixture = Fixture::new();
    // What is there before: a public version, and the draft a `force` replaces.
    let public = fixture.send("POST", INSTALL, &[], package("0.9.0", "public", ""));
    assert_eq!(public.await.0, StatusCode::CREATED);
    let force = case.query.contains("force");
    let mut revision = String::new();
    if force {
        let draft = fixture.send("POST", INSTALL, &[], package("1.0.0", "old", INTERNAL));
        let (status, body) = draft.await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        revision = body["revision"].as_str().unwrap().to_string();
    }
    let extra = format!("{}{}", case.extra, fixture.held_release(case.release_exit));
    let zip = package("1.0.0", case.text, &extra);
    let install = || {
        let request: std::pin::Pin<Box<dyn Future<Output = (StatusCode, Value)> + Send>> =
            if case.mcp {
                let zip = base64::engine::general_purpose::STANDARD.encode(&zip);
                let mut arguments = json!({ "zipBase64": zip });
                if force {
                    arguments["force"] = json!(true);
                    arguments["expectedRevision"] = json!(revision);
                }
                let call = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "edger.install_worker", "arguments": arguments },
                });
                Box::pin(fixture.send("POST", "/api/mcp", &[], call.to_string()))
            } else {
                let uri = format!("{INSTALL}{}", case.query);
                let headers = [("x-edger-expected-revision", revision.as_str())];
                let headers = if force { &headers[..] } else { &[] };
                Box::pin(fixture.send("POST", &uri, headers, zip.clone()))
            };
        request
    };
    let client = tokio::spawn(install());
    wait_until("release", || fixture.started() == 1).await;
    if client_leaves {
        client.abort();
        assert!(client.await.unwrap_err().is_cancelled());

        // [identity] Neither the permission nor the slot is back before the end.
        let soon = tokio::time::Instant::now() + Duration::from_millis(150);
        let ended = fixture.leadership().changes_ended(Some(soon)).await;
        assert!(!ended, "{}: the change ended with its client", case.name);
        let second = fixture.send("POST", INSTALL, &[], package("1.0.0", "second", ""));
        let (status, body) = second.await;
        assert_eq!(status, StatusCode::CONFLICT, "{}: {body}", case.name);
        assert_eq!(body["code"], "DEPLOY_IN_PROGRESS", "{}: {body}", case.name);
        fixture.go();
    } else {
        fixture.go();
        let (status, body) = client.await.unwrap();
        if case.mcp {
            let failed = body["result"]["isError"] == true;
            assert_eq!(failed, case.status >= 400, "{}: {body}", case.name);
        } else if case.status < 400 {
            assert_eq!(status.as_u16(), case.status, "{}: {body}", case.name);
        } else {
            assert!(!status.is_success(), "{}: {body}", case.name);
        }
    }
    fixture.settled().await;
    fixture.nothing_left_behind(case.name);
    let outcome = fixture.outcome();

    // Nor is any of them held for ever.
    let next = fixture.send("POST", INSTALL, &[], package("2.0.0", "next", ""));
    assert_eq!(next.await.0, StatusCode::CREATED, "{}", case.name);
    fixture.settled().await;
    outcome
}

/// The oracle is the same install with the client there to the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_ends_the_same_with_and_without_its_client() {
    for case in &CASES {
        let (attended, unattended) = tokio::join!(run(case, false), run(case, true));
        assert_eq!(unattended.1, attended.1, "{}: index", case.name);
        assert_eq!(unattended.0, attended.0, "{}: files", case.name);
        let installed = attended.1.iter().any(|line| line.starts_with("app@1.0.0"));
        let kept = case.status < 400 || case.query.contains("force");
        assert_eq!(installed, kept, "{}: {:?}", case.name, attended.1);
        assert!(
            !attended.1.iter().any(|line| line.ends_with(" disabled")),
            "{}: {:?}",
            case.name,
            attended.1
        );
    }
}

/// [concurrency] The unattended install goes on next to another one of the same
/// app and a recycle of its own version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_install_and_a_recycle_do_not_disturb_an_unattended_one() {
    let fixture = Fixture::new();
    let before = fixture.send("POST", INSTALL, &[], package("0.5.0", "before", ""));
    assert_eq!(before.await.0, StatusCode::CREATED);
    let slow = package("1.0.0", "slow", &fixture.held_release(0));
    let client = tokio::spawn(fixture.send("POST", INSTALL, &[], slow));
    wait_until("release", || fixture.started() == 1).await;
    client.abort();
    let _ = client.await;
    // To turn a version on takes the slot of every version of the app, so the
    // other one is refused and undone, as next to an install with its client.
    let other = || fixture.send("POST", INSTALL, &[], package("0.6.0", "other", ""));
    let (status, body) = other().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "DEPLOY_IN_PROGRESS", "{body}");
    let recycle = "/api/admin/workers/app/recycle?version=1.0.0";
    let (status, body) = fixture.send("POST", recycle, &[], "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.default().as_deref(), Some("0.5.0"));
    fixture.go();
    fixture.settled().await;
    assert_eq!(fixture.default().as_deref(), Some("1.0.0"));
    fixture.nothing_left_behind("two installs");
    assert_eq!(other().await.0, StatusCode::CREATED);
}

/// [hostile] A hundred clients of one install that leave: one of them installs,
/// the others get the refusal of today, and nothing stays taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_abandoned_installs_are_one_install() {
    let fixture = Fixture::new();
    let zip = package("1.0.0", "one", &fixture.held_release(0));
    let clients: Vec<_> = (0..100)
        .map(|_| tokio::spawn(fixture.send("POST", INSTALL, &[], zip.clone())))
        .collect();
    wait_until("release", || fixture.started() == 1).await;
    // The refused ones end by themselves; the one that waits never does.
    wait_until("refusals", || {
        clients.iter().filter(|client| client.is_finished()).count() == 99
    })
    .await;
    for client in clients {
        client.abort();
        if let Ok((status, body)) = client.await {
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
        }
    }
    fixture.go();
    fixture.settled().await;
    assert_eq!(fixture.started(), 1, "the release ran again");
    assert_eq!(fixture.default().as_deref(), Some("1.0.0"));
    fixture.nothing_left_behind("a hundred installs");
}

/// [hostile] The package is let go once it is on disk, so abandoned installs do
/// not hold theirs during the `release`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_package_is_not_held_during_the_release() {
    struct Package(Vec<u8>, Arc<AtomicBool>);
    impl AsRef<[u8]> for Package {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    impl Drop for Package {
        fn drop(&mut self) {
            self.1.store(true, Ordering::SeqCst);
        }
    }
    let fixture = Fixture::new();
    let gone = Arc::new(AtomicBool::new(false));
    let zip = package("1.0.0", "big", &fixture.held_release(0));
    let body = bytes::Bytes::from_owner(Package(zip, Arc::clone(&gone)));
    let client = tokio::spawn(fixture.send("POST", INSTALL, &[], Body::from(body)));
    wait_until("release", || fixture.started() == 1).await;
    client.abort();
    let _ = client.await;
    assert!(
        gone.load(Ordering::SeqCst),
        "the package is still in memory"
    );
    fixture.go();
    fixture.settled().await;
    assert_eq!(fixture.default().as_deref(), Some("1.0.0"));
}

/// [lifetime] A client that leaves before its whole package arrived changes
/// nothing, and does not keep the change open: `hyper` ends the body with an
/// error.
#[tokio::test]
async fn a_package_cut_in_the_middle_ends_the_change() {
    let fixture = Fixture::new();
    let zip = package("1.0.0", "half", "");
    let half = bytes::Bytes::copy_from_slice(&zip[..zip.len() / 2]);
    let (cut, was_cut) = tokio::sync::oneshot::channel::<()>();
    let body = futures_util::stream::unfold((Some(half), Some(was_cut)), |(half, was_cut)| async {
        if let Some(half) = half {
            return Some((Ok(half), (None, was_cut)));
        }
        let _ = was_cut?.await;
        Some((
            Err(std::io::Error::other("connection closed")),
            (None, None),
        ))
    });
    let client = tokio::spawn(fixture.send("POST", INSTALL, &[], Body::from_stream(body)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.abort();
    let _ = client.await;
    cut.send(()).unwrap();
    fixture.settled().await;
    assert!(fixture.state.index.admin_workers().is_empty());
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
}

/// The other change that writes in several steps with waits in between: the
/// index gets the new versions first, and their releases run after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rescan_runs_every_release_without_its_client() {
    let fixture = Fixture::new();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        let dir = fixture.root.join(format!("app@{version}"));
        fs::create_dir(&dir).unwrap();
        let manifest = format!(
            "name: app\nversion: \"{version}\"\nkind: fetch\nentrypoint: index.ts\n{}",
            fixture.held_release(0)
        );
        fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        fs::write(dir.join("index.ts"), "").unwrap();
    }
    let rescan = fixture.send(
        "POST",
        "/api/admin/workers/rescan",
        &[],
        r#"{"dryRun":false}"#,
    );
    let client = tokio::spawn(rescan);
    wait_until("release", || fixture.started() == 1).await;
    client.abort();
    let _ = client.await;
    fixture.go();
    fixture.settled().await;
    assert_eq!(fixture.started(), 3);
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        let marker = fixture.root.join(format!("app@{version}/.edger-release"));
        assert!(marker.exists(), "{version}");
    }
}

/// The changes that only wait and then write once still end with the client: a
/// client that left does not keep a place in the queue of the password hashes.
#[tokio::test]
async fn an_abandoned_wait_for_a_password_hash_leaves_the_queue() {
    let fixture = Fixture::new();
    let free = fixture.console.hash_slots().available_permits();
    let taken = Arc::clone(fixture.console.hash_slots())
        .acquire_many_owned(free as u32)
        .await
        .unwrap();
    let user = json!({
        "username": "ana", "password": PASSWORD, "role": "operator",
        "permissions": ["workers:read"], "namespaces": ["*"], "workers": ["*"],
    });
    let create =
        |fixture: &Fixture| fixture.send("POST", "/api/admin/users", &[], user.to_string());
    let client = tokio::spawn(create(&fixture));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!client.is_finished(), "it waits for the hash");
    client.abort();
    let _ = client.await;
    let now = Some(tokio::time::Instant::now() + Duration::from_millis(100));
    assert!(fixture.leadership().changes_ended(now).await);
    drop(taken);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Free, so the abandoned one did not create it.
    let (status, body) = create(&fixture).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Every write route is either run to its end or on the list of the ones that
/// end with their request, and the list names only routes that exist.
#[test]
fn the_list_of_the_request_bound_routes_is_this_one() {
    let source = include_str!("../src/admin_api.rs");
    let list = source.split("const REQUEST_BOUND_ROUTES").nth(1).unwrap();
    let list = list.split("];").next().unwrap();
    let mut listed: Vec<_> = list.split('"').skip(1).step_by(2).collect();
    listed.sort_unstable();
    assert_eq!(
        listed,
        [
            "/api/admin/me/password",
            "/api/admin/users",
            "/api/admin/users/{id}/reset-password",
            "/api/admin/workers/{name}/database",
            "/api/admin/workers/{name}/database/backup",
        ]
    );
    let router = source.split("pub fn router(").nth(1).unwrap();
    for route in listed {
        assert!(router.contains(&format!("\"{route}\"")), "{route}");
    }
}
