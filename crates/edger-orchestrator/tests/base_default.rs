//! EDG-101: the `base` of an app, `/` included, is answered by the version the
//! public unversioned route serves, and belongs to the app in every version
//! that declares it.
//! EDG-116: the hosts of a manifest changed by a files upload or delete belong
//! to the app at once; the routes change with the next load.

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::Router;
use edger_core::{
    Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig, WorkerRef,
};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, ManifestIndex, OrchestratorState,
    ReservedHosts, ServerState,
};
use edger_port::Port;
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";
const CODE: (&str, &str) = ("index.ts", "export default () => new Response();");
const OPEN: &str = "edger.local";
/// `GET /` itself goes to the console; any other spelling of it reaches the app
/// with `base: /`.
const ROOT: &str = "//";

// --- fixture ---------------------------------------------------------------

struct NamedFactory;

impl IsolateFactory for NamedFactory {
    fn create_isolate(&self, worker_ref: &WorkerRef) -> Box<dyn Isolate> {
        Box::new(NamedIsolate {
            label: format!("app:{}@{}", worker_ref.name, worker_ref.version),
            unhealthy: worker_ref.dir.join("unhealthy.txt").exists(),
        })
    }
}

struct NamedIsolate {
    label: String,
    unhealthy: bool,
}

#[async_trait::async_trait]
impl Isolate for NamedIsolate {
    async fn execute_fetch(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(SerializedResponse {
            status: if self.unhealthy { 503 } else { 200 },
            headers: Vec::new(),
            body: Some(bytes::Bytes::from(self.label.clone())),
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
        unreachable!("the fixture has no static app")
    }

    async fn execute_wasm(
        &mut self,
        _req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        unreachable!("the fixture has no wasm app")
    }
}

struct Fixture {
    root: tempfile::TempDir,
    app: Router,
    index: ManifestIndex,
}

/// The production load, as in `bin/edger.rs`.
fn serve(root: &Path) -> (Router, ManifestIndex) {
    let index =
        load_manifests_at_boot(&[], None, &[root.to_path_buf()], ReservedHosts::default()).unwrap();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(NamedFactory));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: index.clone(),
        auth: ControlAuth::with_static_key(ROOT_KEY),
    });
    (app, index)
}

fn boot(prepare: impl FnOnce(&Path)) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    prepare(root.path());
    let (app, index) = serve(root.path());
    Fixture { root, app, index }
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra}")
}

fn write_app(root: &Path, name: &str, version: &str, extra: &str) -> PathBuf {
    let dir = root.join(format!("{name}@{version}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
    fs::write(dir.join(CODE.0), CODE.1).unwrap();
    dir
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    for (name, contents) in files {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    cursor.into_inner()
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                pending.push(path);
            } else {
                found.insert(path.clone(), Some(fs::read(&path).unwrap()));
            }
        }
    }
    found
}

