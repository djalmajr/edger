//! Egress guard end-to-end tests (EDG-38, S2a).
//!
//! A real TLS upstream on `127.0.0.1` (a test CA and server certificate generated at runtime),
//! a Unix-socket guard service, and a REAL `hyper` HTTP/1.1 client on the
//! worker side (so a cut body is observed the way an app's HTTP client
//! observes it: a body error, never a raw-socket guess). Only the hostile
//! framing cases and a head-only 413 use raw bytes.
//!
//! The timeout tests run on the real clock (loopback I/O makes a paused
//! clock jump past the budgets under test); budgets are small and the
//! synchronization points are signals from the test upstream, not polling
//! loops.
//!
//! Covers: the ok path (Content-Length / chunked / close-delimited bodies,
//! metrics, events), progressive SSE, the policy refusals (literal IPs in
//! every notation, a private/loopback IP, port), the bad-target refusals,
//! DNS rebinding (every resolved IP classified, dial the first accepted IP,
//! never re-resolve), SNI, redirects (relative Location, 307 body replay,
//! 303/301 POST-to-GET, the redirect cap, a refused hop, credentials dropped
//! on a cross-origin hop), the timeouts (headers, idle, total, connect over
//! a silent TLS peer), the response size cap (the Content-Length pre-head
//! refusal and the streaming cut), the upstream dropping mid-body, the
//! concurrency limit (immediate 429, no queue), the 8 MiB request cap,
//! dropping the `serve` future cutting in-flight calls, and the
//! no-header-leak guarantee in events and logs.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use edger_core::config::EgressSettings;
use edger_core::egress::EgressCidr;
use edger_isolation::wasm::{WasmHttpError, WasmHttpRequest, WasmHttpResponse, WasmHttpTransport};
use edger_orchestrator::observability::{
    OperationalEvent, OperationalEventQuery, OperationalStore,
};
use edger_orchestrator::{
    egress_metrics_prometheus, EgressGuard, EgressGuardConfig, EgressResolver, EgressWasmBridge,
    EgressWorkerContext, EGRESS_GUARD_HOST,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::Request;
use hyper_util::rt::TokioIo;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConfig};
use rustls::sign::CertifiedKey;
use rustls::RootCertStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing_subscriber::fmt::MakeWriter;

/// The test PKI, generated once per test process (no key material is
/// committed): a CA (CN=edger-egress-test) that the guard trusts as its only
/// root, and a server certificate it signs (CA:FALSE, digitalSignature,
/// serverAuth; SANs: IP 127.0.0.1, DNS rebind.test / a.local / b.local).
struct TestPki {
    ca_der: Vec<u8>,
    server_der: Vec<u8>,
    server_key_der: Vec<u8>,
}

fn test_pki() -> &'static TestPki {
    static PKI: OnceLock<TestPki> = OnceLock::new();
    PKI.get_or_init(|| {
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "edger-egress-test");
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);

        let mut server_params = CertificateParams::new(vec![
            "rebind.test".to_string(),
            "a.local".to_string(),
            "b.local".to_string(),
        ])
        .unwrap();
        server_params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::from([127, 0, 0, 1])));
        server_params.is_ca = IsCa::ExplicitNoCa;
        server_params
            .distinguished_name
            .push(DnType::CommonName, "edger-egress-test-server");
        server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server_key = KeyPair::generate().unwrap();
        let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();

        TestPki {
            ca_der: ca_cert.der().to_vec(),
            server_der: server_cert.der().to_vec(),
            server_key_der: server_key.serialize_der(),
        }
    })
}

/// The longest any single wait in these tests may take; a hit means the
/// scenario hung, not that it was slow.
const STEP: Duration = Duration::from_secs(10);

async fn within<T>(what: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP, fut)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

// ---------------------------------------------------------------------------
// The TLS upstream test server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Hit {
    method: String,
    target: String,
    host_header: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Hit {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
struct Upstream {
    addr: SocketAddr,
    hits: Arc<Mutex<Vec<Hit>>>,
    snis: Arc<Mutex<Vec<Option<String>>>>,
    /// TCP connections accepted (before any TLS): a refusal that must not
    /// dial leaves this untouched.
    accepts: Arc<AtomicUsize>,
    /// `/hold` tells the test the call is inside the upstream (the guard has
    /// the concurrency slot) and waits for `hold_release`.
    hold_started: Arc<Notify>,
    hold_release: Arc<Notify>,
    /// `/sse` sends its second event only after this is signalled.
    sse_release: Arc<Notify>,
    /// What `/steps` answers, one step at a time, as the test sends them.
    steps: tokio::sync::mpsc::UnboundedSender<Step>,
    steps_taken: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Step>>>,
}

/// One step of a `/steps` answer.
enum Step {
    /// Raw bytes of the response, head included.
    Send(Vec<u8>),
    /// The clean end of the connection.
    Close,
    /// The connection dies (no TLS close_notify).
    Die,
    /// Say nothing, and tell when the guard closes the connection.
    AwaitClose(tokio::sync::oneshot::Sender<()>),
}

impl Upstream {
    fn hits_to(&self, path: &str) -> Vec<Hit> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.target.split('?').next() == Some(path))
            .cloned()
            .collect()
    }
}

fn head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

/// Records the SNI the guard sends (the server cert resolver sees the
/// client hello before the handshake completes).
#[derive(Debug)]
struct SniRecorder {
    key: Arc<CertifiedKey>,
    snis: Arc<Mutex<Vec<Option<String>>>>,
}

impl ResolvesServerCert for SniRecorder {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.snis
            .lock()
            .unwrap()
            .push(client_hello.server_name().map(str::to_string));
        Some(self.key.clone())
    }
}

async fn spawn_upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pki = test_pki();
    let key = PrivateKeyDer::try_from(pki.server_key_der.clone()).unwrap();
    // Name the ring provider directly (no process-default install): with the
    // `otel` feature the graph also carries aws-lc-rs and rustls cannot pick
    // one on its own.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certified_key = CertifiedKey::from_der(
        vec![CertificateDer::from(pki.server_der.clone())],
        key,
        &provider,
    )
    .unwrap();
    let snis: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = SniRecorder {
        key: Arc::new(certified_key),
        snis: snis.clone(),
    };
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(recorder));
    let acceptor = Arc::new(TlsAcceptor::from(Arc::new(server_config)));
    let (steps, steps_taken) = tokio::sync::mpsc::unbounded_channel();
    let upstream = Upstream {
        addr,
        hits: Arc::new(Mutex::new(Vec::new())),
        snis,
        accepts: Arc::new(AtomicUsize::new(0)),
        hold_started: Arc::new(Notify::new()),
        hold_release: Arc::new(Notify::new()),
        steps,
        steps_taken: Arc::new(tokio::sync::Mutex::new(steps_taken)),
        sse_release: Arc::new(Notify::new()),
    };
    let shared = upstream.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            shared.accepts.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let shared = shared.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                serve_upstream_conn(&mut tls, &shared).await;
            });
        }
    });
    upstream
}

type ServerTls = tokio_rustls::server::TlsStream<TcpStream>;

async fn serve_upstream_conn(tls: &mut ServerTls, upstream: &Upstream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(end) = head_end(&buf) {
            break end;
        }
        match tls.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let mut scratch = [httparse::EMPTY_HEADER; 128];
    let mut req = httparse::Request::new(&mut scratch);
    let offset = match req.parse(&buf[..end]) {
        Ok(httparse::Status::Complete(offset)) => offset,
        _ => return,
    };
    let host_header = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("host"))
        .map(|h| String::from_utf8_lossy(h.value).into_owned());
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_string(),
                String::from_utf8_lossy(h.value).into_owned(),
            )
        })
        .collect();
    let method = req.method.unwrap_or("?").to_string();
    let target = req.path.unwrap_or("/").to_string();
    let content_length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf.split_off(offset);
    while body.len() < content_length {
        match tls.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(content_length);
    upstream.hits.lock().unwrap().push(Hit {
        method,
        target: target.clone(),
        host_header,
        headers,
        body: body.clone(),
    });
    // The path decides the route; the query string is never part of it.
    let path = target.split('?').next().unwrap_or("/").to_string();
    let graceful = respond_upstream(tls, &path, &body, upstream).await;
    if graceful {
        // A close_notify: rustls reports a bare TCP close as an error to a
        // reader waiting for an EOF-delimited body.
        let _ = tls.shutdown().await;
    }
}

/// Returns `false` when the connection must be dropped abruptly (no TLS
/// close_notify), `true` for a clean close.
async fn respond_upstream(
    tls: &mut ServerTls,
    path: &str,
    body: &[u8],
    upstream: &Upstream,
) -> bool {
    let port = upstream.addr.port();
    match path {
        // A response far bigger than the socket buffers: a worker that reads
        // only the head leaves the guard blocked writing it.
        "/flood" => {
            let _ = tls
                .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n")
                .await;
            let chunk = vec![b'z'; 16384];
            for _ in 0..1024 {
                if tls.write_all(&chunk).await.is_err() {
                    return false;
                }
                let _ = tls.flush().await;
            }
        }
        // Redirects whose Location is invalid in a different way each: user
        // info, a port outside `ports`, an IPv6 loopback.
        "/to-userinfo" => {
            let location = format!("https://user:pass@127.0.0.1:{port}/ok");
            write_cl_response(tls, 302, &[("location", &location)], b"").await;
        }
        "/to-blocked-port" => {
            write_cl_response(tls, 302, &[("location", "https://127.0.0.1:0/ok")], b"").await;
        }
        "/to-v6-loopback" => {
            write_cl_response(tls, 302, &[("location", "https://[::1]/ok")], b"").await;
        }
        "/ok" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], b"hello-egress").await;
        }
        "/status500" => {
            write_cl_response(tls, 500, &[], b"upstream-500").await;
        }
        // A 200 with an EMPTY body (Content-Length 0): the only body a
        // zero cap admits.
        "/empty" => {
            write_cl_response(tls, 200, &[], b"").await;
        }
        // A 200 with an EMPTY body and an obs-text `x-obs` value (a 0x80
        // byte): valid HTTP, not UTF-8. The socket path forwards the raw
        // value; the WASM bridge's to_str conversion is where it fails.
        "/obs-empty" => {
            let head = b"HTTP/1.1 200 OK\r\nx-obs: fixture-header-canary-\x80\r\n";
            if tls.write_all(head).await.is_err() {
                return false;
            }
            let _ = tls
                .write_all(b"content-length: 0\r\nconnection: close\r\n\r\n")
                .await;
        }
        // A destination that forges the guard's protocol headers (one in
        // mixed case) plus a plain app header: the guard must strip the
        // first two and keep the third.
        "/forged" => {
            write_cl_response(
                tls,
                200,
                &[
                    ("x-edger-egress-error", "EGRESS_HOST_BLOCKED"),
                    ("X-Edger-Egress-Foo", "1"),
                    ("x-other", "1"),
                ],
                b"upstream-body",
            )
            .await;
        }
        "/echo" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], body).await;
        }
        "/eof" => {
            write_eof_response(tls, 200, &[], b"eof-body").await;
        }
        "/chunked" => {
            write_chunked_response(tls, 200, &[], &[b"chunked-", b"body"]).await;
        }
        "/sse" => {
            let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            if tls.write_all(head).await.is_err() {
                return false;
            }
            write_chunk(tls, b"data: one\n\n").await;
            upstream.sse_release.notified().await;
            write_chunk(tls, b"data: two\n\n").await;
            let _ = tls.write_all(b"0\r\n\r\n").await;
        }
        "/r302" => {
            write_cl_response(tls, 302, &[("location", "/r302-target")], b"").await;
        }
        "/r302-target" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], b"final").await;
        }
        "/r307" => {
            write_cl_response(tls, 307, &[("location", "/r307-target")], b"").await;
        }
        // 307: the method and the body must be replayed unchanged.
        "/r307-target" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], body).await;
        }
        "/r303" => {
            write_cl_response(tls, 303, &[("location", "/r303-target")], b"").await;
        }
        "/r303-target" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], b"done303").await;
        }
        "/r301" => {
            write_cl_response(tls, 301, &[("location", "/r301-target")], b"").await;
        }
        "/r301-target" => {
            write_cl_response(tls, 200, &[("content-type", "text/plain")], b"done301").await;
        }
        "/loop" => {
            write_cl_response(tls, 302, &[("location", "/loop")], b"").await;
        }
        // A redirect to a loopback IP the test did NOT release (only
        // 127.0.0.1 is allowed): refused at the hop.
        "/to-blocked-ip" => {
            write_cl_response(tls, 302, &[("location", "https://127.0.0.2/")], b"").await;
        }
        // A redirect to a name the resolver maps to a private IP.
        "/to-internal-name" => {
            let location = format!("https://internal.test:{port}/x");
            write_cl_response(tls, 302, &[("location", &location)], b"").await;
        }
        // A cross-origin redirect to another allowed name.
        "/to-b" => {
            let location = format!("https://b.local:{port}/ok");
            write_cl_response(tls, 302, &[("location", &location)], b"").await;
        }
        // A redirect into the forged-headers answer (the FINAL response
        // must be stripped as well).
        "/to-forged" => {
            write_cl_response(tls, 302, &[("location", "/forged")], b"").await;
        }
        "/slow-head" => {
            // Never answers before the headers budget of the test.
            tokio::time::sleep(Duration::from_secs(60)).await;
            write_cl_response(tls, 200, &[], b"late").await;
        }
        "/stall" => {
            // Head + one body piece, then a long silence (the idle cut).
            if tls
                .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\npart1")
                .await
                .is_err()
            {
                return false;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
            let _ = tls.write_all(b"part2").await;
        }
        "/cl-stall" => {
            // A Content-Length body that stops short and goes silent.
            if tls
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\npart1",
                )
                .await
                .is_err()
            {
                return false;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
            let _ = tls.write_all(b"part2").await;
        }
        "/drop" => {
            // A chunked body whose connection dies mid-stream: no
            // terminating chunk, no TLS close_notify.
            let head =
                b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            if tls.write_all(head).await.is_err() {
                return false;
            }
            write_chunk(tls, b"abc").await;
            let _ = tls.flush().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            return false;
        }
        "/steady" => {
            // A body that trickles (2 KiB every 50 ms): the idle budget never
            // trips, the total one does.
            let head = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
            let _ = tls.write_all(&head).await;
            let chunk = vec![b'x'; 2048];
            for _ in 0..512 {
                if tls.write_all(&chunk).await.is_err() {
                    return false;
                }
                let _ = tls.flush().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        "/streambig" => {
            // A big close-delimited body (300 KiB) with no Content-Length.
            let head = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
            let _ = tls.write_all(&head).await;
            let chunk = vec![b'y'; 1024];
            for _ in 0..300 {
                if tls.write_all(&chunk).await.is_err() {
                    return false;
                }
            }
            let _ = tls.flush().await;
        }
        "/big" => {
            // A Content-Length far over the cap (the pre-head refusal).
            let body = vec![b'z'; 2_000_000];
            write_cl_response(tls, 200, &[], &body).await;
        }
        "/hold" => {
            // Head now; the body only after the test releases it (the 429
            // test keeps the slot busy exactly as long as it needs).
            if tls
                .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n")
                .await
                .is_err()
            {
                return false;
            }
            let _ = tls.flush().await;
            upstream.hold_started.notify_one();
            upstream.hold_release.notified().await;
            let _ = tls.write_all(b"Z").await;
        }
        "/steps" => {
            let mut steps = upstream.steps_taken.lock().await;
            loop {
                match steps.recv().await {
                    Some(Step::Send(bytes)) => {
                        if tls.write_all(&bytes).await.is_err() || tls.flush().await.is_err() {
                            return false;
                        }
                    }
                    Some(Step::Close) => return true,
                    Some(Step::AwaitClose(closed)) => {
                        while matches!(tls.read(&mut [0u8; 64]).await, Ok(read) if read > 0) {}
                        let _ = closed.send(());
                        return false;
                    }
                    Some(Step::Die) | None => return false,
                }
            }
        }
        _ => {
            write_cl_response(tls, 404, &[], b"nope").await;
        }
    }
    true
}

async fn write_cl_response(
    tls: &mut ServerTls,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut out = Vec::new();
    out.extend_from_slice(format!("HTTP/1.1 {status}\r\n").as_bytes());
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(format!("content-length: {}\r\n", body.len()).as_bytes());
    out.extend_from_slice(b"connection: close\r\n\r\n");
    out.extend_from_slice(body);
    let _ = tls.write_all(&out).await;
}

async fn write_eof_response(
    tls: &mut ServerTls,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut out = Vec::new();
    out.extend_from_slice(format!("HTTP/1.1 {status}\r\n").as_bytes());
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"connection: close\r\n\r\n");
    out.extend_from_slice(body);
    let _ = tls.write_all(&out).await;
}

async fn write_chunk(tls: &mut ServerTls, chunk: &[u8]) {
    let mut out = format!("{:x}\r\n", chunk.len()).into_bytes();
    out.extend_from_slice(chunk);
    out.extend_from_slice(b"\r\n");
    let _ = tls.write_all(&out).await;
    let _ = tls.flush().await;
}

async fn write_chunked_response(
    tls: &mut ServerTls,
    status: u16,
    headers: &[(&str, &str)],
    chunks: &[&[u8]],
) {
    let mut out = Vec::new();
    out.extend_from_slice(format!("HTTP/1.1 {status}\r\n").as_bytes());
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"transfer-encoding: chunked\r\nconnection: close\r\n\r\n");
    for chunk in chunks {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    let _ = tls.write_all(&out).await;
}

// ---------------------------------------------------------------------------
// The scripted resolver
// ---------------------------------------------------------------------------

/// Answers per host, by call index (the last answer repeats): lets a test say
/// "the first resolution is a released IP, the next ones an internal IP".
/// An unscripted host fails the resolution.
struct ScriptedResolver {
    script: HashMap<String, Vec<Vec<IpAddr>>>,
    calls: Mutex<Vec<String>>,
}

impl ScriptedResolver {
    fn new(script: &[(&str, Vec<Vec<&str>>)]) -> Arc<Self> {
        Arc::new(Self {
            script: script
                .iter()
                .map(|(host, answers)| {
                    (
                        host.to_string(),
                        answers
                            .iter()
                            .map(|ips| ips.iter().map(|ip| ip.parse().unwrap()).collect())
                            .collect(),
                    )
                })
                .collect(),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn none() -> Arc<Self> {
        Self::new(&[])
    }

    fn calls_for(&self, host: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|called| called.as_str() == host)
            .count()
    }
}

#[async_trait]
impl EgressResolver for ScriptedResolver {
    async fn resolve(&self, host: &str, _port: u16) -> io::Result<Vec<IpAddr>> {
        let index = self.calls_for(host);
        self.calls.lock().unwrap().push(host.to_string());
        match self.script.get(host) {
            Some(answers) if !answers.is_empty() => {
                Ok(answers[index.min(answers.len() - 1)].clone())
            }
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "no such host")),
        }
    }
}

