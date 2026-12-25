//! EDG-130: a page with an isolated origin (`Origin: null`) can load the static
//! files that EdgeR itself serves for a user app, and nothing else.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use edger_core::{Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

const ASSET: &str = "/assets/app-AbCd1234.js";

/// The code of an app. `/own` sends its own CORS header.
struct Guest;

impl Guest {
    fn answer(req: &SerializedRequest) -> SerializedResponse {
        let mut headers: Vec<(String, String)> = vec![
            ("content-type".into(), "text/plain".into()),
            ("etag".into(), "W/\"guest\"".into()),
        ];
        if req.uri.ends_with("/own") {
            headers.push((
                "access-control-allow-origin".into(),
                "https://own.example".into(),
            ));
        }
        SerializedResponse {
            status: 200,
            headers,
            body: Some("guest".into()),
        }
    }
}

#[async_trait]
impl Isolate for Guest {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(Self::answer(&req))
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(Self::answer(&req))
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Err(IsolationError::new("UNEXPECTED_SPA", "served by the host"))
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Ok(Self::answer(&req))
    }
}

struct Factory;

impl IsolateFactory for Factory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        Box::new(Guest)
    }
}

/// Writes an app. `client` is the directory of its static files.
fn write_app(root: &Path, name: &str, client: &str, extra: &str) {
    let dir = root.join(name);
    let files = dir.join(client);
    fs::create_dir_all(files.join("assets")).unwrap();
    fs::write(
        dir.join("manifest.yaml"),
        format!("name: {name}\nversion: \"1.0.0\"\n{extra}"),
    )
    .unwrap();
    fs::write(dir.join("server.ts"), "export default () => {};").unwrap();
    fs::write(dir.join("module.wasm"), "module").unwrap();
    fs::write(files.join("index.html"), "<!doctype html><p>page</p>").unwrap();
    fs::write(files.join("app.js"), "export {};").unwrap();
    fs::create_dir(files.join("api")).unwrap();
    fs::write(files.join("api/data.js"), "export {};").unwrap();
    fs::write(files.join("large.js"), "// large\n".repeat(400)).unwrap();
    fs::write(files.join(&ASSET[1..]), "// asset\n".repeat(400)).unwrap();
    fs::write(files.join(format!("{}.br", &ASSET[1..])), "br").unwrap();
    fs::write(files.join(format!("{}.gz", &ASSET[1..])), "gz").unwrap();
}

struct Fixture {
    app: Router,
    _root: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let (apps, core) = (root.path().join("apps"), root.path().join("core"));
    let spa = "entrypoint: index.html\nkind: spa\n";
    write_app(&apps, "site", "", spa);
    write_app(
        &apps,
        "hosted",
        "",
        &format!("{spa}hosts: [\"hosted.example\"]\n"),
    );
    write_app(&apps, "based", "", &format!("{spa}base: /shop\n"));
    write_app(
        &apps,
        "hono-app",
        "client",
        "entrypoint: server.ts\nkind: fullstack\nadapter: hono\nclientDir: client\n",
    );
    write_app(
        &apps,
        "tanstack-app",
        "client",
        "entrypoint: server.ts\nkind: fullstack\nadapter: tanstack\nclientDir: client\n",
    );
    // The code of the app also owns its server routes below an asset prefix.
    write_app(
        &apps,
        "tanstack-root",
        "client",
        "entrypoint: server.ts\nkind: fullstack\nadapter: tanstack\nclientDir: client\nassetPrefixes: [\"/\"]\n",
    );
    write_app(
        &apps,
        "hono-hosted",
        "client",
        "entrypoint: server.ts\nkind: fullstack\nadapter: hono\nclientDir: client\nhosts: [\"hono.example\"]\n",
    );
    write_app(
        &apps,
        "wasm-app",
        "client",
        "kind: fullstack\nadapter: wasm\nclientDir: client\nwasmBackend:\n  entrypoint: module.wasm\n  apiPrefix: /api\n",
    );
    write_app(&apps, "code", "", "entrypoint: server.ts\nkind: fetch\n");
    for name in ["cpanel", "webide"] {
        write_app(&core, name, "", spa);
    }

    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(Factory));
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index: load_manifests_at_boot(&[core], None, &[apps], ReservedHosts::default()).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    });
    Fixture { app, _root: root }
}