async fn send(
    app: &Router,
    method: &str,
    host: &str,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/json");
    if uri.starts_with("/api/admin/") {
        request = request.header("authorization", format!("Bearer {ROOT_KEY}"));
    }
    let mut request = request.body(Body::from(body)).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((
            Ipv4Addr::new(10, 0, 0, 1),
            54321,
        ))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The version that answers `path`, or the status when no app does.
async fn answer(app: &Router, host: &str, path: &str) -> String {
    let (status, body) = send(app, "GET", host, path, vec![]).await;
    match body.strip_prefix("app:") {
        Some(label) if status == StatusCode::OK => label.to_string(),
        _ => status.as_u16().to_string(),
    }
}

impl Fixture {
    async fn admin(&self, action: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let uri = format!("/api/admin/workers/{action}");
        let (status, body) = send(&self.app, "POST", OPEN, &uri, body).await;
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    async fn done(&self, action: &str, body: Vec<u8>) {
        let (status, body) = self.admin(action, body).await;
        assert!(status.is_success(), "{action}: {status} {body}");
    }

    async fn promote(&self, name: &str, version: &str) {
        self.done(&format!("{name}/promote?version={version}"), vec![])
            .await;
    }

    async fn install(&self, name: &str, version: &str, extra: &str) -> (StatusCode, Value) {
        self.install_with("", name, version, extra).await
    }

    async fn install_with(
        &self,
        query: &str,
        name: &str,
        version: &str,
        extra: &str,
    ) -> (StatusCode, Value) {
        let text = manifest(name, version, extra);
        let zip = zip_package(&[("manifest.yaml", &text), CODE]);
        self.admin(&format!("install{query}"), zip).await
    }

    async fn delete(&self, name: &str, version: &str) {
        let uri = format!("/api/admin/workers/{name}?version={version}");
        let (status, body) = send(&self.app, "DELETE", OPEN, &uri, vec![]).await;
        assert!(status.is_success(), "delete {version}: {status} {body}");
    }

    async fn upload(
        &self,
        name: &str,
        version: &str,
        files: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        self.admin(
            &format!("{name}/files?version={version}"),
            zip_package(files),
        )
        .await
    }

    /// Upload a manifest with `extra` over the one of the version.
    async fn upload_manifest(&self, name: &str, version: &str, extra: &str) {
        let text = manifest(name, version, extra);
        let (status, body) = self
            .upload(name, version, &[("manifest.yaml", &text)])
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn remove_files(&self, name: &str, version: &str, paths: &[&str]) -> Value {
        let body = json!({ "paths": paths }).to_string().into_bytes();
        let action = format!("{name}/files/delete?version={version}");
        let (status, body) = self.admin(&action, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `path` is answered by `expected`, now and after a restart.
    async fn assert_answer(&self, step: &str, path: &str, expected: &str) {
        let restarted = serve(self.root.path()).0;
        for (moment, app) in [("now", &self.app), ("after a restart", &restarted)] {
            assert_eq!(
                answer(app, OPEN, path).await,
                expected,
                "{step}: {path} {moment}"
            );
        }
    }

    /// Another app cannot get `extra`, and the refusal writes nothing.
    async fn assert_taken(&self, case: &str, extra: &str) {
        let before = tree(self.root.path());
        let (status, body) = self.install("intruso", "1.0.0", extra).await;
        assert_collision(status, &body, case);
        assert_eq!(tree(self.root.path()), before, "{case}");
    }

    /// Another app can get `extra`; it is removed again.
    async fn assert_free(&self, case: &str, extra: &str) {
        let (status, body) = self.install("intruso", "1.0.0", extra).await;
        assert_eq!(status, StatusCode::CREATED, "{case}: {body}");
        self.delete("intruso", "1.0.0").await;
    }
}

fn assert_collision(status: StatusCode, body: &Value, case: &str) {
    assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
    assert_eq!(body["code"], "COLLISION", "{case}: {body}");
}

// --- [E1] the base follows the default version -----------------------------

/// Every operation that can change the default version, over one `base`.
async fn assert_base_follows_the_default(base: &str, path: &str) {
    let extra = format!("base: {base}\n");
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", &extra);
        write_app(root, "loja", "6.0.0", &extra);
    });
    let check = |step, expected| fixture.assert_answer(step, path, expected);
    check("boot", "loja@6.0.0").await;
    fixture.promote("loja", "5.0.0").await;
    check("promote of the older version", "loja@5.0.0").await;
    fixture.promote("loja", "6.0.0").await;
    check("promote of the newer version", "loja@6.0.0").await;
    fixture.done("loja/disable?version=6.0.0", vec![]).await;
    check("disable of the default", "loja@5.0.0").await;
    fixture.done("loja/enable?version=6.0.0", vec![]).await;
    check("enable", "loja@6.0.0").await;

    let (status, body) = fixture.install("loja", "7.0.0", &extra).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    check("install", "loja@7.0.0").await;
    let (status, body) = fixture
        .install_with("?staged=true", "loja", "8.0.0", &extra)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    check("staged install", "loja@7.0.0").await;
    let internal = format!("{extra}visibility: internal\n");
    let (status, body) = fixture.install("loja", "9.0.0", &internal).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    check("internal install", "loja@7.0.0").await;
    fixture.promote("loja", "8.0.0").await;
    check("promote of the staged version", "loja@8.0.0").await;

    fixture.delete("loja", "8.0.0").await;
    check("delete of the default", "loja@7.0.0").await;
    write_app(fixture.root.path(), "loja", "7.5.0", &extra);
    fixture
        .done("rescan", br#"{"dryRun":false}"#.to_vec())
        .await;
    check("rescan with a new version", "loja@7.5.0").await;
    fs::remove_dir_all(fixture.root.path().join("loja@7.5.0")).unwrap();
    fixture
        .done("rescan", br#"{"dryRun":false}"#.to_vec())
        .await;
    check("rescan without it", "loja@7.0.0").await;
}

#[tokio::test]
async fn the_root_base_follows_the_default_version() {
    assert_base_follows_the_default("/", ROOT).await;
}

#[tokio::test]
async fn a_path_base_follows_the_default_version() {
    assert_base_follows_the_default("/shop", "/shop/item").await;
}

/// The match itself does not change: whole segments, with or without the
/// final slash.
#[tokio::test]
async fn a_base_covers_whole_segments_only() {
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", "base: /shop\n");
        write_app(root, "loja", "6.0.0", "base: /shop\n");
    });
    fixture.promote("loja", "5.0.0").await;
    for path in ["/shop", "/shop/", "/shop/a/b"] {
        fixture.assert_answer("covered", path, "loja@5.0.0").await;
    }
    for path in ["/shopping", "/shopping/a", "/sho", ROOT] {
        fixture.assert_answer("not covered", path, "404").await;
    }
}

/// A visit that found the route before a promote gets the new default.
#[tokio::test]
async fn a_promote_between_the_route_and_the_version_is_seen() {
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", "base: /shop\n");
        write_app(root, "loja", "6.0.0", "base: /shop\n");
    });
    let (plugin, _) = fixture.index.plugin_for_path("/shop/item").unwrap();
    fixture.promote("loja", "5.0.0").await;
    let served = fixture.index.resolve_plugin_worker(&plugin).unwrap();
    assert_eq!(served.version, "5.0.0");
}

// --- [E2] only the base of the default version -----------------------------

#[tokio::test]
async fn a_base_the_default_does_not_declare_is_not_served() {
    for (base, path) in [("/", ROOT), ("/shop", "/shop/item")] {
        let extra = format!("base: {base}\n");
        let fixture = boot(|root| {
            write_app(root, "loja", "5.0.0", "");
            write_app(root, "loja", "6.0.0", &extra);
        });
        fixture.assert_answer("boot", path, "loja@6.0.0").await;
        fixture.promote("loja", "5.0.0").await;
        fixture.assert_answer("without the base", path, "404").await;
        fixture
            .assert_answer("name route", "/loja/", "loja@5.0.0")
            .await;
        fixture.promote("loja", "6.0.0").await;
        fixture.assert_answer("back", path, "loja@6.0.0").await;
    }
}

/// Without the route, the address answers what it would without the `base`.
#[tokio::test]
async fn an_unserved_base_gives_the_address_back_to_the_other_routes() {
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", "");
        write_app(root, "loja", "6.0.0", "base: /shop/item\n");
        write_app(root, "outra", "1.0.0", "base: /shop\n");
        write_app(root, "shop", "1.0.0", "");
    });
    let path = "/shop/item";
    fixture.assert_answer("boot", path, "loja@6.0.0").await;
    fixture.promote("loja", "5.0.0").await;
    fixture
        .assert_answer("shorter base", path, "outra@1.0.0")
        .await;
    fixture.done("outra/disable?version=1.0.0", vec![]).await;
    fixture
        .assert_answer("name route", path, "shop@1.0.0")
        .await;
}