// ---------------------------------------------------------------------------
// The guard harness (listener + store + ctx)
// ---------------------------------------------------------------------------

struct Harness {
    guard: EgressGuard,
    store: OperationalStore,
    sock_path: std::path::PathBuf,
    serve_task: JoinHandle<()>,
    _dir: tempfile::TempDir,
}

/// Spawn the guard on a temp Unix socket. `allow_localhost` releases ONLY
/// `127.0.0.1/32` (the test upstream); every other loopback IP, and every
/// private range, stays refused.
async fn spawn_guard(
    resolver: Arc<dyn EgressResolver>,
    allow_localhost: bool,
    settings: EgressSettings,
) -> Harness {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(test_pki().ca_der.clone()))
        .unwrap();
    let allow_cidrs = if allow_localhost {
        vec![EgressCidr::parse("127.0.0.1").unwrap()]
    } else {
        Vec::new()
    };
    let config = EgressGuardConfig {
        block_cidrs: Vec::new(),
        allow_cidrs,
        resolver,
        tls_roots: roots,
    };
    let store = OperationalStore::default();
    let guard = EgressGuard::new(config).with_event_store(store.clone());
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("egress.sock");
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let ctx = EgressWorkerContext {
        worker: "egress-test".into(),
        version: "1.0.0".into(),
        namespace: Some("ns".into()),
        process_id: "proc-1".into(),
    };
    let serve_guard = guard.clone();
    let serve_task = tokio::spawn(async move {
        serve_guard.serve(listener, ctx, settings).await;
    });
    Harness {
        guard,
        store,
        sock_path,
        serve_task,
        _dir: dir,
    }
}

fn settings(
    ports: &[u16],
    connect: u64,
    headers: u64,
    idle: u64,
    total: u64,
    max_bytes: u64,
    max_concurrent: u32,
) -> EgressSettings {
    EgressSettings {
        ports: ports.to_vec(),
        connect_timeout_ms: connect,
        headers_timeout_ms: headers,
        idle_timeout_ms: idle,
        total_timeout_ms: total,
        max_response_bytes: max_bytes,
        max_concurrent,
    }
}

/// The default budgets, with the upstream's ephemeral port allowed (the
/// test port is never 443). 8443 is deliberately NOT allowed.
fn default_settings(port: u16) -> EgressSettings {
    settings(
        &[443, port],
        5_000,
        10_000,
        300_000,
        300_000,
        10 * 1024 * 1024,
        8,
    )
}

fn url_of(upstream: &Upstream) -> String {
    format!("https://127.0.0.1:{}", upstream.addr.port())
}

// ---------------------------------------------------------------------------
// The worker side: a real hyper HTTP/1.1 client over the Unix socket
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Call {
    method: String,
    url: Option<String>,
    host: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

impl Call {
    fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: Some(url.into()),
            host: EGRESS_GUARD_HOST.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    fn post(url: impl Into<String>, body: &[u8]) -> Self {
        Self {
            method: "POST".into(),
            body: Some(body.to_vec()),
            ..Self::get(url)
        }
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    fn host(mut self, host: &str) -> Self {
        self.host = host.to_string();
        self
    }

    fn without_url(mut self) -> Self {
        self.url = None;
        self
    }
}

/// What the worker's HTTP client saw: the head, the body bytes that arrived,
/// and the body error when the body did not end cleanly.
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    error: Option<String>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn egress_code(&self) -> Option<&str> {
        self.header("x-edger-egress-error")
    }
}

/// Send one request over a fresh Unix connection and return the response
/// head with its still-open body.
async fn open(sock_path: &std::path::Path, call: Call) -> (u16, HeaderMap, Incoming) {
    let sock = within("the worker connect", UnixStream::connect(sock_path))
        .await
        .expect("worker connects to the guard socket");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(sock))
        .await
        .expect("worker-side handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut builder = Request::builder()
        .method(call.method.as_str())
        .uri("/")
        .header("host", call.host.as_str());
    if let Some(url) = &call.url {
        builder = builder.header("x-edger-egress-url", url.as_str());
    }
    for (name, value) in &call.headers {
        builder = builder.header(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    let body = Full::new(Bytes::from(call.body.clone().unwrap_or_default()));
    let request = builder.body(body).unwrap();
    let response = within("the response head", sender.send_request(request))
        .await
        .expect("the guard answered with a head");
    let (parts, incoming) = response.into_parts();
    (parts.status.as_u16(), parts.headers, incoming)
}

/// Read the body to its end: the bytes that arrived, and the error if the
/// body ended with one.
async fn read_body(mut incoming: Incoming) -> (Vec<u8>, Option<String>) {
    let mut body = Vec::new();
    loop {
        match within("a body frame", incoming.frame()).await {
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    body.extend_from_slice(&data);
                }
            }
            Some(Err(err)) => return (body, Some(err.to_string())),
            None => return (body, None),
        }
    }
}

async fn call_path(sock_path: &std::path::Path, call: Call) -> Reply {
    let (status, headers, incoming) = open(sock_path, call).await;
    let (body, error) = read_body(incoming).await;
    Reply {
        status,
        headers,
        body,
        error,
    }
}

async fn call(harness: &Harness, call: Call) -> Reply {
    call_path(&harness.sock_path, call).await
}

/// Raw bytes in, raw bytes out until the guard closes (a hostile-framing
/// request, or a head with a Content-Length it never fulfils).
async fn raw_exchange(harness: &Harness, bytes: &[u8]) -> (u16, Vec<u8>) {
    let mut sock = UnixStream::connect(&harness.sock_path).await.unwrap();
    sock.write_all(bytes).await.unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match within("the raw answer", sock.read(&mut tmp)).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
        // The answers under test carry a Content-Length: stop at the head
        // plus that many body bytes.
        if let Some(end) = head_end(&buf) {
            let mut scratch = [httparse::EMPTY_HEADER; 64];
            let mut parsed = httparse::Response::new(&mut scratch);
            if parsed.parse(&buf[..end]).is_ok() {
                let length = parsed
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                    .and_then(|h| {
                        std::str::from_utf8(h.value)
                            .ok()?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                if buf.len() >= end + length {
                    break;
                }
            }
        }
    }
    let end = head_end(&buf).expect("a response head");
    let mut scratch = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Response::new(&mut scratch);
    parsed.parse(&buf[..end]).expect("a parseable head");
    (parsed.code.expect("a status"), buf.split_off(end))
}

fn egress_events(store: &OperationalStore) -> Vec<OperationalEvent> {
    let query = OperationalEventQuery {
        kind: Some("worker.egress".into()),
        limit: Some(500),
        ..Default::default()
    };
    store.query(query).events
}

/// The newest event matching `pred` (the store answers newest first). The
/// events are recorded before the worker sees the end of the call, so a short
/// poll only absorbs the scheduling gap.
async fn wait_event(
    store: &OperationalStore,
    pred: impl Fn(&OperationalEvent) -> bool,
) -> OperationalEvent {
    for _ in 0..5_000 {
        let events = egress_events(store);
        if let Some(event) = events.iter().find(|event| pred(event)) {
            return event.clone();
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the worker.egress event never arrived");
}

// ---------------------------------------------------------------------------
// Log capture (the no-leak guarantee)
// ---------------------------------------------------------------------------

struct LogSink(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogSink {
    type Writer = std::io::BufWriter<LogSink>;

    fn make_writer(&'a self) -> Self::Writer {
        std::io::BufWriter::new(LogSink(self.0.clone()))
    }
}

fn log_sink() -> Arc<Mutex<Vec<u8>>> {
    static SINK: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    static ONCE: Once = Once::new();
    let sink = SINK
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(LogSink(sink.clone()))
            .try_init();
        // See `cron_jobs_admin.rs`: a line used during the installation is off.
        tracing::callsite::rebuild_interest_cache();
    });
    sink
}

// ---------------------------------------------------------------------------
// Tests: the ok path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ok_path_forwards_content_length_chunked_and_eof_bodies() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let url = url_of(&upstream);

    // Content-Length framing: the destination's length reaches the app.
    let resp = call(&harness, Call::get(format!("{url}/ok"))).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello-egress");
    assert_eq!(resp.error, None);
    assert_eq!(resp.header("content-type"), Some("text/plain"));
    assert_eq!(resp.header("content-length"), Some("12"));
    assert!(resp.header("transfer-encoding").is_none());
    // Hop-by-hop headers of the destination do not leak through.
    assert!(resp.header("keep-alive").is_none());

    // Close-delimited (no CL, no TE) upstream body: re-framed chunked.
    let resp = call(&harness, Call::get(format!("{url}/eof"))).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"eof-body");
    assert_eq!(resp.error, None);
    assert!(resp.header("content-length").is_none());
    assert_eq!(resp.header("transfer-encoding"), Some("chunked"));

    // Chunked upstream body, decoded and re-framed.
    let resp = call(&harness, Call::get(format!("{url}/chunked"))).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"chunked-body");
    assert_eq!(resp.error, None);
    assert!(resp.header("content-length").is_none());
    assert_eq!(resp.header("transfer-encoding"), Some("chunked"));

    // The event: ok, with the destination telemetry in the message.
    let event = wait_event(&harness.store, |e| {
        e.outcome.as_deref() == Some("ok")
            && e.message.as_deref().is_some_and(|m| m.contains("bytes=12"))
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("redirects=0"))
    })
    .await;
    assert_eq!(event.kind, "worker.egress");
    assert_eq!(event.status, Some(200));
    assert_eq!(event.code, None);
    assert_eq!(event.worker.as_deref(), Some("egress-test"));
    assert_eq!(event.version.as_deref(), Some("1.0.0"));
    assert_eq!(event.namespace.as_deref(), Some("ns"));
    assert_eq!(event.process_id.as_deref(), Some("proc-1"));
    let message = event.message.unwrap();
    assert!(message.contains("host=127.0.0.1"), "{message}");
    assert!(
        message.contains(&format!("port={}", upstream.addr.port())),
        "{message}"
    );
    assert!(message.contains("ip=127.0.0.1"), "{message}");

    // The metrics: one ok per call, the streamed bytes (12 + 8 + 12).
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    let worker = r#"worker="egress-test""#;
    assert!(
        rendered.contains(&format!(
            "edger_egress_requests_total{{{worker},outcome=\"ok\"}} 3"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!("edger_egress_response_bytes_total{{{worker}}} 32")),
        "{rendered}"
    );
}

#[tokio::test]
async fn sse_chunks_reach_the_app_before_the_upstream_finishes() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let url = url_of(&upstream);

    let (status, headers, mut incoming) =
        open(&harness.sock_path, Call::get(format!("{url}/sse"))).await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("content-type").unwrap(), "text/event-stream");

    // The upstream will not produce the second event until it is released,
    // so receiving the first one proves the guard streams progressively.
    let first = within("the first SSE chunk", incoming.frame())
        .await
        .expect("a frame")
        .expect("no error")
        .into_data()
        .expect("a data frame");
    assert_eq!(&first[..], b"data: one\n\n");
    // Control: the second event was still held back at that moment.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), incoming.frame())
            .await
            .is_err(),
        "the second event is not available before the upstream is released"
    );

    upstream.sse_release.notify_one();
    let second = within("the second SSE chunk", incoming.frame())
        .await
        .expect("a frame")
        .expect("no error")
        .into_data()
        .expect("a data frame");
    assert_eq!(&second[..], b"data: two\n\n");
    assert!(within("the end of the SSE body", incoming.frame())
        .await
        .is_none());

    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("ok")).await;
    assert!(event.message.unwrap().contains("bytes=22"));
}

// ---------------------------------------------------------------------------
// Tests: refusals
// ---------------------------------------------------------------------------

#[tokio::test]
async fn literal_ips_in_every_notation_are_refused_without_a_connection() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // A strict guard: nothing is released, 127.0.0.1 included. A short
    // connect budget turns a wrongly dialed target into a visible 504.
    let harness = spawn_guard(
        ScriptedResolver::none(),
        false,
        settings(
            &[443, port],
            300,
            10_000,
            300_000,
            300_000,
            10 * 1024 * 1024,
            8,
        ),
    )
    .await;
    // The notations that reach the test upstream's own IP carry its port, so
    // a wrongly dialed target WOULD connect (and `accepts` would move).
    let cases: [(String, &str); 6] = [
        (
            "https://169.254.169.254/latest/meta-data/".to_string(),
            "ip=169.254.169.254",
        ),
        ("https://10.0.0.1/".to_string(), "ip=10.0.0.1"),
        (
            format!("https://[::ffff:127.0.0.1]:{port}/ok"),
            "ip=::ffff:127.0.0.1",
        ),
        (format!("https://2130706433:{port}/ok"), "ip=127.0.0.1"),
        (format!("https://0177.0.0.1:{port}/ok"), "ip=127.0.0.1"),
        (format!("https://127.0.0.1:{port}/ok"), "ip=127.0.0.1"),
    ];
    for (index, (url, needle)) in cases.iter().enumerate() {
        let resp = call(&harness, Call::get(url.clone())).await;
        assert_eq!(resp.status, 403, "{url}");
        assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"), "{url}");
        assert!(
            resp.text().contains("EGRESS_HOST_BLOCKED"),
            "{url}: {}",
            resp.text()
        );
        assert_eq!(
            resp.header("content-type"),
            Some("application/json"),
            "{url}"
        );
        let event = wait_event(&harness.store, |_| {
            egress_events(&harness.store).len() == index + 1
        })
        .await;
        assert_eq!(event.code.as_deref(), Some("EGRESS_HOST_BLOCKED"), "{url}");
        assert_eq!(event.outcome.as_deref(), Some("blocked"), "{url}");
        assert_eq!(event.status, Some(403), "{url}");
        let message = event.message.unwrap();
        assert!(message.contains(needle), "{url}: {message}");
    }
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        0,
        "no refusal opened a connection to the test upstream"
    );
    assert!(upstream.hits.lock().unwrap().is_empty());
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered
            .contains(r#"edger_egress_requests_total{worker="egress-test",outcome="blocked"} 6"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn refusal_messages_name_the_class_and_never_echo_a_header() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        false,
        default_settings(upstream.addr.port()),
    )
    .await;
    let resp = call(
        &harness,
        Call::get("https://172.16.0.9/").header("Authorization", "Bearer sk-teste-segredo-123"),
    )
    .await;
    assert_eq!(resp.status, 403);
    assert!(
        resp.text().contains("resolved_ip_blocked:private"),
        "{}",
        resp.text()
    );
    assert!(!resp.text().contains("sk-teste-segredo-123"));
    let resp = call(
        &harness,
        Call::get(format!("https://127.0.0.1:{}/ok", upstream.addr.port())),
    )
    .await;
    assert!(
        resp.text().contains("resolved_ip_blocked:loopback"),
        "{}",
        resp.text()
    );
}

#[tokio::test]
async fn bad_targets_and_ports_are_refused_before_the_dial() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;

    // A non-https scheme.
    let resp = call(&harness, Call::get("http://127.0.0.1/")).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.egress_code(), Some("EGRESS_BAD_TARGET"));
    assert!(resp.text().contains("non_https_scheme"));

    // A URL that does not parse.
    let resp = call(&harness, Call::get("not a url at all")).await;
    assert_eq!(resp.status, 400);
    assert!(resp.text().contains("invalid_egress_url"));

    // Credentials in the destination URL (never forwarded, refused).
    let resp = call(&harness, Call::get("https://user:pass@127.0.0.1/")).await;
    assert_eq!(resp.status, 400);
    assert!(resp.text().contains("egress_url_credentials"));
    assert!(!resp.text().contains("user"));

    // A missing destination URL header.
    let resp = call(&harness, Call::get("https://127.0.0.1/").without_url()).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.egress_code(), Some("EGRESS_BAD_TARGET"));
    assert!(resp.text().contains("missing_egress_url"));

    // A Host header that is not the fake host.
    let resp = call(
        &harness,
        Call::get("https://127.0.0.1/").host("api.openai.com"),
    )
    .await;
    assert_eq!(resp.status, 400);
    assert!(resp.text().contains("bad_host_header"));

    // Port 8443 is not in `ports` (the IP itself would be released).
    let resp = call(&harness, Call::get("https://127.0.0.1:8443/")).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_PORT_BLOCKED"));
    assert!(resp.text().contains("EGRESS_PORT_BLOCKED"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_PORT_BLOCKED")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
    assert!(event.message.unwrap().contains("port=8443"));

    // The refused events carry the 400 status for the bad targets.
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_BAD_TARGET")
    })
    .await;
    assert_eq!(event.status, Some(400));

    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        0,
        "nothing was dialed"
    );
}

#[tokio::test]
async fn request_with_content_length_and_transfer_encoding_is_reframed_not_forwarded_raw() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    // hyper gives Transfer-Encoding precedence and drops the Content-Length
    // before the guard sees the request (unit test
    // `hyper_gives_transfer_encoding_precedence_over_content_length`); the
    // guard buffers the decoded body and re-frames it with its own length.
    let request = format!(
        "POST / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: https://127.0.0.1:{port}/echo\r\ncontent-length: 3\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
    );
    let (status, body) = raw_exchange(&harness, request.as_bytes()).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("hello") || body.is_empty());
    let hit = upstream
        .hits_to("/echo")
        .pop()
        .expect("the upstream was reached");
    assert_eq!(hit.body, b"hello");
    assert_eq!(hit.header("content-length"), Some("5"));
    assert!(hit.header("transfer-encoding").is_none());
}