impl Fixture {
    async fn send(
        &self,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap) {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        (response.status(), response.headers().clone())
    }

    async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap) {
        self.send(Method::GET, uri, headers).await
    }
}

const NULL: (&str, &str) = ("origin", "null");

fn allowed(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all("access-control-allow-origin")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect()
}

fn varies_on(headers: &HeaderMap, field: &str) -> bool {
    headers.get_all("vary").iter().any(|value| {
        value
            .to_str()
            .unwrap()
            .split(',')
            .any(|item| item.trim().eq_ignore_ascii_case(field))
    })
}

/// The answer for an isolated page: readable by any origin, never with
/// credentials, and never shared by a cache with another origin.
#[track_caller]
fn assert_open(headers: &HeaderMap, case: &str) {
    assert_eq!(allowed(headers), ["*"], "{case}");
    assert!(varies_on(headers, "origin"), "{case}: {headers:?}");
    assert_no_credentials(headers, case);
}

#[track_caller]
fn assert_no_credentials(headers: &HeaderMap, case: &str) {
    assert!(
        !headers.contains_key("access-control-allow-credentials"),
        "{case}"
    );
}

/// Nothing of the rule, `Vary` included.
#[track_caller]
fn assert_untouched(headers: &HeaderMap, case: &str) {
    assert!(allowed(headers).is_empty(), "{case}: {headers:?}");
    assert!(!varies_on(headers, "origin"), "{case}: {headers:?}");
    assert!(
        !headers.contains_key("access-control-allow-credentials"),
        "{case}"
    );
}

#[tokio::test]
async fn an_isolated_page_loads_the_static_files_of_a_user_app() {
    let edger = fixture();
    for uri in [
        "/site/app.js",
        "/site@1.0.0/app.js",
        "/site@1.0.0/",
        "/site@1.0.0/a/route/of/the/page",
        "/shop/app.js",
        "/hono-app/assets/app-AbCd1234.js",
        "/tanstack-app/assets/app-AbCd1234.js",
        // Outside the asset prefixes, but still a file read by the host.
        "/tanstack-app/app.js",
        "/tanstack-root/app.js",
        "/wasm-app/app.js",
        "/wasm-app/",
    ] {
        for method in [Method::GET, Method::HEAD] {
            let case = format!("{method} {uri}");
            let (status, headers) = edger.send(method, uri, &[NULL]).await;
            assert_eq!(status, StatusCode::OK, "{case}");
            assert_open(&headers, &case);
        }
    }
    for (host, uri) in [("hosted.example", "/app.js"), ("hono.example", ASSET)] {
        let (status, headers) = edger.get(uri, &[NULL, ("host", host)]).await;
        assert_eq!(status, StatusCode::OK, "{host}");
        assert_open(&headers, host);
    }
}

#[tokio::test]
async fn any_other_origin_gets_no_permission_but_the_answer_still_varies() {
    let edger = fixture();
    let cases: &[&[(&str, &str)]] = &[
        &[],
        &[("origin", "")],
        &[("origin", "NULL")],
        &[("origin", "Null")],
        &[("origin", "null, null")],
        &[("origin", "null https://other.example")],
        &[("origin", "\"null\"")],
        &[NULL, NULL],
        &[NULL, ("origin", "https://other.example")],
        &[("origin", "https://other.example"), NULL],
        &[("origin", "https://other.example")],
        &[("origin", "https://null")],
    ];
    for uri in ["/site@1.0.0/app.js", "/hono-app/assets/app-AbCd1234.js"] {
        for request in cases {
            let (status, headers) = edger.get(uri, request).await;
            let case = format!("{uri} {request:?}");
            assert_eq!(status, StatusCode::OK, "{case}");
            assert!(allowed(&headers).is_empty(), "{case}: {headers:?}");
            assert!(varies_on(&headers, "origin"), "{case}: {headers:?}");
            assert_no_credentials(&headers, &case);
        }
        // The control of the list above.
        assert_open(&edger.get(uri, &[NULL]).await.1, uri);
    }
}