#[tokio::test]
async fn a_staged_or_an_internal_version_never_serves_a_base() {
    for (base, path) in [("/", ROOT), ("/shop", "/shop")] {
        let extra = format!("base: {base}\n");
        let internal = format!("{extra}visibility: internal\n");
        let fixture = boot(|root| {
            write_app(root, "rascunho", "1.0.0", &internal);
        });
        fixture.assert_answer("internal", path, "404").await;
        fixture.delete("rascunho", "1.0.0").await;
        let (status, body) = fixture
            .install_with("?staged=true", "loja", "1.0.0", &extra)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        fixture.assert_answer("staged", path, "404").await;
    }
}

// --- [E3] the base belongs to the app --------------------------------------

#[tokio::test]
async fn a_base_out_of_service_still_belongs_to_the_app() {
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", "");
        write_app(root, "loja", "6.0.0", "base: /shop\n");
    });
    fixture.promote("loja", "5.0.0").await;
    fixture
        .assert_taken("lost the route", "base: /shop\n")
        .await;
    fixture.assert_taken("final slash", "base: /shop/\n").await;
    fixture.assert_taken("no first slash", "base: shop\n").await;
    fixture.done("loja/disable?version=6.0.0", vec![]).await;
    fixture.assert_taken("disabled", "base: /shop\n").await;
    fixture.assert_free("other word", "base: /shopping\n").await;
    fixture.assert_free("below", "base: /shop/ofertas\n").await;
    // The owner goes on publishing.
    let (status, body) = fixture.install("loja", "7.0.0", "base: /shop\n").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    fixture.promote("loja", "7.0.0").await;
    fixture.assert_answer("owner", "/shop", "loja@7.0.0").await;
    fixture.delete("loja", "7.0.0").await;
    fixture.delete("loja", "5.0.0").await;
    fixture.assert_taken("last version", "base: /shop\n").await;
    fixture.delete("loja", "6.0.0").await;
    fixture
        .assert_free("no version left", "base: /shop\n")
        .await;
}

#[tokio::test]
async fn a_staged_or_an_internal_version_owns_its_base() {
    for (query, extra) in [
        ("?staged=true", "base: /\n"),
        ("", "base: /\nvisibility: internal\n"),
    ] {
        let fixture = boot(|_| {});
        let (status, body) = fixture.install_with(query, "loja", "1.0.0", extra).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        fixture.assert_taken(extra, "base: /\n").await;
        let (_, body) = fixture
            .install_with("?staged=true", "intruso", "1.0.0", "base: /\n")
            .await;
        assert_eq!(body["code"], "COLLISION", "{body}");
    }
}

/// The owner is the full name: `@acme/loja` is another app.
#[tokio::test]
async fn the_owner_of_a_base_is_the_full_name() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0.0", "base: /shop\n");
    });
    let (status, body) = fixture
        .install("@acme/loja", "2.0.0", "base: /shop\n")
        .await;
    assert_collision(status, &body, "namespace");
    fixture.assert_answer("owner", "/shop", "loja@1.0.0").await;
}