// ---------------------------------------------------------------------------
// Tests: DNS rebinding and SNI
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dns_rebinding_dials_the_classified_ip_and_never_resolves_again() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();

    // The first resolution answers the released test IP, every later one an
    // internal IP. One request resolves exactly once and dials 127.0.0.1;
    // a re-resolution before the dial would see 10.0.0.5.
    let resolver =
        ScriptedResolver::new(&[("rebind.test.", vec![vec!["127.0.0.1"], vec!["10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let resp = call(
        &harness,
        Call::get(format!("https://rebind.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.body, b"hello-egress");
    assert_eq!(
        resolver.calls_for("rebind.test."),
        1,
        "resolved once, not re-resolved"
    );
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "dialed the classified IP"
    );
    // The SNI is the destination hostname, not the IP and not the
    // absolute (dotted) name the resolver received.
    let snis = upstream.snis.lock().unwrap().clone();
    assert_eq!(
        snis.last().expect("a connection").as_deref(),
        Some("rebind.test")
    );
    let hit = upstream.hits_to("/ok").pop().unwrap();
    // The Host header keeps the name without the resolver's dot too.
    assert_eq!(
        hit.host_header.as_deref(),
        Some(format!("rebind.test:{port}").as_str())
    );
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("ok")).await;
    let message = event.message.unwrap();
    assert!(message.contains("host=rebind.test"), "{message}");
    assert!(message.contains("ip=127.0.0.1"), "{message}");

    // The next request resolves again (the cache is not ours) and now gets
    // the internal IP: refused, and the test upstream sees nothing new.
    let resp = call(
        &harness,
        Call::get(format!("https://rebind.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(resolver.calls_for("rebind.test."), 2);
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 1);
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
    })
    .await;
    assert!(event.message.unwrap().contains("ip=10.0.0.5"));
}

#[tokio::test]
async fn every_resolved_ip_is_classified_not_just_the_first() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // [released, private]: the private one refuses the WHOLE request (an
    // attacker AAAA cannot hide behind an acceptable A). The first IP is the
    // test upstream, so a guard that only classified it would connect and
    // answer 200.
    let resolver = ScriptedResolver::new(&[("rebind.test.", vec![vec!["127.0.0.1", "10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let resp = call(
        &harness,
        Call::get(format!("https://rebind.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(resolver.calls_for("rebind.test."), 1);
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 0, "nothing dialed");
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
    let message = event.message.unwrap();
    assert!(message.contains("host=rebind.test"), "{message}");
    assert!(message.contains("ip=10.0.0.5"), "{message}");

    // Control: the same two-IP shape with both IPs released is accepted and
    // dials the FIRST one.
    let resolver = ScriptedResolver::new(&[("rebind.test.", vec![vec!["127.0.0.1", "127.0.0.1"]])]);
    let harness = spawn_guard(resolver, true, default_settings(port)).await;
    let resp = call(
        &harness,
        Call::get(format!("https://rebind.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 200);
}

#[tokio::test]
async fn dns_failures_are_a_dns_error() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // An empty answer.
    let resolver = ScriptedResolver::new(&[("rebind.test.", vec![vec![]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let resp = call(
        &harness,
        Call::get(format!("https://rebind.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 502);
    assert_eq!(resp.egress_code(), Some("EGRESS_DNS_ERROR"));
    assert_eq!(resolver.calls_for("rebind.test."), 1);
    // A resolver failure (an unscripted host).
    let resp = call(
        &harness,
        Call::get(format!("https://nowhere.test:{port}/ok")),
    )
    .await;
    assert_eq!(resp.status, 502);
    assert_eq!(resp.egress_code(), Some("EGRESS_DNS_ERROR"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_DNS_ERROR")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
}

// ---------------------------------------------------------------------------
// Tests: guard protocol headers in upstream answers (EDG-51) and absolute
// name resolution (EDG-57)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forged_guard_protocol_headers_do_not_reach_the_worker() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let url = url_of(&upstream);

    // The destination forges the guard's protocol headers (one of them in
    // mixed case): neither reaches the worker; the plain app header does.
    let resp = call(&harness, Call::get(format!("{url}/forged"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.body, b"upstream-body");
    assert!(
        resp.header("x-edger-egress-error").is_none(),
        "a forged guard refusal must not reach the worker: {:?}",
        resp.headers
    );
    assert!(
        resp.header("x-edger-egress-foo").is_none(),
        "the mixed-case forged header must be stripped too: {:?}",
        resp.headers
    );
    assert_eq!(resp.header("x-other"), Some("1"));

    // The same stripping on the FINAL answer after a redirect.
    let resp = call(&harness, Call::get(format!("{url}/to-forged"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert_eq!(resp.body, b"upstream-body");
    assert!(
        resp.header("x-edger-egress-error").is_none(),
        "the forged refusal must not survive the redirect: {:?}",
        resp.headers
    );
    assert!(resp.header("x-edger-egress-foo").is_none());
    assert_eq!(resp.header("x-other"), Some("1"));
    let event = wait_event(&harness.store, |e| {
        e.outcome.as_deref() == Some("ok")
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("redirects=1"))
    })
    .await;
    assert_eq!(event.status, Some(200));
}

#[tokio::test]
async fn a_guard_refusal_keeps_its_error_header() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // A strict guard: the literal IP is refused BEFORE any dial, so the
    // answer is the guard's own and must keep the error header.
    let harness = spawn_guard(ScriptedResolver::none(), false, default_settings(port)).await;
    let resp = call(&harness, Call::get(format!("https://127.0.0.1:{port}/ok"))).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(resp.header("content-type"), Some("application/json"));
}

#[tokio::test]
async fn names_are_resolved_as_absolute_not_search_domain_expanded() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // The scripts key ONLY the absolute names, with a blocked answer: the
    // refusal happens before any dial, so the proof is the name the
    // resolver received. A bare or search-domain-expanded name would be
    // unscripted ("no such host") and the call would 502 instead.
    let resolver = ScriptedResolver::new(&[
        ("a.local.", vec![vec!["10.0.0.5"]]),
        ("svc.ns.", vec![vec!["10.0.0.5"]]),
        ("kubernetes.", vec![vec!["10.0.0.5"]]),
    ]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    for name in ["a.local", "svc.ns", "kubernetes"] {
        let resp = call(&harness, Call::get(format!("https://{name}:{port}/ok"))).await;
        assert_eq!(resp.status, 403, "{name}: {}", resp.text());
        assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"), "{name}");
        // The event keeps the name WITHOUT the resolver's dot.
        let event = wait_event(&harness.store, |e| {
            e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
                && e.message
                    .as_deref()
                    .is_some_and(|m| m.contains(&format!("host={name} port=")))
        })
        .await;
        let message = event.message.unwrap();
        assert!(message.contains("ip=10.0.0.5"), "{name}: {message}");
    }
    // Every name (two-label, two-label and one-label) reached the resolver
    // with the trailing dot, and never bare.
    assert_eq!(resolver.calls_for("a.local."), 1);
    assert_eq!(resolver.calls_for("svc.ns."), 1);
    assert_eq!(resolver.calls_for("kubernetes."), 1);
    assert_eq!(resolver.calls_for("a.local"), 0);
    assert_eq!(resolver.calls_for("svc.ns"), 0);
    assert_eq!(resolver.calls_for("kubernetes"), 0);
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 0, "nothing dialed");
}

#[tokio::test]
async fn a_dotted_destination_is_resolved_with_one_dot_only() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // The answer is a blocked IP: the refusal happens BEFORE any dial or
    // TLS, so the proof is exactly the name the resolver received.
    let resolver = ScriptedResolver::new(&[("a.local.", vec![vec!["10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let resp = call(&harness, Call::get(format!("https://a.local.:{port}/ok"))).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(
        resolver.calls_for("a.local."),
        1,
        "the dotted destination is passed with its single dot"
    );
    assert_eq!(resolver.calls_for("a.local"), 0, "and not bare");
    assert_eq!(
        resolver.calls_for("a.local.."),
        0,
        "no second dot was added"
    );
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 0, "nothing dialed");
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
    })
    .await;
    let message = event.message.unwrap();
    // The event keeps the name as the destination spelled it, without an
    // added dot.
    assert!(message.contains("host=a.local."), "{message}");
    assert!(message.contains("ip=10.0.0.5"), "{message}");
}

// ---------------------------------------------------------------------------
// Tests: redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn redirects_follow_the_contract() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let url = url_of(&upstream);

    // 307: the method and the body are replayed unchanged; the app header is
    // kept on a same-origin hop.
    let secret = b"payload-abc-123";
    let resp = call(
        &harness,
        Call::post(format!("{url}/r307"), secret).header("Authorization", "Bearer sk-teste-307"),
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, secret, "307 replays the body");
    let event = wait_event(&harness.store, |e| {
        e.outcome.as_deref() == Some("ok")
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("redirects=1"))
    })
    .await;
    assert_eq!(event.status, Some(200));
    let hit = upstream
        .hits_to("/r307-target")
        .pop()
        .expect("the redirect target was hit");
    assert_eq!(hit.method, "POST");
    assert_eq!(hit.body, secret);
    assert_eq!(hit.header("authorization"), Some("Bearer sk-teste-307"));
    assert!(hit.header("x-edger-egress-url").is_none());
    // The Host header is the destination authority.
    assert_eq!(
        hit.host_header.as_deref(),
        Some(format!("127.0.0.1:{}", upstream.addr.port()).as_str())
    );

    // 303: a POST becomes a bodyless GET.
    let resp = call(&harness, Call::post(format!("{url}/r303"), b"gone")).await;
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"done303"[..]));
    let hit = upstream.hits_to("/r303-target").pop().unwrap();
    assert_eq!(hit.method, "GET");
    assert!(hit.body.is_empty(), "303 drops the body");

    // 301 from a POST: a bodyless GET too.
    let resp = call(&harness, Call::post(format!("{url}/r301"), b"gone")).await;
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"done301"[..]));
    let hit = upstream.hits_to("/r301-target").pop().unwrap();
    assert_eq!(hit.method, "GET");
    assert!(hit.body.is_empty());

    // 302 on a GET: the method is kept.
    let resp = call(&harness, Call::get(format!("{url}/r302"))).await;
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"final"[..]));
    assert_eq!(
        upstream.hits_to("/r302-target").pop().unwrap().method,
        "GET"
    );
}

#[tokio::test]
async fn more_than_five_redirects_are_refused() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let resp = call(&harness, Call::get(format!("{}/loop", url_of(&upstream)))).await;
    assert_eq!(resp.status, 502);
    assert_eq!(resp.egress_code(), Some("EGRESS_TOO_MANY_REDIRECTS"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_TOO_MANY_REDIRECTS")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert!(event.message.unwrap().contains("redirects=5"));
    // The initial request plus the 5 followed hops; the 6th redirect answer
    // is refused without a dial.
    assert_eq!(upstream.hits_to("/loop").len(), 6);
}

#[tokio::test]
async fn a_redirect_into_a_refused_destination_is_refused_at_the_hop() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let resolver = ScriptedResolver::new(&[("internal.test.", vec![vec!["10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let url = url_of(&upstream);

    // The Location is a loopback IP the test did not release (only
    // 127.0.0.1 is): refused at the hop, and nothing was dialed for it.
    let resp = call(&harness, Call::get(format!("{url}/to-blocked-ip"))).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("host=127.0.0.2"))
    })
    .await;
    assert!(event.message.unwrap().contains("redirects=1"));
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "only the first hop connected"
    );

    // The Location is a name that resolves to a private IP.
    let resp = call(&harness, Call::get(format!("{url}/to-internal-name"))).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.egress_code(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(resolver.calls_for("internal.test."), 1);
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("host=internal.test"))
    })
    .await;
    assert!(event.message.unwrap().contains("ip=10.0.0.5"));
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        2,
        "only the first hops connected"
    );
}

#[tokio::test]
async fn credentials_do_not_follow_a_cross_origin_redirect() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let resolver = ScriptedResolver::new(&[
        ("a.local.", vec![vec!["127.0.0.1"]]),
        ("b.local.", vec![vec!["127.0.0.1"]]),
    ]);
    let harness = spawn_guard(resolver, true, default_settings(port)).await;
    let resp = call(
        &harness,
        Call::get(format!("https://a.local:{port}/to-b"))
            .header("Authorization", "Bearer sk-cross-origin")
            .header("Cookie", "session=abc")
            .header("X-App", "kept"),
    )
    .await;
    assert_eq!(resp.status, 200);
    // The first hop had them...
    let first = upstream.hits_to("/to-b").pop().unwrap();
    assert_eq!(
        first.header("authorization"),
        Some("Bearer sk-cross-origin")
    );
    // ...the other origin did not, but the plain app header went along.
    let second = upstream.hits_to("/ok").pop().unwrap();
    assert_eq!(
        second.host_header.as_deref(),
        Some(format!("b.local:{port}").as_str())
    );
    assert!(second.header("authorization").is_none());
    assert!(second.header("cookie").is_none());
    assert_eq!(second.header("x-app"), Some("kept"));
}

// ---------------------------------------------------------------------------
// Tests: timeouts and cuts (the app sees a body ERROR)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn headers_timeout_answers_504_before_the_head() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            150,
            300_000,
            10_000,
            10 * 1024 * 1024,
            8,
        ),
    )
    .await;
    let resp = call(
        &harness,
        Call::get(format!("{}/slow-head", url_of(&upstream))),
    )
    .await;
    assert_eq!(resp.status, 504);
    assert_eq!(resp.egress_code(), Some("EGRESS_TIMEOUT"));
    assert_eq!(
        resp.error, None,
        "a pre-head refusal is a complete response"
    );
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_TIMEOUT")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("timeout"));
    assert_eq!(event.status, Some(504));
}

#[tokio::test]
async fn connect_timeout_covers_the_tls_handshake() {
    // A TCP peer that accepts but never speaks TLS: the connect budget
    // (TCP + TLS) expires. The peer keeps draining until the guard closes,
    // so the handshake can only end by the deadline.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = silent.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut stream = tcp;
                let mut buf = [0u8; 256];
                while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, silent_addr.port()],
            200,
            10_000,
            300_000,
            10_000,
            10 * 1024 * 1024,
            8,
        ),
    )
    .await;
    let resp = call(
        &harness,
        Call::get(format!("https://127.0.0.1:{}/", silent_addr.port())),
    )
    .await;
    assert_eq!(resp.status, 504);
    assert_eq!(resp.egress_code(), Some("EGRESS_TIMEOUT"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_TIMEOUT")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("timeout"));
}

#[tokio::test]
async fn idle_timeout_ends_the_body_with_an_error() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            10_000,
            150,
            10_000,
            10 * 1024 * 1024,
            8,
        ),
    )
    .await;
    let url = url_of(&upstream);
    // The head (200) and the first piece arrive; the silence after them trips
    // the idle budget and the body the app is reading fails.
    let resp = call(&harness, Call::get(format!("{url}/stall"))).await;
    assert_eq!(resp.status, 200, "the head went out before the cut");
    assert_eq!(resp.body, b"part1", "the piece before the silence survived");
    assert!(
        resp.error.is_some(),
        "the cut is a read error, not a clean end"
    );
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("timeout")).await;
    let message = event.message.unwrap();
    assert!(message.contains("reason=idle_timeout"), "{message}");
    assert!(message.contains("bytes=5"), "{message}");
    assert_eq!(event.status, Some(200));
    assert_eq!(event.code, None);

    // The same cut on a Content-Length body: fewer bytes than declared is an
    // error for the app too.
    let resp = call(&harness, Call::get(format!("{url}/cl-stall"))).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-length"), Some("100"));
    assert_eq!(resp.body, b"part1");
    assert!(
        resp.error.is_some(),
        "a short Content-Length body is an error"
    );
}

#[tokio::test]
async fn total_timeout_ends_a_trickling_body_with_an_error() {
    let upstream = spawn_upstream().await;
    // The trickle (2 KiB / 50 ms) never trips the idle budget (1 s); the
    // total budget (300 ms) does.
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            10_000,
            1_000,
            300,
            10 * 1024 * 1024,
            8,
        ),
    )
    .await;
    let resp = call(&harness, Call::get(format!("{}/steady", url_of(&upstream)))).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.len() >= 2048, "trickled pieces before the cut");
    assert!(resp.error.is_some(), "the cut is a read error");
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("timeout")).await;
    assert!(event.message.unwrap().contains("reason=total_timeout"));
    assert_eq!(event.status, Some(200));
}

#[tokio::test]
async fn the_destination_dropping_mid_body_is_an_error_for_the_app() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let resp = call(&harness, Call::get(format!("{}/drop", url_of(&upstream)))).await;
    assert_eq!(resp.status, 200);
    assert!(
        resp.error.is_some(),
        "an incomplete chunked body is an error"
    );
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("error")).await;
    assert!(event
        .message
        .unwrap()
        .contains("reason=upstream_stream_error"));
}

#[tokio::test]
async fn response_size_cap_refuses_big_content_length_and_cuts_streaming() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            10_000,
            300_000,
            300_000,
            100_000,
            8,
        ),
    )
    .await;
    let url = url_of(&upstream);

    // A Content-Length over the cap: refused BEFORE the head goes out.
    let resp = call(&harness, Call::get(format!("{url}/big"))).await;
    assert_eq!(resp.status, 502);
    assert_eq!(resp.egress_code(), Some("EGRESS_RESPONSE_TOO_LARGE"));
    assert_eq!(resp.error, None);
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_RESPONSE_TOO_LARGE")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));

    // A streaming body over the cap: the head goes out, the guard hands the
    // app exactly the bytes up to the cap, and the body ends with an error.
    let resp = call(&harness, Call::get(format!("{url}/streambig"))).await;
    assert_eq!(resp.status, 200);
    assert!(
        resp.error.is_some(),
        "the cut is a read error, never a silent truncation"
    );
    assert!(
        resp.body.len() <= 100_000,
        "the app never receives a byte past the cap, got {}",
        resp.body.len()
    );
    let event = wait_event(&harness.store, |e| {
        e.code.is_none()
            && e.message
                .as_deref()
                .is_some_and(|m| m.contains("response_size_limit"))
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert!(event.message.unwrap().contains("bytes=100000"));
}

// ---------------------------------------------------------------------------
// Tests: concurrency, request cap, shutdown
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrency_limit_answers_429_immediately_and_releases_after() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            10_000,
            300_000,
            300_000,
            10 * 1024 * 1024,
            1,
        ),
    )
    .await;
    let url = url_of(&upstream);

    // The first call holds the only slot until the test releases it; the
    // upstream signals once the call is inside, so the probe cannot race it.
    let hold = {
        let path = harness.sock_path.clone();
        let call_url = format!("{url}/hold");
        tokio::spawn(async move { call_path(&path, Call::get(call_url)).await })
    };
    within(
        "the hold to reach the upstream",
        upstream.hold_started.notified(),
    )
    .await;

    let started = std::time::Instant::now();
    let resp = call(&harness, Call::get(format!("{url}/ok"))).await;
    assert_eq!(resp.status, 429);
    assert_eq!(resp.egress_code(), Some("EGRESS_LIMIT"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "no queue: the refusal is immediate"
    );
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("limit")).await;
    assert_eq!(event.code.as_deref(), Some("EGRESS_LIMIT"));
    assert_eq!(event.status, Some(429));
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="limit"} 1"#)
    );
    assert_eq!(
        upstream.hits_to("/ok").len(),
        0,
        "the refused call never reached the upstream"
    );

    // Release the hold: it completes, and its slot comes back.
    upstream.hold_release.notify_one();
    let hold_resp = within("the hold to finish", hold).await.unwrap();
    assert_eq!(hold_resp.status, 200);
    assert_eq!(hold_resp.body, b"Z");
    assert_eq!(hold_resp.error, None);
    let resp = call(&harness, Call::get(format!("{url}/ok"))).await;
    assert_eq!(resp.status, 200, "the slot was released");
}

