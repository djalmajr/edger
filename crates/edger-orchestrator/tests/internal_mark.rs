//! EDG-161: the mark of an internal request, as an app receives it. An app may
//! trust it, so it comes only from root, and as a single `true`.

use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::Router;
use edger_core::{Isolate, IsolationError, SerializedRequest, SerializedResponse, WorkerConfig};
use edger_orchestrator::{
    build_pipeline, load_manifests_at_boot, ControlAuth, OrchestratorState, ReservedHosts,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use tower::ServiceExt;

const MARK: &str = "x-edger-internal";
const ROOT: &str = "Bearer the-root-key";

type Headers = Vec<(String, String)>;

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<Headers>>>);

struct Guest(Seen);

impl Guest {
    fn answer(&self, req: SerializedRequest) -> Result<SerializedResponse, IsolationError> {
        self.0 .0.lock().unwrap().push(req.headers);
        Ok(SerializedResponse {
            status: 200,
            headers: Vec::new(),
            body: None,
        })
    }
}

#[async_trait]
impl Isolate for Guest {
    async fn execute_fetch(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.answer(req)
    }

    async fn execute_routes(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.answer(req)
    }

    async fn serve_static_spa(
        &mut self,
        _path: &str,
        _base_href: Option<&str>,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        Err(IsolationError::new("UNEXPECTED_SPA", "not a static app"))
    }

    async fn execute_wasm(
        &mut self,
        req: SerializedRequest,
        _config: &WorkerConfig,
    ) -> Result<SerializedResponse, IsolationError> {
        self.answer(req)
    }
}

impl IsolateFactory for Seen {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        Box::new(Guest(self.clone()))
    }
}

struct Fixture {
    app: Router,
    seen: Seen,
    _root: tempfile::TempDir,
}

/// `named` and `hosted` run as functions, and `module` as WASM.
fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let (apps, core) = (root.path().join("apps"), root.path().join("core"));
    fs::create_dir_all(&core).unwrap();
    for (name, more) in [
        ("named", "kind: fetch\nentrypoint: index.ts\n"),
        (
            "hosted",
            "kind: fetch\nentrypoint: index.ts\nhosts: [\"hosted.example\"]\n",
        ),
        ("module", "kind: wasm\nentrypoint: index.wasm\n"),
    ] {
        let dir = apps.join(name);
        fs::create_dir_all(&dir).unwrap();
        let manifest = format!("name: {name}\nversion: \"1.0.0\"\n{more}");
        fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        fs::write(dir.join("index.ts"), "export default () => {};").unwrap();
        fs::write(dir.join("index.wasm"), "module").unwrap();
    }
    let index = load_manifests_at_boot(&[core], None, &[apps], ReservedHosts::default()).unwrap();
    let seen = Seen::default();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(seen.clone()));
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    let app = build_pipeline(OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key("the-root-key"),
    });
    Fixture {
        app,
        seen,
        _root: root,
    }
}

impl Fixture {
    /// The headers that the app got.
    async fn visit(&self, uri: &str, host: &str, marks: &[&[u8]], auth: Option<&str>) -> Headers {
        let mut request = Request::builder().uri(uri).header("host", host);
        for mark in marks {
            request = request.header(MARK, HeaderValue::from_bytes(mark).unwrap());
        }
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        let request = request.body(Body::empty()).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri} {marks:?}");
        self.seen.0.lock().unwrap().pop().unwrap()
    }
}

fn values<'a>(headers: &'a Headers, name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect()
}

const VISITS: [(&str, &str); 3] = [
    ("/named/", "any.example"),
    ("/", "hosted.example"),
    ("/module/", "any.example"),
];

#[tokio::test]
async fn an_app_never_gets_the_mark_from_a_visitor() {
    let fixture = fixture();
    let marks: [&[&[u8]]; 13] = [
        &[b"true"],
        &[b"TRUE"],
        &[b"True"],
        &[b""],
        &[b" true "],
        &[b"true,true"],
        &[b"1"],
        &[b"false"],
        &[b"\xff\xfe"],
        &[b"true", b"true"],
        &[b"false", b"true"],
        &[b"true", b"false"],
        &[b"", b"\xff", b"true"],
    ];
    for (uri, host) in VISITS {
        for mark in marks {
            for auth in [None, Some("Bearer of-the-app")] {
                let headers = fixture.visit(uri, host, mark, auth).await;
                assert_eq!(values(&headers, MARK), [""; 0], "{uri} {mark:?} {auth:?}");
                // What is of the app is still for the app.
                let kept: Vec<_> = auth.into_iter().collect();
                assert_eq!(values(&headers, "authorization"), kept);
            }
        }
    }
}

#[tokio::test]
async fn root_gives_the_app_a_single_mark() {
    let fixture = fixture();
    let marks: [(&[&[u8]], bool); 8] = [
        (&[b"true"], true),
        (&[b"TRUE"], true),
        (&[b"true", b"true"], true),
        (&[b"true", b"false"], true),
        (&[b"false"], false),
        (&[b""], false),
        (&[b"\xff"], false),
        (&[], false),
    ];
    for (uri, host) in VISITS {
        for (mark, internal) in marks {
            let headers = fixture.visit(uri, host, mark, Some(ROOT)).await;
            let expected: &[&str] = if internal { &["true"] } else { &[] };
            assert_eq!(values(&headers, MARK), expected, "{uri} {mark:?}");
            // An internal request does not take the root key to the app.
            let left = values(&headers, "authorization").is_empty();
            assert_eq!(left, internal, "{uri} {mark:?}");
        }
    }
}