#[tokio::test]
async fn a_files_upload_does_not_take_the_base_of_another_app() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0.0", "base: /shop\n");
        write_app(root, "outro", "1.0.0", "");
    });
    let before = tree(fixture.root.path());
    let text = manifest("outro", "1.0.0", "base: /shop\n");
    let (status, body) = fixture
        .upload("outro", "1.0.0", &[("manifest.yaml", &text)])
        .await;
    assert_collision(status, &body, "upload");
    assert_eq!(tree(fixture.root.path()), before);
    // A base that only the disk has counts too.
    fixture
        .upload_manifest("outro", "1.0.0", "base: /outro\n")
        .await;
    fixture.assert_taken("on disk", "base: /outro\n").await;
}

/// Two apps already on disk with one `base` both load, and both go on
/// publishing. The directory order decides, as before.
#[tokio::test]
async fn a_base_repeated_on_disk_takes_no_app_down() {
    let fixture = boot(|root| {
        for name in ["a-loja", "b-loja"] {
            write_app(root, name, "1.0.0", "base: /shop\n");
        }
        for name in ["c-site", "d-site"] {
            write_app(root, name, "1.0.0", "base: /\n");
        }
    });
    for (path, expected) in [
        ("/shop", "a-loja@1.0.0"),
        (ROOT, "d-site@1.0.0"),
        ("/a-loja/", "a-loja@1.0.0"),
        ("/b-loja/", "b-loja@1.0.0"),
        ("/c-site/", "c-site@1.0.0"),
        ("/d-site/", "d-site@1.0.0"),
    ] {
        fixture.assert_answer("repeated", path, expected).await;
    }
    fixture.done("a-loja/disable?version=1.0.0", vec![]).await;
    fixture
        .assert_answer("one left", "/shop", "b-loja@1.0.0")
        .await;
    let (status, body) = fixture.install("b-loja", "2.0.0", "base: /shop\n").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    fixture
        .assert_answer("published", "/shop", "b-loja@2.0.0")
        .await;
}

// --- [E5] the hosts of a changed manifest ----------------------------------

const NEW_HOST: &str = "hosts: [novo.test]\n";

/// `novo.test` is on no route: the control plane and the apps by name answer.
async fn assert_no_host_route(app: &Router, case: &str) {
    let (status, _) = send(app, "GET", "novo.test", "/health", vec![]).await;
    assert_eq!(status, StatusCode::OK, "{case}");
    assert_eq!(
        answer(app, "novo.test", "/vizinho/").await,
        "vizinho@1.0.0",
        "{case}"
    );
}

fn with_neighbor(root: &Path) {
    write_app(root, "vizinho", "1.0.0", "");
}

#[tokio::test]
async fn an_uploaded_host_is_owned_at_once_and_served_after_the_next_load() {
    let fixture = boot(|root| {
        with_neighbor(root);
        write_app(root, "loja", "1.0.0", "hosts: [loja.test]\n");
    });
    fixture.assert_free("before", NEW_HOST).await;
    let both = "hosts: [loja.test, novo.test]\n";
    fixture.upload_manifest("loja", "1.0.0", both).await;
    fixture.assert_taken("uploaded", NEW_HOST).await;
    assert_no_host_route(&fixture.app, "after the upload").await;
    assert_eq!(answer(&fixture.app, "loja.test", "/x").await, "loja@1.0.0");

    let (restarted, _) = serve(fixture.root.path());
    assert_eq!(answer(&restarted, "novo.test", "/x").await, "loja@1.0.0");
}

#[tokio::test]
async fn a_host_stays_owned_while_a_manifest_on_disk_declares_it() {
    let fixture = boot(|root| {
        with_neighbor(root);
        write_app(root, "loja", "1.0.0", NEW_HOST);
        write_app(root, "loja", "2.0.0", "");
    });
    fixture.upload_manifest("loja", "2.0.0", NEW_HOST).await;
    fixture.delete("loja", "1.0.0").await;
    fixture.assert_taken("declared by 2.0.0", NEW_HOST).await;
    assert_no_host_route(&fixture.app, "after the delete").await;
    let (restarted, _) = serve(fixture.root.path());
    assert_eq!(answer(&restarted, "novo.test", "/x").await, "loja@2.0.0");

    fixture.delete("loja", "2.0.0").await;
    fixture.assert_free("no version left", NEW_HOST).await;
}

#[tokio::test]
async fn a_host_dropped_by_an_upload_is_free_once_nothing_serves_it() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0.0", "hosts: [loja.test]\n");
    });
    fixture.upload_manifest("loja", "1.0.0", NEW_HOST).await;
    fixture
        .assert_taken("still served", "hosts: [loja.test]\n")
        .await;
    fixture.assert_taken("declared", NEW_HOST).await;
    fixture
        .upload_manifest("loja", "1.0.0", "hosts: [loja.test]\n")
        .await;
    fixture.assert_free("not declared any more", NEW_HOST).await;
}