#[tokio::test]
async fn oversized_request_body_is_refused_with_413() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;

    // A declared 9 MiB body (over the 8 MiB cap); nothing is written after
    // the head, so the refusal must come before the body is read.
    let head = format!(
        "POST / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: https://127.0.0.1:{port}/echo\r\ncontent-length: 9437184\r\n\r\n"
    );
    let (status, body) = raw_exchange(&harness, head.as_bytes()).await;
    assert_eq!(status, 413);
    assert!(String::from_utf8_lossy(&body).contains("EGRESS_REQUEST_TOO_LARGE"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_REQUEST_TOO_LARGE")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 0);

    // A body at the cap is accepted and forwarded whole (the cap is not a
    // block), and a small one too.
    let resp = call(
        &harness,
        Call::post(format!("{}/echo", url_of(&upstream)), b"tiny"),
    )
    .await;
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"tiny"[..]));
}

#[tokio::test]
async fn chunked_request_body_over_the_cap_is_refused_with_413() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    // No Content-Length to refuse up front: the 8 MiB cap is enforced while
    // the chunked body is being read.
    let sock = UnixStream::connect(&harness.sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(sock);
    let head = format!(
        "POST / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: https://127.0.0.1:{port}/echo\r\ntransfer-encoding: chunked\r\n\r\n"
    );
    let feeder = tokio::spawn(async move {
        let _ = writer.write_all(head.as_bytes()).await;
        let piece = vec![b'a'; 1024 * 1024];
        for _ in 0..10 {
            // The guard stops reading and closes after the 413: later
            // writes are allowed to fail.
            if writer.write_all(b"100000\r\n").await.is_err()
                || writer.write_all(&piece).await.is_err()
                || writer.write_all(b"\r\n").await.is_err()
            {
                break;
            }
        }
        let _ = writer.write_all(b"0\r\n\r\n").await;
        writer
    });
    let mut answer = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match within("the 413 answer", reader.read(&mut tmp)).await {
            Ok(0) | Err(_) => break,
            Ok(n) => answer.extend_from_slice(&tmp[..n]),
        }
        if answer.windows(4).any(|w| w == b"\r\n\r\n")
            && String::from_utf8_lossy(&answer).contains("EGRESS_REQUEST_TOO_LARGE")
        {
            break;
        }
    }
    let text = String::from_utf8_lossy(&answer).to_string();
    assert!(text.starts_with("HTTP/1.1 413"), "{text}");
    assert!(text.contains("EGRESS_REQUEST_TOO_LARGE"), "{text}");
    let _ = feeder.await;
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_REQUEST_TOO_LARGE")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        0,
        "the oversized body was never forwarded"
    );
}

#[tokio::test]
async fn head_requests_complete_and_report_ok() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let mut head = Call::get(format!("{}/ok", url_of(&upstream)));
    head.method = "HEAD".into();
    let resp = call(&harness, head).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.is_empty());
    assert_eq!(resp.error, None);
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("ok")).await;
    assert_eq!(event.status, Some(200));
    assert!(event.message.unwrap().contains("bytes=0"));
    assert_eq!(upstream.hits_to("/ok").pop().unwrap().method, "HEAD");
}