#[tokio::test]
async fn a_304_and_every_encoding_keep_the_answer_of_the_origin() {
    let edger = fixture();
    for app in ["site", "hono-app"] {
        let uri = format!("/{app}{ASSET}");
        for encoding in ["br", "gzip", "identity"] {
            let accept = ("accept-encoding", encoding);
            let (status, headers) = edger.get(&uri, &[NULL, accept]).await;
            let case = format!("{uri} {encoding}");
            assert_eq!(status, StatusCode::OK, "{case}");
            let served = headers.get("content-encoding").map(|v| v.to_str().unwrap());
            assert_eq!(
                served,
                Some(encoding).filter(|e| *e != "identity"),
                "{case}"
            );
            assert_open(&headers, &case);
            assert!(varies_on(&headers, "accept-encoding"), "{case}");

            let etag = headers["etag"].to_str().unwrap().to_string();
            let known = ("if-none-match", etag.as_str());
            let (status, headers) = edger.get(&uri, &[NULL, accept, known]).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{case}");
            assert_open(&headers, &format!("304 {case}"));
            assert!(varies_on(&headers, "accept-encoding"), "304 {case}");

            let (status, headers) = edger.get(&uri, &[accept, known]).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{case}");
            assert!(allowed(&headers).is_empty(), "304 without origin {case}");
            assert!(varies_on(&headers, "origin"), "304 without origin {case}");
        }
    }
    // Compressed on the way out, not from a file next to the original.
    let (_, headers) = edger
        .get("/site/large.js", &[NULL, ("accept-encoding", "br")])
        .await;
    assert_eq!(headers["content-encoding"], "br");
    assert_open(&headers, "compressed on the way out");
    assert!(varies_on(&headers, "accept-encoding"));
}

#[tokio::test]
async fn the_code_of_an_app_answers_for_itself() {
    let edger = fixture();
    for uri in [
        "/code/",
        "/hono-app/data",
        // A file that exists, but outside what the host serves.
        "/hono-app/app.js",
        "/tanstack-app/data",
        "/tanstack-app/api/data.js",
        "/tanstack-app/%61pi/data.js",
        "/tanstack-root/api/data.js",
        "/wasm-app/api/data",
    ] {
        let (status, headers) = edger.get(uri, &[NULL]).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(headers["etag"], "W/\"guest\"", "{uri}: not the guest");
        assert_untouched(&headers, uri);

        let (status, headers) = edger
            .get(uri, &[NULL, ("if-none-match", "W/\"guest\"")])
            .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{uri}");
        assert_untouched(&headers, uri);
    }
    for uri in [
        "/code/own",
        "/hono-app/own",
        "/tanstack-app/own",
        "/wasm-app/api/own",
    ] {
        let (_, headers) = edger.get(uri, &[NULL]).await;
        assert_eq!(allowed(&headers), ["https://own.example"], "{uri}");
        assert!(!varies_on(&headers, "origin"), "{uri}");
    }
}

#[tokio::test]
async fn the_console_and_the_control_plane_never_get_the_permission() {
    let edger = fixture();
    let key = ("authorization", "Bearer test-root");
    let invoke_key = ("x-edger-control-authorization", "Bearer test-root");
    for uri in [
        "/cpanel/",
        "/cpanel/app.js",
        "/cpanel@1.0.0/app.js",
        "/cpanel/assets/app-AbCd1234.js",
        "/webide/",
        "/webide/app.js",
        "/api/admin/workers",
        "/api/admin/workers/site/invoke/app.js",
        "/metrics",
        "/metrics/stats",
        "/health",
        "/ready",
    ] {
        let (status, headers) = edger.get(uri, &[NULL, key, invoke_key]).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_untouched(&headers, uri);
    }
    for uri in ["/", "/api/admin/workers", "/missing/app.js"] {
        let (status, headers) = edger.get(uri, &[NULL]).await;
        assert_ne!(status, StatusCode::OK, "{uri}");
        assert_untouched(&headers, uri);
    }
}

#[tokio::test]
async fn only_a_successful_read_gets_the_permission() {
    let edger = fixture();
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
        for uri in ["/site/app.js", "/hono-app/assets/app-AbCd1234.js"] {
            let (_, headers) = edger.send(method.clone(), uri, &[NULL]).await;
            assert_untouched(&headers, &format!("{method} {uri}"));
        }
    }
    for uri in ["/hono-app/assets/missing.js", "/wasm-app/.hidden"] {
        let (status, headers) = edger.get(uri, &[NULL]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_untouched(&headers, uri);
    }
    let (status, headers) = edger.get("/wasm-app/%61pi/data.js", &[NULL]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_untouched(&headers, "a hidden API path");
}