#[tokio::test]
async fn a_manifest_put_in_effect_by_a_files_delete_registers_its_hosts() {
    let fixture = boot(|root| {
        with_neighbor(root);
        let dir = write_app(root, "loja", "1.0.0", "");
        let second = manifest("loja", "1.0.0", NEW_HOST);
        fs::write(dir.join("manifest.yml"), second).unwrap();
        fs::write(dir.join("nota.txt"), "x").unwrap();
    });
    let body = fixture.remove_files("loja", "1.0.0", &["nota.txt"]).await;
    assert_eq!(body["deleted"], json!(["nota.txt"]), "{body}");
    fixture.assert_free("not in effect", NEW_HOST).await;
    let body = fixture
        .remove_files("loja", "1.0.0", &["manifest.yaml"])
        .await;
    assert_eq!(body["deleted"], json!(["manifest.yaml"]), "{body}");
    fixture.assert_taken("in effect", NEW_HOST).await;
    assert_no_host_route(&fixture.app, "after the files delete").await;
}

/// The second entry cannot be written (its parent is a file), so the first one
/// is put back and the host with it.
#[tokio::test]
async fn an_undone_upload_leaves_no_owner() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0.0", "hosts: [loja.test]\n");
    });
    let before = tree(fixture.root.path());
    let text = manifest("loja", "1.0.0", NEW_HOST);
    let files = [("manifest.yaml", text.as_str()), ("index.ts/x", "x")];
    let (status, body) = fixture.upload("loja", "1.0.0", &files).await;
    assert!(!status.is_success(), "{status} {body}");
    assert_eq!(tree(fixture.root.path()), before);
    fixture.assert_free("undone", NEW_HOST).await;
    fixture.assert_taken("kept", "hosts: [loja.test]\n").await;
}

/// (EDG-195) An upload that ends before its first effect has reserved nothing.
#[tokio::test]
async fn an_upload_that_cannot_read_the_revision_leaves_no_owner() {
    let mut dir = std::path::PathBuf::new();
    let fixture = boot(|root| {
        dir = write_app(root, "loja", "1.0.0", "hosts: [loja.test]\n");
    });
    std::os::unix::fs::symlink("nowhere", dir.join(".edger-revision")).unwrap();
    let text = manifest("loja", "1.0.0", NEW_HOST);
    let files = [("manifest.yaml", text.as_str())];
    let (status, body) = fixture.upload("loja", "1.0.0", &files).await;
    assert!(!status.is_success(), "{status} {body}");
    fixture.assert_free("refused", NEW_HOST).await;
}

#[tokio::test]
async fn an_upload_that_keeps_the_hosts_changes_nothing() {
    let fixture = boot(|root| {
        with_neighbor(root);
        write_app(root, "loja", "1.0.0", "hosts: [loja.test]\n");
    });
    let same = manifest("loja", "1.0.0", "hosts: [loja.test]\n");
    for files in [
        vec![("nota.txt", "x")],
        vec![("manifest.yaml", same.as_str())],
        // Unreadable for the load: what was declared stays owned.
        vec![("manifest.yaml", "name: [broken")],
    ] {
        let (status, body) = fixture.upload("loja", "1.0.0", &files).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        fixture.assert_taken("kept", "hosts: [loja.test]\n").await;
        fixture.assert_free("not declared", NEW_HOST).await;
        assert_eq!(answer(&fixture.app, "loja.test", "/x").await, "loja@1.0.0");
    }
}

/// [E6] The refusal comes before any write, also for a host that the other app
/// has only on disk.
#[tokio::test]
async fn an_upload_with_the_host_of_another_app_is_refused_before_any_write() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0.0", "");
        write_app(root, "outro", "1.0.0", "hosts: [outro.test]\n");
    });
    fixture.upload_manifest("loja", "1.0.0", NEW_HOST).await;
    let before = tree(fixture.root.path());
    for (name, extra) in [("outro", NEW_HOST), ("loja", "hosts: [outro.test]\n")] {
        let text = manifest(name, "1.0.0", extra);
        let (status, body) = fixture
            .upload(name, "1.0.0", &[("manifest.yaml", &text)])
            .await;
        assert_collision(status, &body, name);
    }
    assert_eq!(tree(fixture.root.path()), before);
}

// --- a `force` install that ends or is undone ------------------------------

const DRAFT: &str = "visibility: internal\nbase: /shop\nhosts: [loja.test]\n";

/// The internal draft `loja@1.0.0`, loaded with `loja.test` and `/shop`; an
/// upload changed them on disk to `disco.test` and `/disco`.
async fn with_draft() -> (Fixture, String) {
    let fixture = boot(|_| {});
    let (status, body) = fixture.install("loja", "1.0.0", DRAFT).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let text = DRAFT
        .replace("loja.test", "disco.test")
        .replace("/shop", "/disco");
    let text = manifest("loja", "1.0.0", &text);
    let (status, body) = fixture
        .upload("loja", "1.0.0", &[("manifest.yaml", &text)])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].as_str().unwrap().to_string();
    (fixture, revision)
}