#[tokio::test]
async fn dropping_serve_cuts_the_calls_in_flight() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let (status, _, mut incoming) = open(
        &harness.sock_path,
        Call::get(format!("{}/stall", url_of(&upstream))),
    )
    .await;
    assert_eq!(status, 200);
    let first = within("the first piece", incoming.frame())
        .await
        .expect("a frame")
        .expect("no error")
        .into_data()
        .expect("data");
    assert_eq!(&first[..], b"part1");

    // The stop signal: abort the serve future.
    harness.serve_task.abort();
    let outcome = within("the cut after the abort", incoming.frame()).await;
    assert!(
        !matches!(outcome, Some(Ok(_))),
        "no more data after the stop; the body ends with an error or a closed stream"
    );
    assert!(
        outcome.is_some(),
        "the stop must be an error for the reader, not a clean end"
    );
    // The call was reported (the body was dropped before its end).
    let event = wait_event(&harness.store, |e| {
        e.message
            .as_deref()
            .is_some_and(|m| m.contains("worker_disconnected"))
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
}

// ---------------------------------------------------------------------------
// Tests: a worker that leaves before the end of the response (EDG-134)
//
// An app that finds the end inside the content (a gzip trailer) closes its
// connection without waiting for the end of the framing. The worker here is a
// raw socket, so the test decides what was read and when it closed.
// ---------------------------------------------------------------------------

const CHUNKED_HEAD: &str = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";

struct Leaving {
    upstream: Upstream,
    harness: Harness,
}

impl Leaving {
    /// One slot, so that a second call tells when the first one gave it back.
    async fn start(total_ms: u64) -> Self {
        let upstream = spawn_upstream().await;
        let harness = spawn_guard(
            ScriptedResolver::none(),
            true,
            settings(
                &[upstream.addr.port()],
                5_000,
                10_000,
                300_000,
                total_ms,
                10 * 1024 * 1024,
                1,
            ),
        )
        .await;
        Self { upstream, harness }
    }

    fn send(&self, bytes: impl AsRef<[u8]>) {
        self.step(Step::Send(bytes.as_ref().to_vec()));
    }

    fn step(&self, step: Step) {
        assert!(self.upstream.steps.send(step).is_ok());
    }

    /// Ask for `/steps` and read the answer until it holds `until`.
    async fn worker(&self, method: &str, until: &str) -> UnixStream {
        let mut sock = UnixStream::connect(&self.harness.sock_path).await.unwrap();
        let request = format!(
            "{method} / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: {}/steps\r\n\r\n",
            url_of(&self.upstream)
        );
        sock.write_all(request.as_bytes()).await.unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains(until) {
            let mut byte = [0u8];
            let read = within("the answer", sock.read(&mut byte)).await.unwrap();
            assert_eq!(read, 1, "{}", String::from_utf8_lossy(&seen));
            seen.push(byte[0]);
        }
        sock
    }

    /// Wait until the guard saw the worker leave: its slot is free again.
    async fn slot_is_back(&self) {
        let url = format!("{}/ok", url_of(&self.upstream));
        within("the slot", async {
            while call(&self.harness, Call::get(&url)).await.status == 429 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
    }

    /// The only event of the `/steps` call (not the ones of `slot_is_back`).
    async fn event(&self) -> OperationalEvent {
        only_event(&self.harness.store).await
    }

    async fn assert_complete(&self, bytes: usize, case: &str) {
        let event = self.event().await;
        let message = event.message.unwrap();
        assert_eq!(event.outcome.as_deref(), Some("ok"), "{case}: {message}");
        assert!(!message.contains("reason="), "{case}: {message}");
        assert!(
            message.contains(&format!("bytes={bytes} ")),
            "{case}: {message}"
        );
        self.slot_is_back().await;
    }

    async fn assert_cut(&self, case: &str) -> OperationalEvent {
        let event = self.event().await;
        let message = event.message.clone().unwrap();
        assert_eq!(event.outcome.as_deref(), Some("error"), "{case}: {message}");
        assert!(
            message.contains("reason=worker_disconnected"),
            "{case}: {message}"
        );
        self.slot_is_back().await;
        event
    }
}

fn steps_events(store: &OperationalStore) -> Vec<OperationalEvent> {
    let mut events = egress_events(store);
    events.retain(|event| {
        event.outcome.as_deref() != Some("limit")
            && !event.message.as_deref().unwrap_or("").contains("bytes=12 ")
    });
    events
}

async fn only_event(store: &OperationalStore) -> OperationalEvent {
    within("the event", async {
        while steps_events(store).is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut events = steps_events(store);
    assert_eq!(events.len(), 1, "one event per call: {events:?}");
    events.remove(0)
}

#[tokio::test]
async fn a_complete_response_is_ok_when_the_worker_leaves_before_its_end() {
    let chunked = |rest: &str| format!("{CHUNKED_HEAD}{rest}");
    // (case, what the destination sends, what the worker reads before it
    // leaves, what the destination sends after that, body bytes)
    let cases: [(&str, String, &str, Vec<Step>, usize); 6] = [
        (
            "chunked",
            chunked("5\r\nhello\r\n"),
            "hello\r\n",
            vec![Step::Send(b"0\r\n\r\n".to_vec())],
            5,
        ),
        (
            "chunked, the end in pieces",
            chunked("5\r\nhello\r\n"),
            "hello\r\n",
            vec![Step::Send(b"0\r\n".to_vec()), Step::Send(b"\r\n".to_vec())],
            5,
        ),
        (
            "chunked with trailers",
            chunked("5\r\nhello\r\n"),
            "hello\r\n",
            vec![Step::Send(b"0\r\nx-sum: 1\r\n\r\n".to_vec())],
            5,
        ),
        (
            "chunked and empty",
            chunked(""),
            "\r\n\r\n",
            vec![Step::Send(b"0\r\n\r\n".to_vec())],
            0,
        ),
        (
            "HTTP/1.1 until the end of the connection",
            "HTTP/1.1 200 OK\r\n\r\nhello".into(),
            "hello\r\n",
            vec![Step::Close],
            5,
        ),
        (
            "HTTP/1.0 until the end of the connection",
            "HTTP/1.0 200 OK\r\n\r\nhello".into(),
            "hello\r\n",
            vec![Step::Close],
            5,
        ),
    ];
    for (case, first, until, rest, bytes) in cases {
        let call = Leaving::start(300_000).await;
        call.send(first);
        drop(call.worker("GET", until).await);
        call.slot_is_back().await;
        assert!(
            steps_events(&call.harness.store).is_empty(),
            "{case}: reported before the destination said how it ends"
        );
        for step in rest {
            call.step(step);
        }
        call.assert_complete(bytes, case).await;
    }
}

#[tokio::test]
async fn a_response_with_a_known_end_is_ok_when_the_worker_leaves() {
    // The destination ends the response at once; the worker leaves right
    // after what it reads.
    for (case, method, answer, until, bytes) in [
        (
            "Content-Length",
            "GET",
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello",
            "hello",
            5,
        ),
        (
            "Content-Length 0",
            "GET",
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n",
            "\r\n\r\n",
            0,
        ),
        (
            "HEAD with Content-Length",
            "HEAD",
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n",
            "\r\n\r\n",
            0,
        ),
        ("HEAD, chunked", "HEAD", CHUNKED_HEAD, "\r\n\r\n", 0),
        (
            "204",
            "GET",
            "HTTP/1.1 204 No Content\r\n\r\n",
            "\r\n\r\n",
            0,
        ),
        (
            "304",
            "GET",
            "HTTP/1.1 304 Not Modified\r\netag: x\r\n\r\n",
            "\r\n\r\n",
            0,
        ),
        (
            "last chunk and end together",
            "GET",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
            "hello\r\n",
            5,
        ),
    ] {
        let call = Leaving::start(300_000).await;
        call.send(answer);
        drop(call.worker(method, until).await);
        call.assert_complete(bytes, case).await;
    }
}

#[tokio::test]
async fn a_response_the_destination_did_not_end_is_cut_when_the_worker_leaves() {
    for (case, after) in [
        (
            "more bytes",
            Some(Step::Send(b"5\r\nworld\r\n0\r\n\r\n".to_vec())),
        ),
        ("the destination dies", Some(Step::Die)),
        ("silence", None),
    ] {
        let call = Leaving::start(300_000).await;
        call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
        let started = std::time::Instant::now();
        drop(call.worker("GET", "hello\r\n").await);
        call.slot_is_back().await;
        let left_after = started.elapsed();
        if let Some(step) = after {
            call.step(step);
        }
        let event = call.assert_cut(case).await;
        assert!(event.message.unwrap().contains("bytes=5 "), "{case}");
        assert!(
            event.duration_ms.unwrap() <= left_after.as_millis() as u64,
            "{case}: the call lasts until the worker leaves"
        );
    }

    // The total deadline still bounds the wait for the end.
    let call = Leaving::start(500).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    drop(call.worker("GET", "hello\r\n").await);
    tokio::time::sleep(Duration::from_millis(650)).await;
    call.send("0\r\n\r\n");
    call.assert_cut("the end after the total deadline").await;
}

/// (EDG-137) As with `Content-Length`: the guard handed everything out, and
/// what the worker left in the socket is its own choice.
#[tokio::test]
async fn a_worker_that_leaves_with_the_last_bytes_unread_is_ok_when_the_destination_ends() {
    for (case, until) in [
        ("only the end of the chunk unread", "\r\n\r\n5\r\nhello"),
        ("part of the last chunk unread", "\r\n\r\n5\r\nh"),
    ] {
        let call = Leaving::start(300_000).await;
        call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
        drop(call.worker("GET", until).await);
        call.slot_is_back().await;
        assert!(steps_events(&call.harness.store).is_empty(), "{case}");
        call.send("0\r\n\r\n");
        call.assert_complete(5, case).await;

        // Control: the same worker, and a destination that had more to say.
        let call = Leaving::start(300_000).await;
        call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
        drop(call.worker("GET", until).await);
        call.slot_is_back().await;
        call.send("5\r\nworld\r\n0\r\n\r\n");
        call.assert_cut(case).await;
    }
}

/// (EDG-137) Both sides shut down and the socket still open: the worker left,
/// whatever it did not read.
#[tokio::test]
async fn a_worker_that_shuts_both_sides_down_is_ok_only_when_the_destination_ends() {
    for (case, until) in [
        ("everything read", "hello\r\n"),
        ("unread bytes", "\r\n\r\n5\r\nh"),
    ] {
        for (after, step, complete) in [
            ("the end", Some(Step::Send(b"0\r\n\r\n".to_vec())), true),
            (
                "more bytes",
                Some(Step::Send(b"5\r\nworld\r\n0\r\n\r\n".to_vec())),
                false,
            ),
            ("the destination dies", Some(Step::Die), false),
            ("silence", None, false),
        ] {
            let case = format!("{case}, then {after}");
            let call = Leaving::start(300_000).await;
            call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
            let worker = call.worker("GET", until).await.into_std().unwrap();
            worker.shutdown(std::net::Shutdown::Both).unwrap();
            call.slot_is_back().await;
            if let Some(step) = step {
                call.step(step);
            }
            if complete {
                call.assert_complete(5, &case).await;
            } else {
                call.assert_cut(&case).await;
            }
            drop(worker);
        }
    }
}

/// (EDG-137) A worker that ends its writing side still reads: the call goes on
/// as if it had not, and the connection ends with the response.
#[tokio::test]
async fn a_worker_that_ends_only_its_writing_side_gets_everything_and_the_end_at_once() {
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    let mut worker = call.worker("GET", "hello\r\n").await;
    worker.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(steps_events(&call.harness.store).is_empty());
    call.send("6\r\n world\r\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    call.send("0\r\n\r\n");
    let ended = std::time::Instant::now();
    let mut rest = Vec::new();
    within("the end", worker.read_to_end(&mut rest))
        .await
        .unwrap();
    assert!(ended.elapsed() < Duration::from_millis(500), "{ended:?}");
    assert_eq!(String::from_utf8_lossy(&rest), "6\r\n world\r\n0\r\n\r\n");
    call.assert_complete(11, "half close").await;

    // Before the head of the response too.
    let call = Leaving::start(300_000).await;
    let mut worker = UnixStream::connect(&call.harness.sock_path).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: {}/steps\r\n\r\n",
        url_of(&call.upstream)
    );
    worker.write_all(request.as_bytes()).await.unwrap();
    worker.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n0\r\n\r\n"));
    let mut answer = String::new();
    within("the answer", worker.read_to_string(&mut answer))
        .await
        .unwrap();
    assert!(answer.ends_with("5\r\nhello\r\n0\r\n\r\n"), "{answer}");
    call.assert_complete(5, "half close before the head").await;

    // Closed later, before the end: now it left, and the slot is back.
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    let mut worker = call.worker("GET", "hello\r\n").await;
    worker.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(worker);
    call.slot_is_back().await;
    call.send("5\r\nworld\r\n0\r\n\r\n");
    call.assert_cut("closed after the half close").await;

    // A cut by this side at once, with the end of the connection: a recycle
    // under a worker that only ended its writing side.
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    let mut worker = call.worker("GET", "hello\r\n").await;
    worker.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    call.harness.serve_task.abort();
    let cut = std::time::Instant::now();
    let mut rest = Vec::new();
    within("the cut", worker.read_to_end(&mut rest))
        .await
        .unwrap();
    assert!(rest.is_empty(), "the worker never got the end");
    assert!(cut.elapsed() < Duration::from_millis(500), "{cut:?}");
    call.send("0\r\n\r\n");
    let event = call.event().await;
    assert_eq!(event.outcome.as_deref(), Some("error"), "{event:?}");
}

/// (EDG-137) The wait for the end is short, holds no slot, and closes the
/// connection to the destination, with the process recycled meanwhile or not.
#[tokio::test]
async fn a_destination_that_goes_silent_after_the_worker_left_is_dropped_in_time() {
    for recycled in [false, true] {
        let call = Leaving::start(300_000).await;
        call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
        let worker = call.worker("GET", "hello\r\n").await;
        let (closed, mut is_closed) = tokio::sync::oneshot::channel();
        call.step(Step::AwaitClose(closed));
        let left = std::time::Instant::now();
        drop(worker);
        call.slot_is_back().await;
        assert!(
            steps_events(&call.harness.store).is_empty(),
            "the slot comes back before the wait ends"
        );
        assert!(
            is_closed.try_recv().is_err(),
            "the destination has its time"
        );
        if recycled {
            call.harness.serve_task.abort();
        }
        let event = call.event().await;
        assert!(left.elapsed() < Duration::from_secs(2), "{left:?}");
        let message = event.message.unwrap();
        assert!(message.contains("reason=worker_disconnected"), "{message}");
        within("the end of the destination connection", is_closed)
            .await
            .expect("closed by the guard");
        assert!(left.elapsed() < Duration::from_secs(2), "{left:?}");
    }
}

/// A worker that connects and leaves without reading: one event, slot back.
#[tokio::test]
async fn a_worker_that_asks_and_leaves_without_reading_is_reported_once() {
    let call = Leaving::start(300_000).await;
    let mut worker = UnixStream::connect(&call.harness.sock_path).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: {}/steps\r\n\r\n",
        url_of(&call.upstream)
    );
    worker.write_all(request.as_bytes()).await.unwrap();
    drop(worker);
    call.assert_cut("left without reading").await;

    // Without a request there is no call, and the listener goes on.
    drop(UnixStream::connect(&call.harness.sock_path).await.unwrap());
    call.slot_is_back().await;
    assert_eq!(steps_events(&call.harness.store).len(), 1);
}

/// The worker empties the socket and leaves while the last bytes are still in
/// the buffer of `hyper`. One thread and no `await` between the two: the guard
/// cannot write them in between.
#[tokio::test(flavor = "current_thread")]
async fn a_worker_that_leaves_with_unsent_bytes_follows_what_the_destination_does() {
    for ends in [true, false] {
        let call = Leaving::start(300_000).await;
        call.send(CHUNKED_HEAD);
        let worker = call.worker("GET", "\r\n\r\n").await;
        let chunk = format!("1000\r\n{}\r\n", "x".repeat(0x1000));
        let mut sent = 0;
        // Fill the socket until a chunk does not fit.
        loop {
            call.send(&chunk);
            sent += chunk.len() as u64;
            let fits = tokio::time::timeout(Duration::from_millis(200), async {
                while rustix::io::ioctl_fionread(&worker).unwrap() < sent {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await;
            if fits.is_err() {
                break;
            }
            assert!(sent < 8 * 1024 * 1024, "the socket never fills");
        }
        let mut worker = worker.into_std().unwrap();
        let mut read = 0;
        let mut buf = [0u8; 65536];
        while let Ok(n) = io::Read::read(&mut worker, &mut buf) {
            read += n as u64;
        }
        drop(worker);
        assert!(read < sent, "some bytes stayed in the guard");
        call.slot_is_back().await;
        if ends {
            call.send("0\r\n\r\n");
            let handed_out = sent as usize / chunk.len() * 0x1000;
            call.assert_complete(handed_out, "unsent bytes, then the end")
                .await;
        } else {
            call.send(format!("{chunk}0\r\n\r\n"));
            call.assert_cut("unsent bytes, then more").await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_recycle_reports_complete_only_if_the_worker_had_left() {
    // The process ended after reading the response and its listener stops
    // before the guard sees the closed socket.
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    let worker = call.worker("GET", "hello\r\n").await;
    drop(worker);
    call.harness.serve_task.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    call.send("0\r\n\r\n");
    let event = call.event().await;
    assert_eq!(event.outcome.as_deref(), Some("ok"), "{event:?}");

    // The same, with the guard already waiting for the end.
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    drop(call.worker("GET", "hello\r\n").await);
    call.slot_is_back().await;
    call.harness.serve_task.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    call.send("0\r\n\r\n");
    let event = call.event().await;
    assert_eq!(event.outcome.as_deref(), Some("ok"), "{event:?}");

    // The listener stops under a worker that still waits for the end.
    let call = Leaving::start(300_000).await;
    call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
    let mut worker = call.worker("GET", "hello\r\n").await;
    call.harness.serve_task.abort();
    let mut rest = Vec::new();
    within("the cut", worker.read_to_end(&mut rest))
        .await
        .unwrap();
    assert!(rest.is_empty(), "the worker never got the end");
    drop(worker);
    call.send("0\r\n\r\n");
    let event = call.event().await;
    assert_eq!(event.outcome.as_deref(), Some("error"), "{event:?}");
}

#[test]
fn a_runtime_that_stops_while_waiting_for_the_end_still_reports_the_call() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let call = runtime.block_on(async {
        let call = Leaving::start(300_000).await;
        call.send(format!("{CHUNKED_HEAD}5\r\nhello\r\n"));
        drop(call.worker("GET", "hello\r\n").await);
        call.slot_is_back().await;
        call
    });
    assert!(steps_events(&call.harness.store).is_empty());
    drop(runtime);
    let events = steps_events(&call.harness.store);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].outcome.as_deref(), Some("error"));
}

// ---------------------------------------------------------------------------
// Tests: nothing sensitive reaches the event or the log
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_header_name_or_value_reaches_the_event_or_the_log() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    let sink = log_sink();
    sink.lock().unwrap().clear();

    const AUTH_NAME: &str = "Authorization";
    const AUTH_VALUE: &str = "Bearer sk-teste-segredo-123";
    const KEY_NAME: &str = "X-Api-Key";
    const KEY_VALUE: &str = "leakkey-abc-123";
    const BODY_SECRET: &str = "body-leakcheck-123";

    // A success, a refusal and a cut, all carrying the secrets.
    let resp = call(
        &harness,
        Call::post(
            format!("{}/echo?q=leakcheck-query", url_of(&upstream)),
            BODY_SECRET.as_bytes(),
        )
        .header(AUTH_NAME, AUTH_VALUE)
        .header(KEY_NAME, KEY_VALUE),
    )
    .await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, BODY_SECRET.as_bytes());
    let blocked = call(
        &harness,
        Call::post(
            "https://10.0.0.7/leakcheck-path?q=leakcheck-query",
            BODY_SECRET.as_bytes(),
        )
        .header(AUTH_NAME, AUTH_VALUE)
        .header(KEY_NAME, KEY_VALUE),
    )
    .await;
    assert_eq!(blocked.status, 403);
    assert!(!blocked.text().contains(AUTH_VALUE));

    // The events (their full serialized form).
    wait_event(&harness.store, |e| e.outcome.as_deref() == Some("ok")).await;
    wait_event(&harness.store, |e| e.outcome.as_deref() == Some("blocked")).await;
    let events = egress_events(&harness.store);
    assert!(events.len() >= 2);
    let secrets = [
        AUTH_NAME,
        AUTH_VALUE,
        "sk-teste-segredo-123",
        KEY_NAME,
        KEY_VALUE,
        BODY_SECRET,
        "leakcheck-query",
        "leakcheck-path",
    ];
    for event in &events {
        assert!(
            !event.message.as_deref().unwrap_or("").contains("q="),
            "no query string in the message"
        );
        let json = serde_json::to_string(event).unwrap();
        for secret in secrets {
            assert!(
                !json
                    .to_ascii_lowercase()
                    .contains(&secret.to_ascii_lowercase()),
                "the event must not contain {secret:?}: {json}"
            );
        }
    }

    // The log: the guard's line is there (the capture works), but nothing
    // sensitive is.
    let logs = String::from_utf8_lossy(sink.lock().unwrap().as_slice()).to_string();
    assert!(
        logs.contains("worker.egress"),
        "the guard's worker.egress line must reach the log: {logs}"
    );
    for secret in secrets {
        assert!(
            !logs
                .to_ascii_lowercase()
                .contains(&secret.to_ascii_lowercase()),
            "the log must not contain {secret:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Tests: deadlines under backpressure, the header budget, cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn total_deadline_expires_under_backpressure_and_releases_the_slot() {
    let upstream = spawn_upstream().await;
    // One slot; the worker reads only the head and then stops consuming the
    // socket, so `hyper` stops polling the body: only an independent
    // supervisor can end the call at the 200 ms total deadline.
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, upstream.addr.port()],
            5_000,
            10_000,
            5_000,
            200,
            100 * 1024 * 1024,
            1,
        ),
    )
    .await;
    let url = url_of(&upstream);
    let mut sock = UnixStream::connect(&harness.sock_path).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: {url}/flood\r\n\r\n"
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while head_end(&head).is_none() {
        let mut byte = [0u8];
        assert_eq!(
            within("the response head", sock.read(&mut byte))
                .await
                .unwrap(),
            1
        );
        head.push(byte[0]);
    }
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));

    // The deadline passes with the worker not reading at all.
    tokio::time::sleep(Duration::from_millis(650)).await;
    let event = wait_event(&harness.store, |e| e.outcome.as_deref() == Some("timeout")).await;
    assert_eq!(event.status, Some(200));
    assert_eq!(event.code, None);
    let message = event.message.unwrap();
    assert!(message.contains("reason=total_timeout"), "{message}");

    // The only slot is back: a second call is served, not refused with 429.
    let resp = call(&harness, Call::get(format!("{url}/ok"))).await;
    assert_eq!(resp.status, 200, "the expired call released the slot");

    // The guard tore the worker connection down: reading the rest of the
    // stalled response ends (buffered bytes, then a close or an error)
    // instead of waiting forever.
    let mut sink = vec![0u8; 64 * 1024];
    loop {
        match within("the torn-down connection", sock.read(&mut sink)).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered
            .contains(r#"edger_egress_requests_total{worker="egress-test",outcome="timeout"} 1"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn head_budget_bounds_a_silent_tls_peer() {
    // A peer that accepts the TCP connection and never speaks TLS. The head
    // budget (100 ms, counted from the start of the hop) is shorter than the
    // connect budget (600 ms) and must bound TCP + TLS too.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0u8; 4096];
        while matches!(socket.read(&mut bytes).await, Ok(n) if n > 0) {}
    });
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(&[port], 600, 100, 1_000, 2_000, 1024, 1),
    )
    .await;
    let started = std::time::Instant::now();
    let resp = call(&harness, Call::get(format!("https://127.0.0.1:{port}/"))).await;
    let elapsed = started.elapsed();
    assert_eq!(resp.status, 504);
    assert_eq!(resp.egress_code(), Some("EGRESS_TIMEOUT"));
    assert!(
        elapsed < Duration::from_millis(400),
        "the head budget bounds the pre-head exchange, took {elapsed:?}"
    );
    within("the silent peer to see the close", peer)
        .await
        .unwrap();
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_TIMEOUT")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("timeout"));
}

/// Signals when the guard is inside the resolution, then waits to be released.
struct WaitingResolver {
    entered: Arc<Notify>,
    released: Arc<Notify>,
}

#[async_trait]
impl EgressResolver for WaitingResolver {
    async fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<IpAddr>> {
        self.entered.notify_one();
        self.released.notified().await;
        Ok(vec!["127.0.0.1".parse().unwrap()])
    }
}

#[tokio::test]
async fn a_worker_that_leaves_before_the_head_is_reported_once() {
    let upstream = spawn_upstream().await;
    let entered = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let resolver = Arc::new(WaitingResolver {
        entered: entered.clone(),
        released: released.clone(),
    });
    let mut cfg = default_settings(upstream.addr.port());
    cfg.max_concurrent = 1;
    let harness = spawn_guard(resolver, true, cfg).await;

    // The call is admitted and parks inside the DNS resolution; the worker
    // closes its socket there.
    let mut sock = UnixStream::connect(&harness.sock_path).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: https://rebind.test:{}/ok?q=cancel-secret\r\n\r\n",
        upstream.addr.port()
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    within("the resolver to be entered", entered.notified()).await;
    drop(sock);

    // The cancelled call is an error event with the reason, no status and no
    // sensitive data; its slot is back.
    let event = wait_event(&harness.store, |e| {
        e.message
            .as_deref()
            .is_some_and(|m| m.contains("worker_disconnected"))
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(event.status, None);
    let message = event.message.unwrap();
    assert!(message.contains("host=rebind.test"), "{message}");
    assert!(
        !message.contains("cancel-secret") && !message.contains("q="),
        "{message}"
    );

    let resp = call(&harness, Call::get(format!("{}/ok", url_of(&upstream)))).await;
    assert_eq!(resp.status, 200, "closed socket released the slot");
    released.notify_waiters();

    // Two admitted requests: two events and two metric samples, no double
    // counting of the cancelled one.
    wait_event(&harness.store, |e| e.outcome.as_deref() == Some("ok")).await;
    assert_eq!(egress_events(&harness.store).len(), 2);
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 1"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn each_pipelined_request_is_validated_on_its_own() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    // Two requests back to back on one Unix connection: an allowed one, then
    // a refused one. The second is not carried by the first one's approval.
    let mut sock = UnixStream::connect(&harness.sock_path).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: {}/ok\r\n\r\nGET / HTTP/1.1\r\nhost: {EGRESS_GUARD_HOST}\r\nx-edger-egress-url: https://127.0.0.2/\r\nconnection: close\r\n\r\n",
        url_of(&upstream)
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    within("the two pipelined responses", sock.read_to_end(&mut bytes))
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("HTTP/1.1 403"), "{text}");
    assert!(text.contains("EGRESS_HOST_BLOCKED"), "{text}");
    assert_eq!(upstream.accepts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalid_redirect_locations_are_refused_at_the_hop() {
    let upstream = spawn_upstream().await;
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        default_settings(upstream.addr.port()),
    )
    .await;
    for (path, status, code) in [
        ("/to-userinfo", 400, "EGRESS_BAD_TARGET"),
        ("/to-blocked-port", 403, "EGRESS_PORT_BLOCKED"),
        ("/to-v6-loopback", 403, "EGRESS_HOST_BLOCKED"),
    ] {
        let resp = call(&harness, Call::get(format!("{}{path}", url_of(&upstream)))).await;
        assert_eq!(resp.status, status, "{path}");
        assert_eq!(resp.egress_code(), Some(code), "{path}");
    }
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        3,
        "only the initial hops were dialed"
    );
}

// ---------------------------------------------------------------------------
// Tests: the WASM bridge (EDG-52 07b) — the real `EgressWasmBridge` over the
// real guard, the real TLS and the local upstream
// ---------------------------------------------------------------------------

/// The 1 MiB per-call body cap of these tests (every test body is smaller;
/// the caps/cuts matrix belongs to the next slice).
const WASM_BODY_LIMIT: usize = 1024 * 1024;

/// The host-trusted worker identity of the bridge: the WASM path has no
/// process id (an empty string is `None` in the events); the request id is
/// host-provided per call (the guest frame carries no identity).
fn wasm_ctx() -> EgressWorkerContext {
    EgressWorkerContext {
        worker: "egress-test".into(),
        version: "1.0.0".into(),
        namespace: Some("ns".into()),
        process_id: String::new(),
    }
}

/// The real trait the guest import consumes, bound to the harness's guard
/// (the clone shares the semaphores, the metrics and the event store).
fn wasm_bridge(harness: &Harness, settings: EgressSettings) -> Arc<dyn WasmHttpTransport> {
    Arc::new(EgressWasmBridge::new(
        Arc::new(harness.guard.clone()),
        Arc::new(wasm_ctx()),
        Arc::new(settings),
    ))
}

/// One guest request as the host builds it: the frame fields plus the
/// host-provided request id.
fn wasm_request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    request_id: &str,
) -> WasmHttpRequest {
    WasmHttpRequest {
        method: method.to_string(),
        url: url.to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: Bytes::copy_from_slice(body),
        request_id: request_id.to_string(),
    }
}

/// One bridge call under the shared watchdog.
async fn wasm_fetch(
    bridge: Arc<dyn WasmHttpTransport>,
    request: WasmHttpRequest,
) -> Result<WasmHttpResponse, WasmHttpError> {
    within("the bridge fetch", bridge.fetch(request, WASM_BODY_LIMIT)).await
}

/// One bridge call with the guest's per-call cap (`WasmHttpTransport::fetch`
///'s `response_body_limit`) under the shared watchdog. The shared
/// `wasm_fetch` fixes 1 MiB: a cap under test goes through this one.
async fn wasm_fetch_capped(
    bridge: Arc<dyn WasmHttpTransport>,
    request: WasmHttpRequest,
    response_body_limit: usize,
) -> Result<WasmHttpResponse, WasmHttpError> {
    within(
        "the bridge fetch under the guest cap",
        bridge.fetch(request, response_body_limit),
    )
    .await
}

/// The response header by case-insensitive name (the bridge answers with a
/// flat name/value list).
fn wasm_response_header<'a>(response: &'a WasmHttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The error class of a bridge refusal (a normal response is impossible for
/// the cases under test; the response DTO does not implement `Debug`, so
/// the match stays payload-free).
fn wasm_refusal(result: Result<WasmHttpResponse, WasmHttpError>, what: &str) -> WasmHttpError {
    match result {
        Ok(_) => panic!("{what} must be a refusal, not a normal response"),
        Err(error) => error,
    }
}

/// Wait until the store holds exactly `count` egress events (each attempt
/// records its event before the caller observes the outcome).
async fn wait_event_count(store: &OperationalStore, count: usize) {
    for _ in 0..5_000 {
        if egress_events(store).len() == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!(
        "the store never reached {count} egress events ({} so far)",
        egress_events(store).len()
    );
}

#[tokio::test]
async fn wasm_bridge_ok_paths_preserve_status_body_and_headers() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, default_settings(port));

    // Content-Length framing: the destination's status, body and headers
    // survive the bridge.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-req-ok"),
    )
    .await
    .expect("the ok path answers");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"hello-egress" as &[u8]);
    assert_eq!(
        wasm_response_header(&response, "content-type"),
        Some("text/plain")
    );
    assert_eq!(
        wasm_response_header(&response, "content-length"),
        Some("12")
    );
    // The destination's hop-by-hop framing does not leak through.
    assert!(wasm_response_header(&response, "connection").is_none());

    // The close-delimited and the chunked upstream bodies are collected
    // intact (no Content-Length: the guard re-frames them).
    for (path, body) in [
        ("/eof", b"eof-body" as &[u8]),
        ("/chunked", b"chunked-body" as &[u8]),
    ] {
        let response = wasm_fetch(
            bridge.clone(),
            wasm_request("GET", &format!("{url}{path}"), &[], &[], "wasm-req-body"),
        )
        .await
        .expect("the body path answers");
        assert_eq!((response.status, response.body.as_ref()), (200, body));
        assert!(wasm_response_header(&response, "content-length").is_none());
    }

    // POST /echo with a query, a body and credentials: the upstream Hit
    // sees the exact method/target/body, with the Host derived from the
    // destination and the Content-Length recomputed.
    let echo_body = b"echo-bridge-body-42";
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "POST",
            &format!("{url}/echo?source=bridge&n=7"),
            &[
                ("authorization", "Bearer sk-bridge-ok"),
                ("cookie", "session=bridge-ok"),
                ("Host", "forged.example"),
                ("Content-Length", "99999"),
                ("x-edger-egress-url", "https://127.0.0.2:1/elsewhere"),
                ("x-edger-egress-error", "EGRESS_HOST_BLOCKED"),
                ("Connection", "keep-alive, x-remove"),
                ("x-remove", "1"),
                ("content-type", "application/json"),
            ],
            echo_body,
            "wasm-req-echo",
        ),
    )
    .await
    .expect("the echo path answers");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), echo_body as &[u8]);
    let hit = upstream
        .hits_to("/echo")
        .pop()
        .expect("the upstream was reached");
    assert_eq!(hit.method, "POST");
    // The URL is request.url only: the guest's malicious destination header
    // pointed at a different (unreleased) host and was ignored.
    assert_eq!(hit.target, "/echo?source=bridge&n=7");
    assert_eq!(hit.body, echo_body);
    assert_eq!(
        hit.host_header.as_deref(),
        Some(format!("127.0.0.1:{port}").as_str()),
        "the Host derives from the destination, not the guest's"
    );
    assert_eq!(
        hit.header("content-length"),
        Some(echo_body.len().to_string().as_str()),
        "the Content-Length is recomputed, not the guest's 99999"
    );
    // The guest's framing headers do not arrive as provided: the guard's
    // own `Connection: close` stands in for the guest's, and the token the
    // guest's Connection named is gone too.
    assert_eq!(hit.header("connection"), Some("close"));
    assert!(hit.header("x-remove").is_none());
    // Every guard protocol header is stripped; the app headers survive.
    assert!(hit.header("x-edger-egress-url").is_none());
    assert!(hit.header("x-edger-egress-error").is_none());
    assert_eq!(hit.header("authorization"), Some("Bearer sk-bridge-ok"));
    assert_eq!(hit.header("cookie"), Some("session=bridge-ok"));
    assert_eq!(hit.header("content-type"), Some("application/json"));
    // The host-provided request id (and the worker identity, which the
    // guest cannot even express) are not forwarded by the protocol.
    assert!(
        !hit.headers
            .iter()
            .any(|(_, value)| value == "wasm-req-echo"),
        "the host request id is not a wire header: {:?}",
        hit.headers
    );

    // The event store binds the trusted worker/version/namespace and the
    // host request id, with `process_id: None` ...
    for (request_id, status) in [
        ("wasm-req-ok", 200u16),
        ("wasm-req-body", 200),
        ("wasm-req-echo", 200),
    ] {
        let event = wait_event(&harness.store, |e| {
            e.request_id.as_deref() == Some(request_id)
        })
        .await;
        assert_eq!(event.kind, "worker.egress");
        assert_eq!(event.worker.as_deref(), Some("egress-test"));
        assert_eq!(event.version.as_deref(), Some("1.0.0"));
        assert_eq!(event.namespace.as_deref(), Some("ns"));
        assert_eq!(event.process_id, None, "the WASM path has no process id");
        assert_eq!(event.outcome.as_deref(), Some("ok"));
        assert_eq!(event.status, Some(status));
        assert_eq!(event.code, None);
    }
    // ... and there is exactly ONE sample/event per attempt: four calls,
    // four events, four ok samples.
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 4, "one event per attempt");
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 4"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_response_bytes_total{worker="egress-test"} 51"#),
        "12 + 8 + 12 + 19 bytes: {rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_upstream_error_statuses_stay_normal_and_refusals_cannot_be_forged() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, default_settings(port));

    // A 404 from the destination is a normal response, not a guard error.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/no-such-path"),
            &[],
            &[],
            "wasm-req-404",
        ),
    )
    .await
    .expect("a 404 is a normal response");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (404, b"nope" as &[u8])
    );

    // So is a 500.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/status500"), &[], &[], "wasm-req-500"),
    )
    .await
    .expect("a 500 is a normal response");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (500, b"upstream-500" as &[u8])
    );

    // The destination forges the guard's protocol headers (one of them in
    // mixed case): it cannot turn a normal answer into a refusal. The
    // forged names are stripped; the app header and the body stay.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/forged"), &[], &[], "wasm-req-forged"),
    )
    .await
    .expect("a forged refusal is still a normal response");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"upstream-body" as &[u8]);
    assert!(
        wasm_response_header(&response, "x-edger-egress-error").is_none(),
        "a forged guard refusal must not reach the guest: {:?}",
        response.headers
    );
    assert!(
        wasm_response_header(&response, "x-edger-egress-foo").is_none(),
        "the mixed-case forged header is stripped too: {:?}",
        response.headers
    );
    assert_eq!(wasm_response_header(&response, "x-other"), Some("1"));

    // And the forged headers do not survive a redirect into the forged
    // answer (the final answer goes through the same stripping).
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/to-forged"),
            &[],
            &[],
            "wasm-req-to-forged",
        ),
    )
    .await
    .expect("the redirect final answer is a normal response");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"upstream-body" as &[u8]);
    assert!(wasm_response_header(&response, "x-edger-egress-error").is_none());
    assert!(wasm_response_header(&response, "x-edger-egress-foo").is_none());
    assert_eq!(wasm_response_header(&response, "x-other"), Some("1"));

    // The events: four ok outcomes, each with its own status (a forged
    // refusal is not a guard refusal).
    wait_event_count(&harness.store, 4).await;
    for (request_id, status) in [
        ("wasm-req-404", 404u16),
        ("wasm-req-500", 500),
        ("wasm-req-forged", 200),
        ("wasm-req-to-forged", 200),
    ] {
        let event = wait_event(&harness.store, |e| {
            e.request_id.as_deref() == Some(request_id)
        })
        .await;
        assert_eq!(event.outcome.as_deref(), Some("ok"), "{request_id}");
        assert_eq!(event.status, Some(status), "{request_id}");
        assert_eq!(event.code, None, "{request_id}");
    }
}

#[tokio::test]
async fn wasm_bridge_malformed_and_policy_refusals_are_static_errors_before_the_dial() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // A strict guard: nothing is released (127.0.0.1 included), so the
    // loopback and the private IP refuse before any dial.
    let harness = spawn_guard(ScriptedResolver::none(), false, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));

    // Malformed input answers the static InvalidRequest class (never the
    // raw parse error, never a dial).
    for (what, request) in [
        (
            "a non-https scheme",
            wasm_request("GET", "http://127.0.0.1/", &[], &[], "wasm-req-scheme"),
        ),
        (
            "userinfo in the destination",
            wasm_request(
                "GET",
                &format!("https://user:pass@127.0.0.1:{port}/"),
                &[],
                &[],
                "wasm-req-userinfo",
            ),
        ),
        (
            "the CONNECT method",
            wasm_request(
                "CONNECT",
                &format!("https://127.0.0.1:{port}/"),
                &[],
                &[],
                "wasm-req-connect",
            ),
        ),
        (
            "an invalid header name",
            wasm_request(
                "GET",
                &format!("https://127.0.0.1:{port}/"),
                &[("bad name", "1")],
                &[],
                "wasm-req-bad-name",
            ),
        ),
        (
            "an invalid header value",
            wasm_request(
                "GET",
                &format!("https://127.0.0.1:{port}/"),
                &[("x-a", "bad\r\nvalue")],
                &[],
                "wasm-req-bad-value",
            ),
        ),
    ] {
        let error = wasm_refusal(wasm_fetch(bridge.clone(), request).await, what);
        assert_eq!(error, WasmHttpError::InvalidRequest, "{what}");
    }

    // Policy refusals answer the static Transport class.
    for (what, request) in [
        (
            "a loopback IP without an allow",
            wasm_request(
                "GET",
                &format!("https://127.0.0.1:{port}/ok"),
                &[],
                &[],
                "wasm-req-loopback",
            ),
        ),
        (
            "a private IP",
            wasm_request("GET", "https://10.0.0.7/", &[], &[], "wasm-req-private"),
        ),
        (
            "a port outside the settings",
            wasm_request("GET", "https://127.0.0.1:8443/", &[], &[], "wasm-req-port"),
        ),
    ] {
        let error = wasm_refusal(wasm_fetch(bridge.clone(), request).await, what);
        assert_eq!(error, WasmHttpError::Transport, "{what}");
    }

    // Nothing was dialed and nothing reached the upstream.
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        0,
        "no refusal opened a connection"
    );
    assert!(upstream.hits.lock().unwrap().is_empty());

    // The events: eight refusals with the guard's own codes and statuses,
    // never an ok — a refusal is not confused with a success.
    wait_event_count(&harness.store, 8).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 8);
    for event in &events {
        assert_ne!(event.outcome.as_deref(), Some("ok"));
        match event.code.as_deref() {
            Some("EGRESS_BAD_TARGET") => assert_eq!(event.status, Some(400)),
            Some("EGRESS_HOST_BLOCKED") => assert_eq!(event.status, Some(403)),
            Some("EGRESS_PORT_BLOCKED") => assert_eq!(event.status, Some(403)),
            other => panic!("an unexpected refusal code: {other:?}"),
        }
    }
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered
            .contains(r#"edger_egress_requests_total{worker="egress-test",outcome="blocked"} 8"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_dns_uses_absolute_names_classifies_every_ip_and_pins_the_dial() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();

    // A mix of a released and a blocked answer: the blocked IP refuses the
    // WHOLE request before any dial, with exactly one resolution.
    let resolver = ScriptedResolver::new(&[("rebind.test.", vec![vec!["127.0.0.1", "10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("https://rebind.test:{port}/ok"),
                &[],
                &[],
                "wasm-req-mix",
            ),
        )
        .await,
        "the mixed DNS answer",
    );
    assert_eq!(error, WasmHttpError::Transport);
    assert_eq!(
        resolver.calls_for("rebind.test."),
        1,
        "resolved once, nothing dialed"
    );
    assert_eq!(
        resolver.calls_for("rebind.test"),
        0,
        "the name is absolute, never bare"
    );
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        0,
        "nothing was dialed"
    );
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_HOST_BLOCKED")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
    assert_eq!(event.request_id.as_deref(), Some("wasm-req-mix"));
    let message = event.message.clone().unwrap();
    assert!(message.contains("host=rebind.test"), "{message}");
    assert!(message.contains("ip=10.0.0.5"), "{message}");

    // The dial is pinned to the classified IP: the first (released) answer
    // is dialed and the name is not resolved again for that attempt.
    let resolver =
        ScriptedResolver::new(&[("a.local.", vec![vec!["127.0.0.1"], vec!["10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("https://a.local:{port}/ok"),
            &[],
            &[],
            "wasm-req-pinned",
        ),
    )
    .await
    .expect("the released IP is dialed");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"hello-egress" as &[u8]);
    assert_eq!(
        resolver.calls_for("a.local."),
        1,
        "resolved once, not re-resolved"
    );
    assert_eq!(
        resolver.calls_for("a.local"),
        0,
        "the name is absolute, never bare"
    );
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "the classified IP was dialed"
    );

    // The next attempt resolves again (the cache is not ours) and now gets
    // the private IP: refused before the dial, and nothing new is dialed.
    let error = wasm_refusal(
        wasm_fetch(
            bridge,
            wasm_request(
                "GET",
                &format!("https://a.local:{port}/ok"),
                &[],
                &[],
                "wasm-req-pinned-2",
            ),
        )
        .await,
        "the second resolution",
    );
    assert_eq!(error, WasmHttpError::Transport);
    assert_eq!(resolver.calls_for("a.local."), 2);
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "the refusal dialed nothing"
    );
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-req-pinned-2")
    })
    .await;
    assert_eq!(event.code.as_deref(), Some("EGRESS_HOST_BLOCKED"));
    assert_eq!(event.outcome.as_deref(), Some("blocked"));
}

#[tokio::test]
async fn wasm_bridge_redirects_follow_the_guard_contract() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let resolver = ScriptedResolver::new(&[
        ("a.local.", vec![vec!["127.0.0.1"]]),
        ("b.local.", vec![vec!["127.0.0.1"]]),
    ]);
    let harness = spawn_guard(resolver, true, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));
    let url = url_of(&upstream);

    // 302 on a GET: the relative Location is followed, the method is kept.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/r302"), &[], &[], "wasm-req-302"),
    )
    .await
    .expect("the 302 answer");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (200, b"final" as &[u8])
    );
    assert_eq!(
        upstream.hits_to("/r302-target").pop().unwrap().method,
        "GET"
    );

    // 307 on a POST: the method and the body are replayed unchanged, and
    // the same-origin credentials stay.
    let body = b"bridge-307-body";
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "POST",
            &format!("{url}/r307"),
            &[("authorization", "Bearer sk-bridge-307")],
            body,
            "wasm-req-307",
        ),
    )
    .await
    .expect("the 307 answer");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), body as &[u8]);
    let hit = upstream
        .hits_to("/r307-target")
        .pop()
        .expect("the redirect target was hit");
    assert_eq!(hit.method, "POST");
    assert_eq!(hit.body, body);
    assert_eq!(hit.header("authorization"), Some("Bearer sk-bridge-307"));
    assert_eq!(
        hit.host_header.as_deref(),
        Some(format!("127.0.0.1:{port}").as_str()),
        "the Host is the destination authority"
    );

    // 303 and 301 from a POST become bodyless GETs (the existing
    // semantics).
    for (path, final_body) in [
        ("/r303", b"done303" as &[u8]),
        ("/r301", b"done301" as &[u8]),
    ] {
        let response = wasm_fetch(
            bridge.clone(),
            wasm_request(
                "POST",
                &format!("{url}{path}"),
                &[],
                b"gone",
                "wasm-req-303-301",
            ),
        )
        .await
        .expect("the redirect answer");
        assert_eq!((response.status, response.body.as_ref()), (200, final_body));
        let hit = upstream.hits_to(&format!("{path}-target")).pop().unwrap();
        assert_eq!(hit.method, "GET");
        assert!(hit.body.is_empty(), "the 3xx drops the POST body");
    }

    // Cross-origin (the existing a.local/b.local certificates): the
    // credentials do not follow the hop, but the first hit may have them;
    // the hop-by-hop headers never ride even the first hop.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("https://a.local:{port}/to-b"),
            &[
                ("authorization", "Bearer sk-bridge-cross"),
                ("cookie", "session=bridge-cross"),
                ("proxy-authorization", "Basic abc"),
                ("x-app", "kept"),
            ],
            &[],
            "wasm-req-cross",
        ),
    )
    .await
    .expect("the cross-origin answer");
    assert_eq!(response.status, 200);
    // The first hop had the credentials ...
    let first = upstream.hits_to("/to-b").pop().unwrap();
    assert_eq!(
        first.header("authorization"),
        Some("Bearer sk-bridge-cross")
    );
    assert_eq!(first.header("cookie"), Some("session=bridge-cross"));
    assert!(
        first.header("proxy-authorization").is_none(),
        "hop-by-hop does not even ride the first hop"
    );
    // ... the other origin did not, but the plain app header went along.
    let second = upstream.hits_to("/ok").pop().unwrap();
    assert_eq!(
        second.host_header.as_deref(),
        Some(format!("b.local:{port}").as_str())
    );
    assert!(second.header("authorization").is_none());
    assert!(second.header("cookie").is_none());
    assert_eq!(second.header("x-app"), Some("kept"));

    // One ok event per attempt; the followed answers carry the redirect
    // count.
    wait_event_count(&harness.store, 5).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 5);
    assert!(
        events.iter().all(|e| e.outcome.as_deref() == Some("ok")),
        "every followed redirect answered ok"
    );
    let cross = events
        .iter()
        .find(|e| e.request_id.as_deref() == Some("wasm-req-cross"))
        .unwrap();
    assert!(cross.message.as_deref().unwrap().contains("redirects=1"));
}

#[tokio::test]
async fn wasm_bridge_refused_redirect_hops_are_static_errors() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let resolver = ScriptedResolver::new(&[("internal.test.", vec![vec!["10.0.0.5"]])]);
    let harness = spawn_guard(resolver.clone(), true, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));
    let url = url_of(&upstream);

    // A hop into an IP the test did not release: refused at the hop.
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/to-blocked-ip"),
                &[],
                &[],
                "wasm-req-hop-ip",
            ),
        )
        .await,
        "the refused IP hop",
    );
    assert_eq!(error, WasmHttpError::Transport);
    // A hop into a port outside the settings.
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/to-blocked-port"),
                &[],
                &[],
                "wasm-req-hop-port",
            ),
        )
        .await,
        "the refused port hop",
    );
    assert_eq!(error, WasmHttpError::Transport);
    // A hop into a Location with credentials is malformed input.
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/to-userinfo"),
                &[],
                &[],
                "wasm-req-hop-userinfo",
            ),
        )
        .await,
        "the refused Location",
    );
    assert_eq!(error, WasmHttpError::InvalidRequest);
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        3,
        "only the first hops were dialed"
    );

    // The loop: the initial hop plus the five followed hops dial; the sixth
    // redirect refuses without a dial.
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request("GET", &format!("{url}/loop"), &[], &[], "wasm-req-loop"),
        )
        .await,
        "the redirect loop",
    );
    assert_eq!(error, WasmHttpError::Transport);
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        9,
        "the loop dialed its six hops and nothing more"
    );

    // The events: one per refused attempt, with the guard's code, never ok.
    wait_event_count(&harness.store, 4).await;
    let events = egress_events(&harness.store);
    let codes: Vec<&str> = events.iter().map(|e| e.code.as_deref().unwrap()).collect();
    assert_eq!(codes.len(), 4);
    for code in [
        "EGRESS_TOO_MANY_REDIRECTS",
        "EGRESS_HOST_BLOCKED",
        "EGRESS_PORT_BLOCKED",
        "EGRESS_BAD_TARGET",
    ] {
        assert!(codes.contains(&code), "{code} missing: {codes:?}");
    }
    assert!(
        !events.iter().any(|e| e.outcome.as_deref() == Some("ok")),
        "a refused hop is not a success"
    );
    let loop_event = events
        .iter()
        .find(|e| e.code.as_deref() == Some("EGRESS_TOO_MANY_REDIRECTS"))
        .unwrap();
    assert_eq!(loop_event.outcome.as_deref(), Some("error"));
    assert!(loop_event
        .message
        .as_deref()
        .unwrap()
        .contains("redirects=5"));
}