const CLAIMS: [&str; 4] = [
    "base: /shop\n",
    "base: /disco\n",
    "hosts: [loja.test]\n",
    "hosts: [disco.test]\n",
];

impl Fixture {
    /// Replace the draft by one that declares nothing but `extra`.
    async fn force(
        &self,
        revision: &str,
        extra: &str,
        files: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let text = manifest("loja", "1.0.0", &format!("visibility: internal\n{extra}"));
        let mut package = vec![("manifest.yaml", text.as_str()), CODE];
        package.extend(files);
        let request = Request::builder()
            .method("POST")
            .uri("/api/admin/workers/install?force=true")
            .header("host", OPEN)
            .header("authorization", format!("Bearer {ROOT_KEY}"))
            .header("x-edger-expected-revision", revision)
            .body(Body::from(zip_package(&package)))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn assert_all_taken(&self, case: &str) {
        for claim in CLAIMS {
            let (status, body) = self.install("intruso", "1.0.0", claim).await;
            assert_collision(status, &body, &format!("{case}: {claim}"));
        }
    }
}

/// A `release` that says it started and ends with `end` when it is told to.
fn held_release(dir: &Path, end: &str) -> String {
    let (started, go) = (dir.join("started"), dir.join("go"));
    format!(
        "release: \"touch {}; for i in $(seq 1000); do [ -e {} ] && break; sleep 0.01; done; {end}\"\n",
        started.display(),
        go.display()
    )
}

async fn started(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("started").exists() {
        assert!(Instant::now() < deadline, "the release did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_failed_release_of_a_force_install_brings_everything_back() {
    let (fixture, revision) = with_draft().await;
    let signals = tempfile::tempdir().unwrap();
    let dir = fixture.index.resolve_worker("loja", None).unwrap().dir;
    let before = tree(&dir);
    let release = held_release(signals.path(), "exit 1");
    let others = async {
        started(signals.path()).await;
        fixture.assert_all_taken("during the release").await;
        fs::write(signals.path().join("go"), "").unwrap();
    };
    let ((status, body), ()) = tokio::join!(fixture.force(&revision, &release, &[]), others);
    assert_eq!(body["code"], "RELEASE_FAILED", "{status} {body}");
    assert_eq!(tree(&dir), before);
    fixture.assert_all_taken("after the rollback").await;
    assert_eq!(
        fixture.index.host_owner("loja.test").as_deref(),
        Some("loja")
    );
    // The routes are the ones of the entry that was loaded.
    assert_eq!(fixture.index.host_owner("disco.test"), None);
    let loja = fixture.index.resolve_worker("loja", None).unwrap();
    assert!(loja.config.enabled && loja.config.release_command.is_none());
}

#[tokio::test]
async fn a_failed_health_check_of_a_force_install_brings_everything_back() {
    let (fixture, revision) = with_draft().await;
    let health = "healthCheck:\n  path: /health\n  mode: on-deploy\n";
    let (status, body) = fixture
        .force(&revision, health, &[("unhealthy.txt", "")])
        .await;
    assert_eq!(
        body["code"], "DEPLOY_HEALTH_CHECK_FAILED",
        "{status} {body}"
    );
    fixture.assert_all_taken("after the rollback").await;
    assert_eq!(
        fixture.index.host_owner("loja.test").as_deref(),
        Some("loja")
    );
}

/// The rollback cannot put the files back: the app owns what it had anyway.
#[tokio::test]
async fn a_rollback_that_fails_midway_releases_nothing() {
    let (fixture, revision) = with_draft().await;
    let swaps = fixture.root.path().join(".edger-swaps");
    let release = format!("release: \"mv {0} {0}-away; exit 1\"\n", swaps.display());
    let (status, body) = fixture.force(&revision, &release, &[]).await;
    assert_eq!(body["code"], "DEPLOY_IO", "{status} {body}");
    fixture.assert_all_taken("rollback failed").await;
}

#[tokio::test]
async fn a_force_install_that_ends_frees_what_it_no_longer_declares() {
    let (fixture, revision) = with_draft().await;
    let signals = tempfile::tempdir().unwrap();
    let release = held_release(signals.path(), "true");
    let others = async {
        started(signals.path()).await;
        fixture.assert_all_taken("during the release").await;
        fs::write(signals.path().join("go"), "").unwrap();
    };
    let extra = format!("{release}hosts: [novo.test]\n");
    let ((status, body), ()) = tokio::join!(fixture.force(&revision, &extra, &[]), others);
    assert_eq!(status, StatusCode::OK, "{body}");
    for claim in CLAIMS {
        fixture.assert_free("after the commit", claim).await;
    }
    fixture
        .assert_taken("declared by the new one", NEW_HOST)
        .await;
}

// --- versions that the routes cannot compare -------------------------------

#[tokio::test]
async fn an_install_refuses_a_version_that_the_routes_cannot_compare() {
    let fixture = boot(|_| {});
    let before = tree(fixture.root.path());
    let long = "9".repeat(5000);
    for version in [
        "1.0", "2", "v1.0.0", "01.0.0", "1.0.0.0", " 1.0.0", "1.0.0 ", "1.0.0-", "", "Latest",
        &long,
    ] {
        for query in ["", "?staged=true", "?force=true"] {
            let (status, body) = fixture
                .install_with(query, "loja", version, "base: /shop\n")
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{version:?}: {body}");
            assert_eq!(body["code"], "DEPLOY_INVALID_PACKAGE", "{body}");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains("such as 1.0.0"), "{message}");
            assert!(message.len() < 600, "{}", message.len());
        }
    }
    let package = r#"{"name":"loja","version":"1.0"}"#;
    let zip = zip_package(&[("package.json", package), CODE]);
    let (status, body) = fixture.admin("install", zip).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "package.json: {body}");
    assert_eq!(tree(fixture.root.path()), before);
}

#[tokio::test]
async fn an_install_accepts_every_version_that_the_routes_compare() {
    for version in [
        "1.0.0",
        "2026.12.25",
        "1.0.0-rc.1",
        "1.0.0+x",
        "0.0.0",
        "latest",
    ] {
        let fixture = boot(|_| {});
        let (status, body) = fixture.install("loja", version, "base: /shop\n").await;
        assert_eq!(status, StatusCode::CREATED, "{version}: {body}");
        let label = format!("loja@{version}");
        fixture.assert_answer(version, "/loja/", &label).await;
        fixture.assert_answer(version, "/shop", &label).await;
    }
    let fixture = boot(|_| {});
    let text = "name: loja\nentrypoint: index.ts\nkind: fetch\n";
    let zip = zip_package(&[("manifest.yaml", text), CODE]);
    let (status, body) = fixture.admin("install", zip).await;
    assert_eq!(status, StatusCode::CREATED, "no version: {body}");
    assert_eq!(body["version"], "latest");
}

/// What the changelog tells the operator to do gives the address back.
#[tokio::test]
async fn an_incomplete_version_on_disk_loads_and_gives_way_to_a_full_one() {
    let fixture = boot(|root| {
        write_app(root, "loja", "1.0", "base: /shop\n");
    });
    assert_eq!(fixture.index.worker_refs().len(), 1);
    fixture.assert_answer("alone", "/shop", "404").await;
    let (status, body) = fixture.install("loja", "2.0.0", "base: /shop\n").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    fixture.assert_answer("both enabled", "/shop", "404").await;
    fixture.done("loja/disable?version=1.0", vec![]).await;
    fixture
        .assert_answer("old one off", "/shop", "loja@2.0.0")
        .await;
    fixture
        .assert_answer("old one off", "/loja/", "loja@2.0.0")
        .await;
}

// --- the real binary -------------------------------------------------------

struct Edger {
    child: Child,
    port: Port,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Edger {
    fn start(dir: &Path) -> Self {
        let mut port = Port::free();
        for name in ["workers", "core", "home"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        command
            .clean_env()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir)
            .env("EDGER_BIND", "127.0.0.1")
            .env("RUNTIME_WORKER_DIRS", dir.join("workers"))
            .env("EDGER_CORE_WORKER_DIR", dir.join("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.join("overlay"))
            .env("EDGER_API_KEYS_DB", dir.join("api-keys.db"))
            .env("EDGER_APP_SECRETS_DB", dir.join("app-secrets.db"))
            .env("ROOT_API_KEY", ROOT_KEY)
            .current_dir(dir)
            .stdin(Stdio::null());
        let limit = Duration::from_secs(30);
        let deadline = Instant::now() + limit;
        let child = edger_port::launch(&mut command, &mut port, &dir.join("edger.log"), limit);
        let mut edger = Self { child, port };
        while !edger
            .request("GET", "/ready")
            .is_ok_and(|text| text.starts_with("HTTP/1.1 200"))
        {
            assert!(
                edger.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "the binary is not ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        edger
    }

    fn request(&self, method: &str, path: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port.number()))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nhost: edger.example\r\nauthorization: Bearer {ROOT_KEY}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        Ok(String::from_utf8_lossy(&response).into_owned())
    }
}

#[test]
fn the_binary_serves_the_base_of_the_promoted_version_also_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    for (name, base) in [("site", "/"), ("loja", "/shop")] {
        for version in ["5.0.0", "6.0.0"] {
            let app = dir.path().join(format!("workers/{name}@{version}"));
            fs::create_dir_all(&app).unwrap();
            fs::write(
                app.join("manifest.yaml"),
                format!("name: {name}\nversion: \"{version}\"\nentrypoint: index.html\nkind: static\nbase: {base}\n"),
            )
            .unwrap();
            fs::write(app.join("index.html"), format!("<p>{name}@{version}</p>")).unwrap();
        }
    }
    let assert_served = |edger: &Edger, version: &str| {
        for (path, name) in [(ROOT, "site"), ("/shop/", "loja")] {
            let page = edger.request("GET", path).unwrap();
            assert!(
                page.contains(&format!("{name}@{version}")),
                "{path}: {page}"
            );
        }
    };
    let edger = Edger::start(dir.path());
    assert_served(&edger, "6.0.0");
    for name in ["site", "loja"] {
        let path = format!("/api/admin/workers/{name}/promote?version=5.0.0");
        let answer = edger.request("POST", &path).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
    assert_served(&edger, "5.0.0");
    drop(edger);
    assert_served(&Edger::start(dir.path()), "5.0.0");
}

// --- EDG-142: a draft that cannot be compared ------------------------------

const DRAFTS: [&str; 3] = ["draft", "1.0", "v2.0.0"];

/// [E2] An enabled internal draft whose version is not a semantic version does
/// not take the host, the name route, the base nor the cron of the app down.
#[tokio::test]
async fn a_draft_that_cannot_be_compared_does_not_take_the_app_down() {
    const HOST: &str = "loja.example";
    for draft in DRAFTS {
        let fixture = boot(|root| {
            let public = format!("hosts: [{HOST}]\nnameRoute: true\nbase: /shop\n");
            write_app(root, "loja", "5.0.0", &public);
            write_app(root, "loja", "6.0.0", &public);
            let internal = format!("visibility: internal\n{public}");
            write_app(root, "loja", draft, &internal);
        });
        for app in [&fixture.app, &serve(fixture.root.path()).0] {
            for (host, path) in [
                (HOST, "/"),
                (HOST, "/a"),
                (OPEN, "/loja/"),
                (OPEN, "/shop/"),
            ] {
                assert_eq!(
                    answer(app, host, path).await,
                    "loja@6.0.0",
                    "{draft}: {host}{path}"
                );
            }
        }
        let default = |name| fixture.index.resolve_default_version(name);
        assert_eq!(default("loja").as_deref(), Some("6.0.0"), "{draft}");
        let resolve = |version| {
            let found = fixture.index.resolve_worker("loja", version);
            found
                .map(|worker| worker.version)
                .map_err(|error| error.code)
        };
        assert_eq!(resolve(Some("^5")).unwrap(), "5.0.0", "{draft}");
        assert_eq!(resolve(Some("latest")).unwrap(), "6.0.0", "{draft}");
        // Whoever asks for the draft itself still gets it.
        assert_eq!(resolve(Some(draft)).unwrap(), draft);
        // Nor is it in the way of a toggle without a version.
        for (action, served) in [("disable", "loja@5.0.0"), ("enable", "loja@6.0.0")] {
            fixture.done(&format!("loja/{action}"), vec![]).await;
            assert_eq!(answer(&fixture.app, HOST, "/").await, served, "{draft}");
        }
        fixture.promote("loja", "5.0.0").await;
        assert_eq!(
            answer(&fixture.app, HOST, "/").await,
            "loja@5.0.0",
            "{draft}"
        );
    }
}

/// The two sides of the rule: a public version that cannot be compared still
/// fails the app, and so does a draft when there is nothing else.
#[tokio::test]
async fn only_an_internal_draft_next_to_another_version_is_left_out() {
    const HOST: &str = "loja.example";
    let hosts = format!("hosts: [{HOST}]\n");
    let fixture = boot(|root| {
        write_app(root, "loja", "5.0.0", &hosts);
        write_app(root, "loja", "draft", &hosts);
        write_app(root, "sozinho", "draft", "visibility: internal\n");
    });
    assert_eq!(fixture.index.resolve_default_version("loja"), None);
    assert!(fixture.index.worker_for_host(HOST).is_none());
    let alone = fixture.index.resolve_worker("sozinho", None).unwrap_err();
    assert_eq!(alone.code, "PARSE_ERROR");
}

/// [E2] The log says it at the load, for an internal version too, and only for
/// the versions that cannot be compared.
#[test]
fn the_log_names_a_draft_that_cannot_be_compared() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workers");
    write_app(&root, "loja", "5.0.0", "");
    write_app(&root, "loja", "5.0.0-draft.1", "visibility: internal\n");
    write_app(&root, "loja", "rascunho", "visibility: internal\n");
    write_app(&root, "outra", "aberta", "");
    drop(Edger::start(dir.path()));
    let log = fs::read_to_string(dir.path().join("edger.log")).unwrap();
    let warned: Vec<_> = log
        .lines()
        .filter(|line| line.contains("is not a full semantic version"))
        .collect();
    assert_eq!(warned.len(), 2, "{log}");
    let of = |version: &str| *warned.iter().find(|line| line.contains(version)).unwrap();
    assert!(of("rascunho").contains("this internal version"), "{log}");
    assert!(
        of("rascunho").contains("the other versions of the app answer"),
        "{log}"
    );
    assert!(of("aberta").contains("the app answers neither"), "{log}");
}