#[tokio::test]
async fn wasm_bridge_canaries_do_not_leak_into_events_or_logs() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let bridge = wasm_bridge(&harness, default_settings(port));
    let url = url_of(&upstream);
    let sink = log_sink();
    sink.lock().unwrap().clear();

    // A positive call and a refusal, each with its own fictitious canaries
    // in the query, the body and the credentials; the guest also tries to
    // forge the identity with an app header.
    const OK_QUERY: &str = "bridge-canary-query-ok";
    const OK_BODY: &str = "bridge-canary-body-ok";
    const OK_AUTH: &str = "Bearer bridge-canary-auth-ok";
    const BAD_QUERY: &str = "bridge-canary-query-bad";
    const BAD_BODY: &str = "bridge-canary-body-bad";
    const BAD_AUTH: &str = "Bearer bridge-canary-auth-bad";
    const FORGED_ID: &str = "bridge-canary-identity";

    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "POST",
            &format!("{url}/echo?q={OK_QUERY}"),
            &[("authorization", OK_AUTH), ("x-request-id", FORGED_ID)],
            OK_BODY.as_bytes(),
            "wasm-req-canary-ok",
        ),
    )
    .await
    .expect("the canary success answers");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, OK_BODY.as_bytes());

    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "POST",
                &format!("https://10.0.0.7/canary-path?q={BAD_QUERY}"),
                &[("authorization", BAD_AUTH), ("x-request-id", FORGED_ID)],
                BAD_BODY.as_bytes(),
                "wasm-req-canary-bad",
            ),
        )
        .await,
        "the private IP",
    );
    assert_eq!(error, WasmHttpError::Transport);

    // The events (their full serialized form) carry the trusted identity
    // and the host ids only: no query, body, credential or forged text.
    wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-req-canary-ok")
    })
    .await;
    wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-req-canary-bad")
    })
    .await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 2);
    let canaries = [
        OK_QUERY, OK_BODY, OK_AUTH, BAD_QUERY, BAD_BODY, BAD_AUTH, FORGED_ID,
    ];
    for event in &events {
        assert!(
            !event.message.as_deref().unwrap_or("").contains("q="),
            "no query string in the message"
        );
        let json = serde_json::to_string(event).unwrap();
        for canary in canaries {
            assert!(
                !json
                    .to_ascii_lowercase()
                    .contains(&canary.to_ascii_lowercase()),
                "the event must not contain {canary:?}: {json}"
            );
        }
        // The identity is the trusted ctx, not the guest's forged header.
        assert_eq!(event.worker.as_deref(), Some("egress-test"));
        assert_eq!(event.version.as_deref(), Some("1.0.0"));
        assert_eq!(event.namespace.as_deref(), Some("ns"));
        assert_eq!(event.process_id, None);
    }
    let ok_event = events
        .iter()
        .find(|e| e.request_id.as_deref() == Some("wasm-req-canary-ok"))
        .unwrap();
    let bad_event = events
        .iter()
        .find(|e| e.request_id.as_deref() == Some("wasm-req-canary-bad"))
        .unwrap();
    assert_eq!(ok_event.outcome.as_deref(), Some("ok"));
    assert_eq!(bad_event.outcome.as_deref(), Some("blocked"));
    assert_eq!(bad_event.status, Some(403));

    // The log: the guard's lines are there (the capture works), but no
    // canary of any kind is.
    let logs = String::from_utf8_lossy(sink.lock().unwrap().as_slice()).to_string();
    assert!(
        logs.contains("worker.egress"),
        "the guard's worker.egress line must reach the log: {logs}"
    );
    for canary in canaries {
        assert!(
            !logs
                .to_ascii_lowercase()
                .contains(&canary.to_ascii_lowercase()),
            "the log must not contain {canary:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Tests: the WASM bridge size limits (EDG-52 07b2B1) — the request cap
// defense and the response cap as the MIN of the guest's per-call cap and
// the guard's `max_response_bytes`, each attempt exactly one event and one
// metrics sample (the size category is `error`, never `ok` and never the
// concurrency `limit`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wasm_bridge_limits_request_cap_eight_mib_is_defended_before_the_network() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, default_settings(port));

    // The defense is proved on trusted direct input only: the host builds
    // the frame, so an 8 MiB body is the largest the guard may accept.
    // (The WASM runtime's own frames are smaller; nothing here claims a
    // bigger guest frame would be admitted.)
    let exact = vec![0x5Au8; 8 * 1024 * 1024];
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request(
            "POST",
            &format!("{url}/echo"),
            &[],
            &exact,
            "wasm-lim-req-8mib",
        ),
        8 * 1024 * 1024,
    )
    .await
    .expect("a body at the cap is accepted, not refused");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.len(), exact.len());
    // A size plus a byte predicate — never a whole-vector assert_eq (the
    // failure output would be megabytes).
    assert!(
        response.body.iter().all(|&byte| byte == 0x5A),
        "the echo answered the exact 8 MiB"
    );
    let hit = upstream
        .hits_to("/echo")
        .pop()
        .expect("the 8 MiB request reached the upstream");
    assert_eq!(hit.body.len(), 8 * 1024 * 1024);

    // One byte over: refused as InvalidRequest BEFORE the network — no
    // extra dial, no extra hit.
    let over = vec![0x5Au8; 8 * 1024 * 1024 + 1];
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request(
                "POST",
                &format!("{url}/echo"),
                &[],
                &over,
                "wasm-lim-req-8mib-plus1",
            ),
            8 * 1024 * 1024,
        )
        .await,
        "the 8 MiB + 1 request",
    );
    assert_eq!(error, WasmHttpError::InvalidRequest);
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "the over-cap request opened no connection"
    );
    assert_eq!(
        upstream.hits_to("/echo").len(),
        1,
        "the over-cap request never reached the upstream"
    );

    // Two attempts, two events, exactly one sample each: the success is ok,
    // the refusal the guard's own request-cap code.
    wait_event_count(&harness.store, 2).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 2);
    let ok_event = events
        .iter()
        .find(|e| e.request_id.as_deref() == Some("wasm-lim-req-8mib"))
        .expect("the 8 MiB success event");
    assert_eq!(ok_event.outcome.as_deref(), Some("ok"));
    assert_eq!(ok_event.status, Some(200));
    assert_eq!(ok_event.code, None);
    let refusal = events
        .iter()
        .find(|e| e.request_id.as_deref() == Some("wasm-lim-req-8mib-plus1"))
        .expect("the over-cap refusal event");
    assert_eq!(refusal.outcome.as_deref(), Some("blocked"));
    assert_eq!(refusal.code.as_deref(), Some("EGRESS_REQUEST_TOO_LARGE"));
    assert_eq!(refusal.status, Some(413));
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered
            .contains(r#"edger_egress_requests_total{worker="egress-test",outcome="blocked"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_response_bytes_total{worker="egress-test"} 8388608"#),
        "exactly the 8 MiB of the accepted echo: {rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_limits_content_length_cap_applies_the_min_of_guest_and_guard() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, default_settings(port));

    // /ok is a 12-byte Content-Length body ("hello-egress").
    // Guest cap 12: the exact cap is a success with the whole body.
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-lim-cl-guest12"),
        12,
    )
    .await
    .expect("the exact cap admits the whole body");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (200, b"hello-egress" as &[u8])
    );
    assert_eq!(
        wasm_response_header(&response, "content-length"),
        Some("12")
    );
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-cl-guest12")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("ok"));

    // Guest cap 11: the SAME body is a ResponseTooLarge refusal, and the
    // ATTEMPT records exactly one event/sample as an error with the guard's
    // code — never as ok (the take-once report must be the refusal, not the
    // body's premature completion).
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-lim-cl-guest11"),
            11,
        )
        .await,
        "the 11-byte guest cap",
    );
    assert_eq!(error, WasmHttpError::ResponseTooLarge);
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-cl-guest11")
    })
    .await;
    assert_eq!(
        event.outcome.as_deref(),
        Some("error"),
        "the cap refusal is an error, never ok"
    );
    assert_eq!(event.code.as_deref(), Some("EGRESS_RESPONSE_TOO_LARGE"));
    assert_eq!(event.status, Some(502));
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 1"#),
        "the 11-byte attempt added no ok sample: {rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "exactly one sample for the 11-byte attempt: {rendered}"
    );

    // Guest cap 0: the refusal is the same.
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-lim-cl-guest0"),
            0,
        )
        .await,
        "the zero guest cap",
    );
    assert_eq!(error, WasmHttpError::ResponseTooLarge);
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-cl-guest0")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(event.code.as_deref(), Some("EGRESS_RESPONSE_TOO_LARGE"));

    // The MIN is real: the GUARD cap alone gives the same results with a
    // large guest cap.
    let bridge = wasm_bridge(
        &harness,
        settings(&[443, port], 5_000, 10_000, 300_000, 300_000, 12, 8),
    );
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-lim-cl-guard12"),
        WASM_BODY_LIMIT,
    )
    .await
    .expect("the guard cap 12 admits the 12-byte body");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (200, b"hello-egress" as &[u8])
    );
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-cl-guard12")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("ok"));

    for (guard_cap, request_id) in [(11, "wasm-lim-cl-guard11"), (0, "wasm-lim-cl-guard0")] {
        let bridge = wasm_bridge(
            &harness,
            settings(&[443, port], 5_000, 10_000, 300_000, 300_000, guard_cap, 8),
        );
        let error = wasm_refusal(
            wasm_fetch_capped(
                bridge.clone(),
                wasm_request("GET", &format!("{url}/ok"), &[], &[], request_id),
                WASM_BODY_LIMIT,
            )
            .await,
            "the guard cap below the body",
        );
        assert_eq!(error, WasmHttpError::ResponseTooLarge);
        let event = wait_event(&harness.store, |e| {
            e.request_id.as_deref() == Some(request_id)
        })
        .await;
        assert_eq!(event.outcome.as_deref(), Some("error"));
        assert_eq!(event.code.as_deref(), Some("EGRESS_RESPONSE_TOO_LARGE"));
    }

    // A zero cap admits exactly one body: the empty one (200, zero bytes).
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/empty"),
            &[],
            &[],
            "wasm-lim-empty-guest0",
        ),
        0,
    )
    .await
    .expect("the empty body is the only one a zero guest cap admits");
    assert_eq!((response.status, response.body.len()), (200, 0));
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-empty-guest0")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("ok"));
    assert_eq!(event.status, Some(200));

    // ... and the same under a zero GUARD cap with a large guest cap.
    let bridge = wasm_bridge(
        &harness,
        settings(&[443, port], 5_000, 10_000, 300_000, 300_000, 0, 8),
    );
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/empty"),
            &[],
            &[],
            "wasm-lim-empty-guard0",
        ),
        WASM_BODY_LIMIT,
    )
    .await
    .expect("the empty body is the only one a zero guard cap admits");
    assert_eq!((response.status, response.body.len()), (200, 0));
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-empty-guard0")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("ok"));

    // Eight attempts, exactly one event and one sample each: four ok (the
    // two exact caps and the two empty bodies) and four error. A cap
    // refusal is an error, never ok and never the concurrency `limit`; a
    // refusal carries no body, so a partial response can never be a
    // success.
    wait_event_count(&harness.store, 8).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 8);
    for event in &events {
        assert_ne!(event.outcome.as_deref(), Some("limit"));
    }
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 4"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 4"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_response_bytes_total{worker="egress-test"} 24"#),
        "12 + 12 bytes: the refusals handed out nothing: {rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_limits_chunked_eof_and_stream_bodies_cut_at_the_cap_with_one_error_event() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(ScriptedResolver::none(), true, default_settings(port)).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, default_settings(port));

    // /chunked is a 12-byte chunked body: the exact cap is a clean success
    // to the end (the guard re-frames it, so no Content-Length is kept).
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/chunked"),
            &[],
            &[],
            "wasm-lim-chunked-cap12",
        ),
        12,
    )
    .await
    .expect("the exact cap admits the whole chunked body");
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), b"chunked-body" as &[u8]);
    assert!(wasm_response_header(&response, "content-length").is_none());
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-chunked-cap12")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("ok"));

    // One byte under: a ResponseTooLarge cut, ONE error event with the size
    // reason and the bytes handed out — no partial success (the refusal
    // carries no body at all).
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/chunked"),
                &[],
                &[],
                "wasm-lim-chunked-cap11",
            ),
            11,
        )
        .await,
        "the 11-byte guest cap on the chunked body",
    );
    assert_eq!(error, WasmHttpError::ResponseTooLarge);
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-chunked-cap11")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(event.code, None, "a post-head cut carries no guard code");
    assert_eq!(event.status, Some(200));
    assert!(
        event
            .message
            .as_deref()
            .unwrap()
            .contains("reason=response_size_limit"),
        "{:?}",
        event.message
    );
    assert!(event.message.as_deref().unwrap().contains("bytes=11"));

    // /eof is a close-delimited 8-byte body: the same semantics.
    let response = wasm_fetch_capped(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/eof"), &[], &[], "wasm-lim-eof-cap8"),
        8,
    )
    .await
    .expect("the exact cap admits the whole close-delimited body");
    assert_eq!(response.body.as_ref(), b"eof-body" as &[u8]);
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request("GET", &format!("{url}/eof"), &[], &[], "wasm-lim-eof-cap7"),
            7,
        )
        .await,
        "the 7-byte guest cap on the close-delimited body",
    );
    assert_eq!(error, WasmHttpError::ResponseTooLarge);
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-eof-cap7")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert!(event.message.as_deref().unwrap().contains("bytes=7"));

    // The GUARD cap alone cuts the same way with a large guest cap (the min
    // is not the guest cap alone).
    for (path, cap, request_id) in [
        ("/chunked", 11u64, "wasm-lim-guard-chunked11"),
        ("/eof", 7, "wasm-lim-guard-eof7"),
    ] {
        let bridge = wasm_bridge(
            &harness,
            settings(&[443, port], 5_000, 10_000, 300_000, 300_000, cap, 8),
        );
        let error = wasm_refusal(
            wasm_fetch_capped(
                bridge.clone(),
                wasm_request("GET", &format!("{url}{path}"), &[], &[], request_id),
                WASM_BODY_LIMIT,
            )
            .await,
            "the guard cap below the body",
        );
        assert_eq!(error, WasmHttpError::ResponseTooLarge);
        let event = wait_event(&harness.store, |e| {
            e.request_id.as_deref() == Some(request_id)
        })
        .await;
        assert_eq!(event.outcome.as_deref(), Some("error"));
        assert!(event
            .message
            .as_deref()
            .unwrap()
            .contains(&format!("bytes={cap}")));
    }

    // /streambig is a 300 KiB close-delimited body: it crosses many frames
    // and is refused at the cap without a partial success.
    let error = wasm_refusal(
        wasm_fetch_capped(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/streambig"),
                &[],
                &[],
                "wasm-lim-streambig-cap100k",
            ),
            100 * 1024,
        )
        .await,
        "the 100 KiB guest cap on the 300 KiB body",
    );
    assert_eq!(error, WasmHttpError::ResponseTooLarge);
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lim-streambig-cap100k")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert!(event.message.as_deref().unwrap().contains("bytes=102400"));

    // Seven attempts, exactly one event and one sample each: two ok (the
    // exact caps) and five error (the size category is error, not the
    // concurrency limit and not ok).
    wait_event_count(&harness.store, 7).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 7);
    for event in &events {
        assert_ne!(event.outcome.as_deref(), Some("limit"));
    }
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 2"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 5"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_response_bytes_total{worker="egress-test"} 102456"#),
        "12 + 11 + 8 + 7 + 11 + 7 + 102400 bytes: {rendered}"
    );
}

// ---------------------------------------------------------------------------
// Tests: the WASM bridge lifecycle (EDG-52 07b2B2) — the temporal cuts and
// the stream drop over the bridge, the connect/headers budgets on a silent
// TLS peer, the (worker, version) slot shared with the Deno socket path, and
// the pre-head cancellation of a bridge call. The same guard, the same real
// TLS upstream and the real `EgressWasmBridge` trait; every attempt records
// exactly one event and one metrics sample, with the host request id and
// `process_id: None`.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wasm_bridge_lifecycle_temporal_cuts_and_stream_drop_are_transport_errors_with_one_event_each(
) {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // ONE slot per (worker, version): the harness's serve and every bridge
    // share the same semaphore, so a /ok after each cut proves the slot
    // came back.
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, port],
            5_000,
            10_000,
            300_000,
            300_000,
            1024 * 1024,
            1,
        ),
    )
    .await;
    let url = url_of(&upstream);

    // Each subcase shortens EXACTLY ONE budget; every other one stays long
    // so it cannot mask the cause. The pre-head refusal keeps the guard's
    // EGRESS_TIMEOUT code; the post-head cuts have no code.
    for (request_id, path, settings, outcome, code, status, reason) in [
        (
            "wasm-lc-slow-head",
            "/slow-head",
            // headers 150 ms is the only short budget (connect 5 s, idle
            // and total 5 min): the pre-head refusal.
            settings(&[443, port], 5_000, 150, 300_000, 300_000, 1024 * 1024, 1),
            "timeout",
            Some("EGRESS_TIMEOUT"),
            504,
            None,
        ),
        (
            "wasm-lc-stall",
            "/stall",
            // idle 150 ms is the only short budget: the post-head idle cut.
            settings(&[443, port], 5_000, 10_000, 150, 300_000, 1024 * 1024, 1),
            "timeout",
            None,
            200,
            Some("reason=idle_timeout"),
        ),
        (
            "wasm-lc-cl-stall",
            "/cl-stall",
            // a Content-Length body that goes silent after 5 of 100 bytes.
            settings(&[443, port], 5_000, 10_000, 150, 300_000, 1024 * 1024, 1),
            "timeout",
            None,
            200,
            Some("reason=idle_timeout"),
        ),
        (
            "wasm-lc-steady",
            "/steady",
            // total 300 ms is the only short budget: the trickle (2 KiB /
            // 50 ms) never trips the idle one (1 s).
            settings(&[443, port], 5_000, 10_000, 1_000, 300, 1024 * 1024, 1),
            "timeout",
            None,
            200,
            Some("reason=total_timeout"),
        ),
        (
            "wasm-lc-drop",
            "/drop",
            // a long idle and total: the abrupt connection cut, not a
            // budget, is the cause.
            settings(
                &[443, port],
                5_000,
                10_000,
                300_000,
                300_000,
                1024 * 1024,
                1,
            ),
            "error",
            None,
            200,
            Some("reason=upstream_stream_error"),
        ),
    ] {
        let bridge = wasm_bridge(&harness, settings);
        // A cut or a pre-head timeout is never a normal response: no
        // partial status or body is a success.
        let error = wasm_refusal(
            wasm_fetch(
                bridge.clone(),
                wasm_request("GET", &format!("{url}{path}"), &[], &[], request_id),
            )
            .await,
            "the cut",
        );
        assert_eq!(error, WasmHttpError::Transport, "{path}");
        let event = wait_event(&harness.store, |e| {
            e.request_id.as_deref() == Some(request_id)
        })
        .await;
        assert_eq!(event.process_id, None, "the WASM path has no process id");
        assert_eq!(event.outcome.as_deref(), Some(outcome), "{path}");
        assert_eq!(event.code.as_deref(), code, "{path}");
        assert_eq!(event.status, Some(status), "{path}");
        if let Some(needle) = reason {
            assert!(
                event.message.as_deref().unwrap().contains(needle),
                "{path}: {}",
                event.message.as_deref().unwrap()
            );
        }
        // The slot is back after every cut: a /ok through the same bridge.
        let response = wasm_fetch(
            bridge,
            wasm_request(
                "GET",
                &format!("{url}/ok"),
                &[],
                &[],
                &format!("{request_id}-ok"),
            ),
        )
        .await
        .expect("the cut released the slot");
        assert_eq!(response.status, 200, "{path}: the slot was released");
    }

    // Five cuts and five recoveries: ten events, one per attempt, and the
    // metrics agree (no double count, no ok for a cut).
    wait_event_count(&harness.store, 10).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 10);
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered
            .contains(r#"edger_egress_requests_total{worker="egress-test",outcome="timeout"} 4"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 5"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_lifecycle_silent_tls_peer_bounds_connect_and_headers_over_the_bridge() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let harness = spawn_guard(
        ScriptedResolver::none(),
        true,
        settings(
            &[443, port],
            5_000,
            10_000,
            300_000,
            300_000,
            1024 * 1024,
            1,
        ),
    )
    .await;

    // A: the CONNECT budget (200 ms) is the shortest: it bounds TCP + TLS
    // against the silent peer even though the headers budget (10 s) is far
    // longer. (A slow DNS is not the connect proof: a name would resolve
    // under the total deadline only.)
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_port = silent.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = silent.accept().await.unwrap();
        let mut bytes = [0u8; 4096];
        while matches!(socket.read(&mut bytes).await, Ok(n) if n > 0) {}
    });
    let bridge = wasm_bridge(
        &harness,
        settings(
            &[443, silent_port],
            200,
            10_000,
            300_000,
            300_000,
            1024 * 1024,
            1,
        ),
    );
    let started = std::time::Instant::now();
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("https://127.0.0.1:{silent_port}/"),
                &[],
                &[],
                "wasm-lc-silent-connect",
            ),
        )
        .await,
        "the silent TLS peer",
    );
    let elapsed = started.elapsed();
    assert_eq!(error, WasmHttpError::Transport);
    assert!(
        elapsed < Duration::from_millis(1_000),
        "the connect budget (200 ms) bounded the exchange, took {elapsed:?}"
    );
    within("the silent peer A to see the close", peer)
        .await
        .unwrap();
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lc-silent-connect")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("timeout"));
    assert_eq!(event.code.as_deref(), Some("EGRESS_TIMEOUT"));
    assert_eq!(event.status, Some(504));
    assert_eq!(event.process_id, None);

    // B: the HEADERS budget (100 ms) is shorter than the connect one (600
    // ms) and bounds the pre-head exchange too (the same silent-peer shape
    // as `head_budget_bounds_a_silent_tls_peer`, through the bridge).
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_port = silent.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = silent.accept().await.unwrap();
        let mut bytes = [0u8; 4096];
        while matches!(socket.read(&mut bytes).await, Ok(n) if n > 0) {}
    });
    let bridge = wasm_bridge(
        &harness,
        settings(&[443, silent_port], 600, 100, 1_000, 2_000, 1024, 1),
    );
    let started = std::time::Instant::now();
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("https://127.0.0.1:{silent_port}/"),
                &[],
                &[],
                "wasm-lc-silent-headers",
            ),
        )
        .await,
        "the silent TLS peer",
    );
    let elapsed = started.elapsed();
    assert_eq!(error, WasmHttpError::Transport);
    assert!(
        elapsed < Duration::from_millis(400),
        "the head budget (100 ms) bounded the exchange, took {elapsed:?}"
    );
    within("the silent peer B to see the close", peer)
        .await
        .unwrap();
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lc-silent-headers")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("timeout"));
    assert_eq!(event.code.as_deref(), Some("EGRESS_TIMEOUT"));
    assert_eq!(event.status, Some(504));

    // The slot survived both cuts: the real upstream still answers.
    let recover = wasm_bridge(
        &harness,
        settings(
            &[443, port],
            5_000,
            10_000,
            300_000,
            300_000,
            1024 * 1024,
            1,
        ),
    );
    let response = wasm_fetch(
        recover,
        wasm_request(
            "GET",
            &format!("https://127.0.0.1:{port}/ok"),
            &[],
            &[],
            "wasm-lc-silent-recover",
        ),
    )
    .await
    .expect("the slot is free after the cuts");
    assert_eq!(response.status, 200);

    // Three attempts, three events, no double count.
    wait_event_count(&harness.store, 3).await;
}

#[tokio::test]
async fn wasm_bridge_lifecycle_shares_the_version_slot_with_the_deno_socket_path() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // ONE slot per (worker, version): the harness's serve (the Deno socket
    // path) and every bridge share the same semaphore — no per-bridge
    // semaphore.
    // A short head budget (500 ms): with the long idle/total budgets
    // (300 s) the explicit poll below can tell a future waiting on the head
    // from one waiting on the body (the head deadline is past by then, the
    // body budgets are not).
    let shared = settings(&[443, port], 5_000, 500, 300_000, 300_000, 1024 * 1024, 1);
    let harness = spawn_guard(ScriptedResolver::none(), true, shared.clone()).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, shared);

    // The Deno socket path holds the only slot on /hold (the same
    // protocol/socket a Deno process would use — no Deno is executed).
    let hold_path = harness.sock_path.clone();
    let hold_url = format!("{url}/hold");
    let deno_hold = tokio::spawn(async move { call_path(&hold_path, Call::get(hold_url)).await });
    within(
        "the hold to reach the upstream",
        upstream.hold_started.notified(),
    )
    .await;

    // The bridge's /ok is refused by the SAME slot: immediately (no queue),
    // nothing dialed, nothing hit.
    let started = std::time::Instant::now();
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/ok"),
                &[],
                &[],
                "wasm-lc-share-bridge-ok",
            ),
        )
        .await,
        "the bridge /ok while the socket path holds the slot",
    );
    assert_eq!(error, WasmHttpError::Transport);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "no queue: the refusal is immediate"
    );
    assert_eq!(
        upstream.accepts.load(Ordering::SeqCst),
        1,
        "the refusal dialed nothing"
    );
    assert!(
        upstream.hits_to("/ok").is_empty(),
        "the refused call never reached the upstream"
    );
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lc-share-bridge-ok")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("limit"));
    assert_eq!(event.code.as_deref(), Some("EGRESS_LIMIT"));
    assert_eq!(event.status, Some(429));
    assert_eq!(event.process_id, None, "the WASM path has no process id");
    // The identity is the host-trusted ctx, never a guest header.
    assert_eq!(event.worker.as_deref(), Some("egress-test"));
    assert_eq!(event.version.as_deref(), Some("1.0.0"));
    assert_eq!(event.namespace.as_deref(), Some("ns"));

    // Release the hold: it completes.
    upstream.hold_release.notify_one();
    let hold_reply = within("the hold to finish", deno_hold).await.unwrap();
    assert_eq!(hold_reply.status, 200);
    assert_eq!(hold_reply.body, b"Z");

    // The bridge now holds the slot on /hold. The fetch is the test's OWNED
    // future (pinned, not spawned yet): it is driven until the upstream
    // confirms the request is parked there, so the later abort cannot race
    // the head read.
    let hold_url = format!("{url}/hold");
    let held = bridge.clone();
    let mut fetch_owned = Box::pin(wasm_fetch(
        held,
        wasm_request("GET", &hold_url, &[], &[], "wasm-lc-share-bridge-hold"),
    ));
    within("the bridge hold to reach the upstream", async {
        tokio::select! {
            _ = &mut fetch_owned => {
                panic!("the bridge hold answered before the upstream parked it")
            }
            _ = upstream.hold_started.notified() => {}
        }
    })
    .await;

    // Barrier head -> body: the 500 ms head deadline (running since the hop
    // start, before the head was flushed) is now past — 600 ms after
    // hold_started. A future still waiting on TCP/TLS/head would have
    // completed with the timeout refusal; with the long idle/total budgets
    // (300 s) the only remaining phase is the /hold body. One EXPLICIT poll
    // (a sleep or an is_finished would not prove the phase) must find the
    // future Pending.
    tokio::time::sleep(Duration::from_millis(600)).await;
    within(
        "the single explicit poll of the parked future",
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(fetch_owned.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        }),
    )
    .await;

    // Only now is that same polled future moved into its own owned
    // JoinHandle.
    let bridge_hold = tokio::spawn(fetch_owned);

    // The Deno socket path's /ok is refused by the bridge's call too.
    let resp = call(&harness, Call::get(format!("{url}/ok"))).await;
    assert_eq!(resp.status, 429);
    assert_eq!(resp.egress_code(), Some("EGRESS_LIMIT"));
    let event = wait_event(&harness.store, |e| {
        e.code.as_deref() == Some("EGRESS_LIMIT") && e.process_id.as_deref() == Some("proc-1")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("limit"));
    assert_eq!(
        event.request_id, None,
        "the Deno socket path has no host request id"
    );

    // Abort ONLY the bridge's /hold (its body is still waiting on the
    // parked byte): the explicit poll above proved the guard already read
    // the head, so the abort is post-head — the cancellation is reported
    // once, with the head's status, the host request id, no process id and
    // no code.
    bridge_hold.abort();
    let cancelled = match within("the aborted bridge hold to end", bridge_hold).await {
        Ok(_) => panic!("the aborted bridge hold must be cancelled, not answer"),
        Err(join_err) => join_err,
    };
    assert!(cancelled.is_cancelled());
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lc-share-bridge-hold")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(
        event.status,
        Some(200),
        "the abort is post-head: the head's status"
    );
    assert_eq!(event.code, None);
    assert_eq!(event.process_id, None);
    assert_eq!(event.worker.as_deref(), Some("egress-test"));
    let message = event.message.unwrap();
    assert!(message.contains("worker_disconnected"), "{message}");
    assert!(message.contains("host=127.0.0.1"), "{message}");
    // Let the upstream's parked /hold task drain (its connection is gone).
    upstream.hold_release.notify_one();

    // No duplication after the abort settles.
    tokio::task::yield_now().await;
    let reported = egress_events(&harness.store)
        .iter()
        .filter(|e| e.request_id.as_deref() == Some("wasm-lc-share-bridge-hold"))
        .count();
    assert_eq!(reported, 1, "the cancellation is reported exactly once");

    // The slot is back: the guard's /ok works again (an empty request id is
    // `None` in the event, like the Deno path's absence).
    let response = wasm_fetch(
        bridge,
        wasm_request("GET", &format!("{url}/ok"), &[], &[], ""),
    )
    .await
    .expect("the slot is free after the aborted hold");
    assert_eq!(response.status, 200);
    let event = wait_event(&harness.store, |e| {
        e.request_id.is_none() && e.process_id.is_none() && e.outcome.as_deref() == Some("ok")
    })
    .await;
    assert_eq!(event.status, Some(200));

    // Five attempts, one event and one sample each: two ok, two limit,
    // one error (the cancellation).
    wait_event_count(&harness.store, 5).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 5);
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 2"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="limit"} 2"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "{rendered}"
    );
}

#[tokio::test]
async fn wasm_bridge_lifecycle_cancellation_before_the_head_is_reported_once() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    let entered = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let resolver = Arc::new(WaitingResolver {
        entered: entered.clone(),
        released: released.clone(),
    });
    let cfg = settings(
        &[443, port],
        5_000,
        10_000,
        300_000,
        300_000,
        1024 * 1024,
        1,
    );
    let harness = spawn_guard(resolver, true, cfg.clone()).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, cfg);

    // The bridge's fetch is admitted (the slot) and parks inside the DNS
    // resolution; aborting the OWNED task drops the call there, before the
    // head.
    let held = bridge.clone();
    let fetch = tokio::spawn(async move {
        wasm_fetch(
            held,
            wasm_request(
                "GET",
                &format!("https://rebind.test:{port}/ok"),
                &[],
                &[],
                "wasm-lc-cancel",
            ),
        )
        .await
    });
    within("the resolver to be entered", entered.notified()).await;
    fetch.abort();
    let cancelled = match within("the aborted fetch to end", fetch).await {
        Ok(_) => panic!("the aborted fetch must be cancelled, not answer"),
        Err(join_err) => join_err,
    };
    assert!(cancelled.is_cancelled());

    // The cancelled call is ONE error event with the reason, the host
    // request id, no status and no code, and no process id.
    let event = wait_event(&harness.store, |e| {
        e.request_id.as_deref() == Some("wasm-lc-cancel")
    })
    .await;
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(event.code, None);
    assert_eq!(event.status, None);
    assert_eq!(event.process_id, None);
    assert_eq!(event.worker.as_deref(), Some("egress-test"));
    assert_eq!(event.version.as_deref(), Some("1.0.0"));
    assert_eq!(event.namespace.as_deref(), Some("ns"));
    let message = event.message.unwrap();
    assert!(message.contains("worker_disconnected"), "{message}");
    assert!(message.contains("host=rebind.test"), "{message}");

    // Release the resolver for the later call and confirm the slot is free.
    released.notify_waiters();
    let response = wasm_fetch(
        bridge,
        wasm_request(
            "GET",
            &format!("{url}/ok"),
            &[],
            &[],
            "wasm-lc-cancel-after",
        ),
    )
    .await
    .expect("the slot is free after the cancellation");
    assert_eq!(response.status, 200);

    // Two events, no duplicate of the cancellation.
    wait_event_count(&harness.store, 2).await;
    let events = egress_events(&harness.store);
    assert_eq!(events.len(), 2);
    let cancels = events
        .iter()
        .filter(|e| {
            e.message
                .as_deref()
                .is_some_and(|m| m.contains("worker_disconnected"))
        })
        .count();
    assert_eq!(cancels, 1, "the cancellation is reported exactly once");
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 1"#),
        "{rendered}"
    );
}

// ---------------------------------------------------------------------------
// Tests: the WASM bridge non-text response headers (EDG-52 07b P2) — a
// response header that is valid HTTP (obs-text) but not text must come back
// to the guest as the static transport error, and its one event must be the
// error (never `ok`, never the concurrency `limit`, never the worker
// going away), with the conversion reason and the slot released
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wasm_bridge_non_text_response_headers_are_one_transport_error() {
    let upstream = spawn_upstream().await;
    let port = upstream.addr.port();
    // maxConcurrent 1: the error must release the slot, not leak it.
    let cfg = settings(
        &[443, port],
        5_000,
        10_000,
        300_000,
        300_000,
        1024 * 1024,
        1,
    );
    let harness = spawn_guard(ScriptedResolver::none(), true, cfg.clone()).await;
    let url = url_of(&upstream);
    let bridge = wasm_bridge(&harness, cfg);
    // The raw obs-text value the upstream sends (a 0x80 byte: valid
    // HTTP, not UTF-8).
    let obs_value: &[u8] = b"fixture-header-canary-\x80";

    // CONTROL (the Deno socket path): the SAME upstream answer is a
    // normal response — 200, an empty body, no read error — and the raw
    // header value survives as EXACT bytes (hyper keeps the obs-text;
    // only the WASM to_str conversion is not text).
    let reply = call(&harness, Call::get(format!("{url}/obs-empty"))).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.is_empty());
    assert!(reply.error.is_none());
    assert_eq!(
        reply.headers.get("x-obs").map(|value| value.as_bytes()),
        Some(obs_value),
        "the socket path forwards the raw obs-text value"
    );

    // POSITIVE (the bridge): the plain ASCII /empty still passes.
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request(
            "GET",
            &format!("{url}/empty"),
            &[],
            &[],
            "wasm-obs-empty-ascii",
        ),
    )
    .await
    .expect("the ASCII empty body passes the bridge");
    assert_eq!((response.status, response.body.len()), (200, 0));

    // NEGATIVE (the bridge): the non-text header is the STATIC transport
    // error class — never the raw bytes, never a normal response.
    let error = wasm_refusal(
        wasm_fetch(
            bridge.clone(),
            wasm_request(
                "GET",
                &format!("{url}/obs-empty"),
                &[],
                &[],
                "wasm-obs-raw-80",
            ),
        )
        .await,
        "the non-text response header",
    );
    assert_eq!(error, WasmHttpError::Transport);

    // EXACTLY one event for that request id (the control call, the empty
    // body and this one have each reported): the error with the
    // conversion reason, the seen status, no guard code, no process id
    // (the WASM path), zero bytes handed out.
    wait_event_count(&harness.store, 3).await;
    let obs_events: Vec<_> = egress_events(&harness.store)
        .into_iter()
        .filter(|event| event.request_id.as_deref() == Some("wasm-obs-raw-80"))
        .collect();
    assert_eq!(
        obs_events.len(),
        1,
        "exactly one event for the failed call: {obs_events:?}"
    );
    let event = &obs_events[0];
    assert_eq!(event.outcome.as_deref(), Some("error"));
    assert_eq!(event.status, Some(200));
    assert_eq!(event.code, None);
    assert_eq!(event.process_id, None);
    let message = event.message.as_deref().unwrap().to_string();
    assert!(
        message.contains("reason=invalid_response_headers"),
        "{message}"
    );
    assert!(message.contains("bytes=0"), "{message}");

    // The error path and the event carry no header name, no value byte
    // and no lossy form of the 0x80 (U+FFFD): not in the event's
    // serialized form, not in the message, not in the log.
    let json = serde_json::to_string(event).unwrap();
    for needle in ["fixture-header-canary", "x-obs"] {
        assert!(
            !json.contains(needle),
            "the event must not contain {needle:?}: {json}"
        );
    }
    assert!(
        !json.contains('\u{fffd}'),
        "the event must not leak U+FFFD: {json}"
    );
    assert!(!message.contains("x-obs"), "{message}");
    let logs = String::from_utf8_lossy(log_sink().lock().unwrap().as_slice()).to_string();
    assert!(
        !logs.to_ascii_lowercase().contains("fixture-header-canary"),
        "the log must not contain the header canary"
    );

    // The slot is RECOVERED: the next positive call under maxConcurrent 1
    // is admitted (the error released the permit; it did not leak it).
    let response = wasm_fetch(
        bridge.clone(),
        wasm_request("GET", &format!("{url}/ok"), &[], &[], "wasm-obs-ok-after"),
    )
    .await
    .expect("the slot is released by the error");
    assert_eq!(
        (response.status, response.body.as_ref()),
        (200, b"hello-egress" as &[u8])
    );

    // Four attempts (the socket control, the bridge empty, the bridge
    // obs-error and the recovery): three ok and one error, and only the
    // /ok 12 bytes were handed out.
    wait_event_count(&harness.store, 4).await;
    let rendered = egress_metrics_prometheus(harness.guard.metrics());
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="ok"} 3"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_requests_total{worker="egress-test",outcome="error"} 1"#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"edger_egress_response_bytes_total{worker="egress-test"} 12"#),
        "{rendered}"
    );
}
