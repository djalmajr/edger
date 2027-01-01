//! Tests for `admin_cli` against a fake server that records requests.
//! The oracle is the request the server saw (method, target, headers, body)
//! and the exit code, never a copy of the builder.

use std::collections::VecDeque;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::admin_cli::{execute, percent_encode, StdinSource, COMMANDS};

const CREDENTIAL: &str = "unit-root-secret";

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

enum Reply {
    Json(u16, String),
    Truncated {
        declared: usize,
        sent: Vec<u8>,
    },
    /// The connection ends before the head does.
    CutHead,
    Redirect {
        location: String,
    },
    Raw(u16, Vec<u8>, &'static str),
}

struct FakeServer {
    base: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
}

impl FakeServer {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let (recorded2, replies2) = (recorded.clone(), replies.clone());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                handle(stream, recorded2.clone(), replies2.clone()).await;
            }
        });
        Self { base, recorded }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }
}

async fn handle(
    mut stream: TcpStream,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name.to_string(), value));
        }
    }
    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    recorded.lock().unwrap().push(Recorded {
        method,
        target,
        headers,
        body,
    });
    let reply = replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(Reply::Json(200, "{\"ok\":true}".to_string()));
    match reply {
        Reply::Json(status, text) => {
            let response = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Reply::Truncated { declared, sent } => {
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/zip\r\ncontent-length: {declared}\r\nconnection: close\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(&sent).await;
            // Drop the stream: the client must see the cut, not success.
        }
        Reply::CutHead => {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/zip\r\n")
                .await;
        }
        Reply::Redirect { location } => {
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Reply::Raw(status, body, content_type) => {
            let response = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            // Send in small pieces so a streaming reader sees more than one chunk.
            for piece in body.chunks(64) {
                let _ = stream.write_all(piece).await;
            }
        }
    }
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

async fn run(server: &FakeServer, words: &[&str], stdin: &[u8]) -> (ExitCode, String, String) {
    run_with(
        server,
        words,
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(stdin.to_vec()),
    )
    .await
}

async fn run_with(
    server: &FakeServer,
    words: &[&str],
    credential: Option<String>,
    stdin: &StdinSource,
) -> (ExitCode, String, String) {
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(words),
        &server.base,
        credential,
        stdin,
        &mut out,
        &mut err,
    )
    .await;
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

async fn run_bytes(
    server: &FakeServer,
    words: &[&str],
    stdin: &[u8],
) -> (ExitCode, Vec<u8>, Vec<u8>) {
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(words),
        &server.base,
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(stdin.to_vec()),
        &mut out,
        &mut err,
    )
    .await;
    (code, out, err)
}

struct FailWriter;
impl std::io::Write for FailWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("disk full"))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BrokenPipeWriter;
impl std::io::Write for BrokenPipeWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "pipe closed",
        ))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn header<'a>(request: &'a Recorded, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn is(code: ExitCode, expected: i32) -> bool {
    match (code, expected) {
        (ExitCode::SUCCESS, 0) => true,
        (ExitCode::FAILURE, 1) => true,
        _ => {
            // ExitCode::from(2) is neither SUCCESS nor FAILURE; accept it
            // only for the usage-error expectation.
            expected == 2 && !matches!(code, ExitCode::SUCCESS | ExitCode::FAILURE)
        }
    }
}

#[test]
fn percent_encode_escapes_every_non_unreserved_byte() {
    assert_eq!(percent_encode("@scope/app"), "%40scope%2Fapp");
    assert_eq!(percent_encode("../x"), "..%2Fx");
    assert_eq!(percent_encode("a b?c#d%e"), "a%20b%3Fc%23d%25e");
    assert_eq!(percent_encode("ok-1.2_3~"), "ok-1.2_3~");
}

#[tokio::test]
async fn workers_enable_percent_encodes_the_name() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"enabled\"}".into())]).await;
    let (code, _, _) = run(&server, &["workers", "enable", "../x"], &[]).await;
    assert!(is(code, 0), "{code:?}");
    let request = &server.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/api/admin/workers/..%2Fx/enable");
    assert_eq!(
        header(request, "authorization"),
        Some("Bearer unit-root-secret")
    );
}

#[tokio::test]
async fn workers_list_prints_a_table_with_the_credential() {
    let server = FakeServer::start(vec![Reply::Json(
        200,
        "{\"workers\":[{\"name\":\"hello\",\"version\":\"1.0.0\",\"status\":\"enabled\",\"kind\":\"FetchHandler\",\"origin\":\"User\",\"visibility\":\"Public\"}]}".into(),
    )])
    .await;
    let (code, out, _) = run(&server, &["workers", "list"], &[]).await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("GET", "/api/admin/workers")
    );
    assert!(out.starts_with("name   version"), "{out}");
    assert!(out.contains("hello") && out.contains("1.0.0") && out.contains("enabled"));
    assert!(!out.contains(CREDENTIAL));
}

#[tokio::test]
async fn promote_recycle_and_health_send_version_as_query() {
    let server = FakeServer::start(vec![
        Reply::Json(200, "{\"status\":\"promoted\"}".into()),
        Reply::Json(200, "{\"recycled\":1}".into()),
        Reply::Json(200, "{\"healthy\":true}".into()),
    ])
    .await;
    assert!(is(
        run(&server, &["workers", "promote", "app", "2.0.0"], &[])
            .await
            .0,
        0
    ));
    assert!(is(
        run(&server, &["workers", "recycle", "app", "2.0.0"], &[])
            .await
            .0,
        0
    ));
    assert!(is(
        run(&server, &["workers", "health", "app", "2.0.0"], &[])
            .await
            .0,
        0
    ));
    let requests = server.requests();
    assert_eq!(
        requests[0].target,
        "/api/admin/workers/app/promote?version=2.0.0"
    );
    assert_eq!(
        requests[1].target,
        "/api/admin/workers/app/recycle?version=2.0.0"
    );
    assert_eq!(
        requests[2].target,
        "/api/admin/workers/app/health-check?version=2.0.0"
    );
}

#[tokio::test]
async fn destructive_without_yes_sends_no_request() {
    let server = FakeServer::start(vec![]).await;
    for words in [
        &["workers", "delete", "app", "--all-versions"][..],
        &["secrets", "delete", "app", "TOKEN"][..],
        &["keys", "revoke", "7"][..],
        &["keys", "rotate", "7"][..],
        &["keys", "delete", "7"][..],
        &["data", "delete", "app"][..],
    ] {
        let (code, _, err) = run(&server, words, &[]).await;
        assert!(is(code, 2), "{words:?} -> {code:?} {err}");
        assert!(err.contains("--yes"), "{err}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn workers_delete_with_yes_and_version() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"deleted\"}".into())]).await;
    let (code, _, _) = run(
        &server,
        &["workers", "delete", "app", "--version", "1.0.0", "--yes"],
        &[],
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(request.method, "DELETE");
    assert_eq!(request.target, "/api/admin/workers/app?version=1.0.0");
}

#[tokio::test]
async fn secrets_set_reads_only_stdin_and_strips_one_newline() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"written\"}".into())]).await;
    let (code, _, _) = run(&server, &["secrets", "set", "app", "TOKEN"], b"abc\n").await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(request.method, "PUT");
    assert_eq!(request.target, "/api/admin/workers/app/secrets/TOKEN");
    assert_eq!(request.body, br#"{"value":"abc"}"#);
}

#[tokio::test]
async fn secrets_set_empty_value_is_usage_before_any_request() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, _) = run(&server, &["secrets", "set", "app", "TOKEN"], b"\n").await;
    assert!(is(code, 2));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn secrets_set_extra_argument_does_not_repeat_the_value() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, err) = run(
        &server,
        &["secrets", "set", "app", "TOKEN", "supersecretvalue"],
        b"x",
    )
    .await;
    assert!(is(code, 2));
    assert!(!err.contains("supersecretvalue"), "{err}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn keys_create_sends_name_and_permissions() {
    let server = FakeServer::start(vec![Reply::Json(201, "{\"key\":{}}".into())]).await;
    let (code, _, _) = run(
        &server,
        &[
            "keys",
            "create",
            "ops",
            "--permissions",
            "workers:read,keys:manage",
            "--rate-per-minute",
            "60",
            "--rate-burst",
            "5",
        ],
        &[],
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/api/admin/keys")
    );
    assert_eq!(
        request.body,
        br#"{"name":"ops","permissions":["workers:read","keys:manage"],"rateLimit":{"burst":5,"perMinute":60}}"#
    );
}

#[tokio::test]
async fn database_create_sends_quota_bytes() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"database\":{}}".into())]).await;
    let (code, _, _) = run(
        &server,
        &["database", "create", "app", "--quota-bytes", "16777216"],
        &[],
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(request.method, "PUT");
    assert_eq!(request.body, br#"{"quotaBytes":16777216}"#);
}

#[tokio::test]
async fn data_delete_sends_confirm_query() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"ok\":true}".into())]).await;
    let (code, _, _) = run(&server, &["data", "delete", "app", "--yes"], &[]).await;
    assert!(is(code, 0));
    assert_eq!(
        server.requests()[0].target,
        "/api/admin/workers/app/data?confirm=app"
    );
}

#[tokio::test]
async fn events_map_options_to_api_query_names() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"events\":[]}".into())]).await;
    let (code, _, _) = run(
        &server,
        &[
            "events",
            "--worker",
            "app",
            "--since-ms",
            "100",
            "--until-ms",
            "200",
            "--limit",
            "5",
        ],
        &[],
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(
        server.requests()[0].target,
        "/api/admin/observability/events?worker=app&sinceMs=100&untilMs=200&limit=5"
    );
}

#[tokio::test]
async fn install_sends_zip_bytes_and_query_flags() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.zip");
    std::fs::write(&file, b"PK zip bytes").unwrap();
    let server = FakeServer::start(vec![Reply::Json(201, "{\"name\":\"app\"}".into())]).await;
    let (code, _, _) = run(
        &server,
        &[
            "workers",
            "install",
            file.to_str().unwrap(),
            "--force",
            "--expected-revision",
            "r1",
        ],
        &[],
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(request.target, "/api/admin/workers/install?force=true");
    assert_eq!(header(request, "x-edger-expected-revision"), Some("r1"));
    assert_eq!(request.body, b"PK zip bytes");
    assert_eq!(header(request, "content-type"), Some("application/zip"));
}

#[tokio::test]
async fn inspect_sends_the_same_package_as_install() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.zip");
    std::fs::write(&file, b"PK zip bytes").unwrap();
    let file = file.to_str().unwrap();
    let server = FakeServer::start(vec![
        Reply::Json(200, "{}".into()),
        Reply::Json(201, "{}".into()),
    ])
    .await;
    for name in ["inspect", "install"] {
        let (code, _, err) = run(&server, &["workers", name, file, "--staged"], &[]).await;
        assert!(is(code, 0), "{err}");
    }
    let requests = server.requests();
    for (request, name) in requests.iter().zip(["inspect", "install"]) {
        assert_eq!(request.method, "POST");
        let target = format!("/api/admin/workers/{name}?staged=true");
        assert_eq!(request.target, target);
        assert_eq!(request.body, b"PK zip bytes");
        assert_eq!(header(request, "content-type"), Some("application/zip"));
        assert_eq!(header(request, "x-edger-package-name"), Some("app.zip"));
    }
}

#[tokio::test]
async fn rescan_default_is_real_and_dry_run_is_explicit() {
    let server = FakeServer::start(vec![
        Reply::Json(200, "{}".into()),
        Reply::Json(200, "{}".into()),
    ])
    .await;
    assert!(is(run(&server, &["workers", "rescan"], &[]).await.0, 0));
    assert!(is(
        run(&server, &["workers", "rescan", "--dry-run"], &[])
            .await
            .0,
        0
    ));
    assert_eq!(server.requests()[0].body, br#"{"dryRun":false}"#);
    assert_eq!(server.requests()[1].body, br#"{"dryRun":true}"#);
}

#[tokio::test]
async fn api_refusal_exits_one_and_never_echoes_the_credential() {
    let server = FakeServer::start(vec![Reply::Json(
        403,
        format!("{{\"code\":\"FORBIDDEN\",\"message\":\"denied for {CREDENTIAL}\"}}"),
    )])
    .await;
    let (code, out, err) = run(&server, &["workers", "list"], &[]).await;
    assert!(is(code, 1), "{code:?} {err}");
    assert!(err.starts_with("FORBIDDEN: "), "{err}");
    assert!(!err.contains(CREDENTIAL));
    assert!(!out.contains(CREDENTIAL));
}

#[tokio::test]
async fn a_long_error_never_shows_part_of_the_credential() {
    // The cut at 200 characters falls in the middle of the credential.
    let body = format!("{}{CREDENTIAL} tail", "x".repeat(192));
    let server = FakeServer::start(vec![Reply::Raw(502, body.into_bytes(), "text/plain")]).await;
    let (code, _, err) = run(&server, &["workers", "list"], &[]).await;
    assert!(is(code, 1), "{code:?} {err}");
    assert!(err.starts_with("HTTP 502: xxx"), "{err}");
    assert!(!err.contains(&CREDENTIAL[..4]), "{err}");
}

#[tokio::test]
async fn no_server_exits_one() {
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(&["workers", "list"]),
        "http://127.0.0.1:1",
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(Vec::new()),
        &mut out,
        &mut err,
    )
    .await;
    assert!(is(code, 1), "{code:?}");
    assert!(!String::from_utf8_lossy(&err).contains(CREDENTIAL));
}

#[tokio::test]
async fn redirect_is_not_followed() {
    let server = FakeServer::start(vec![
        Reply::Redirect {
            location: "/api/admin/workers".into(),
        },
        Reply::Json(200, "{\"workers\":[]}".into()),
    ])
    .await;
    let (code, _, _) = run(&server, &["workers", "list"], &[]).await;
    assert!(is(code, 1));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn call_rejects_paths_outside_api_admin() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, _) = run(&server, &["call", "GET", "/workers"], &[]).await;
    assert!(is(code, 2));
    let (code, _, _) = run(
        &server,
        &["call", "GET", "https://example.invalid/api/admin/session"],
        &[],
    )
    .await;
    assert!(is(code, 2));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn call_reaches_an_app_with_a_namespace() {
    let server = FakeServer::start(vec![Reply::Json(200, "{}".into())]).await;
    let path = "/api/admin/workers/%40scope%2Fapp/files";
    let (code, _, err) = run(&server, &["call", "GET", path], &[]).await;
    assert!(is(code, 0), "{err}");
    assert_eq!(server.requests()[0].target, path);
}

#[tokio::test]
async fn call_writes_a_binary_answer_as_received() {
    let bytes = vec![0xff, 0x00, 0x01, 0x80, b'\n'];
    let server = FakeServer::start(vec![Reply::Raw(
        200,
        bytes.clone(),
        "application/octet-stream",
    )])
    .await;
    let path = "/api/admin/workers/app/files/download";
    let (code, out, _) = run_bytes(&server, &["call", "GET", path], &[]).await;
    assert!(is(code, 0));
    assert_eq!(out, bytes);
}

#[tokio::test]
async fn a_value_never_makes_another_field() {
    let body = "{\"message\":\"ok\\nstatus: fake\"}";
    let server = FakeServer::start(vec![Reply::Json(200, body.into())]).await;
    let (code, out, _) = run(&server, &["workers", "enable", "app"], &[]).await;
    assert!(is(code, 0));
    assert_eq!(out, "message: ok status: fake\n");
}

#[tokio::test]
async fn an_option_never_takes_the_next_one_as_its_value() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, err) = run(
        &server,
        &[
            "workers",
            "delete",
            "app",
            "--version",
            "--all-versions",
            "--yes",
        ],
        &[],
    )
    .await;
    assert!(is(code, 2), "{err}");
    assert!(err.contains("--version needs a value"), "{err}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn call_sends_method_path_and_stdin_body() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"ok\"}".into())]).await;
    let (code, out, _) = run(
        &server,
        &["call", "POST", "/api/admin/workers/rescan", "--body", "-"],
        br#"{"dryRun":true}"#,
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/api/admin/workers/rescan")
    );
    assert_eq!(request.body, br#"{"dryRun":true}"#);
    assert!(out.contains("status: ok"), "{out}");
}

#[tokio::test]
async fn state_export_output_file_gets_the_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("state.zip");
    let server = FakeServer::start(vec![Reply::Json(200, "ZIPBYTES".into())]).await;
    let (code, _, _) = run(
        &server,
        &["state", "export", "--output", output.to_str().unwrap()],
        &[],
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(std::fs::read(&output).unwrap(), b"ZIPBYTES");
}

#[tokio::test]
async fn state_export_existing_output_is_usage_without_request() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("state.zip");
    std::fs::write(&output, b"old").unwrap();
    let server = FakeServer::start(vec![]).await;
    let (code, _, _) = run(
        &server,
        &["state", "export", "--output", output.to_str().unwrap()],
        &[],
    )
    .await;
    assert!(is(code, 2));
    assert!(server.requests().is_empty());
    assert_eq!(std::fs::read(&output).unwrap(), b"old");
}

#[tokio::test]
async fn truncated_download_fails_without_file() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("state.zip");
    let server = FakeServer::start(vec![Reply::Truncated {
        declared: 100,
        sent: b"only-a-little".to_vec(),
    }])
    .await;
    let (code, _, _) = run(
        &server,
        &["state", "export", "--output", output.to_str().unwrap()],
        &[],
    )
    .await;
    assert!(is(code, 1), "{code:?}");
    assert!(!output.exists());
}

#[tokio::test]
async fn a_download_cut_in_the_head_fails_without_file() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("state.zip");
    let server = FakeServer::start(vec![Reply::CutHead]).await;
    let words = ["state", "export", "--output", output.to_str().unwrap()];
    let (code, _, err) = run(&server, &words, &[]).await;
    assert!(is(code, 1), "{code:?} {err}");
    assert!(!output.exists());
}

#[tokio::test]
async fn help_and_unknown_commands() {
    let server = FakeServer::start(vec![]).await;
    let (code, out, _) = run(&server, &["--help"], &[]).await;
    assert!(is(code, 0));
    assert!(out.contains("workers"));
    let (code, out, _) = run(&server, &["workers", "--help"], &[]).await;
    assert!(is(code, 0));
    assert!(out.contains("workers list"));
    let (code, _, _) = run(&server, &["nope", "list"], &[]).await;
    assert!(is(code, 2));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn no_credential_sends_no_authorization_header() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"workers\":[]}".into())]).await;
    let (code, _, _) = run_with(
        &server,
        &["workers", "list"],
        None,
        &StdinSource::Bytes(Vec::new()),
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(header(&server.requests()[0], "authorization"), None);
}

fn router_routes(source: &str) -> Vec<(String, String)> {
    let router = source.split("pub fn router(").nth(1).expect("router");
    let router = router.split("\n}\n").next().unwrap();
    let mut routes = Vec::new();
    let mut chunks = router.split(".route(").skip(1);
    for chunk in &mut chunks {
        let end = chunk.find(".route(").unwrap_or(chunk.len());
        let chunk = &chunk[..end];
        let Some((_, rest)) = chunk.split_once('"') else {
            continue;
        };
        let Some((path, _)) = rest.split_once('"') else {
            continue;
        };
        if !path.starts_with("/api/admin/") {
            continue;
        }
        let mut methods = Vec::new();
        for part in chunk.split('(') {
            let part = part.trim_end();
            let start = part
                .rfind(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .map_or(0, |index| index + 1);
            match &part[start..] {
                "get" => methods.push("GET"),
                "post" => methods.push("POST"),
                "put" => methods.push("PUT"),
                "patch" => methods.push("PATCH"),
                "delete" => methods.push("DELETE"),
                "any" => methods.push("ANY"),
                _ => {}
            }
        }
        for method in methods {
            routes.push((method.to_string(), path.to_string()));
        }
    }
    routes
}

/// Routes the named commands do not cover; `call` reaches them. Every entry
/// here must exist in the router, and every router route must be either a
/// named command or one of these.
const CALL_ONLY: &[(&str, &str)] = &[
    ("GET", "/api/admin/session"),
    ("GET", "/api/admin/catalog"),
    ("GET", "/api/admin/routing-policy"),
    ("PUT", "/api/admin/routing-policy"),
    ("DELETE", "/api/admin/routing-policy"),
    ("GET", "/api/admin/workers/error-summary"),
    ("GET", "/api/admin/workers/{name}/errors"),
    ("GET", "/api/admin/observability/access"),
    ("GET", "/api/admin/observability/series"),
    ("GET", "/api/admin/observability/output"),
    ("GET", "/api/admin/observability/events/stream"),
    ("ANY", "/api/admin/workers/{name}/invoke"),
    ("ANY", "/api/admin/workers/{name}/invoke/{*path}"),
    ("GET", "/api/admin/workers/{name}/files"),
    ("POST", "/api/admin/workers/{name}/files"),
    ("POST", "/api/admin/workers/{name}/files/delete"),
    ("GET", "/api/admin/workers/{name}/files/download"),
    ("PATCH", "/api/admin/keys/{id}"),
    ("POST", "/api/admin/login"),
    ("GET", "/api/admin/login-options"),
    ("POST", "/api/admin/logout"),
    ("POST", "/api/admin/me/password"),
    ("GET", "/api/admin/users"),
    ("POST", "/api/admin/users"),
    ("PATCH", "/api/admin/users/{id}"),
    ("DELETE", "/api/admin/users/{id}"),
    ("POST", "/api/admin/users/{id}/reset-password"),
    ("GET", "/api/admin/sessions"),
    ("DELETE", "/api/admin/sessions/{id}"),
    ("GET", "/api/admin/settings"),
];

#[test]
fn every_admin_route_has_a_named_command_or_is_call_only() {
    let routes = router_routes(include_str!("admin_api.rs"));
    assert!(!routes.is_empty(), "no /api/admin/ routes parsed");
    let named: Vec<(String, String)> = COMMANDS
        .iter()
        .map(|spec| (spec.method.to_string(), spec.path.to_string()))
        .collect();
    for (method, path) in &routes {
        let covered = named.contains(&(method.clone(), path.clone()))
            || CALL_ONLY.contains(&(method.as_str(), path.as_str()));
        assert!(
            covered,
            "route {method} {path} has no named command and is not call-only"
        );
    }
    for entry in CALL_ONLY {
        assert!(
            routes
                .iter()
                .any(|(method, path)| method == entry.0 && path == entry.1),
            "call-only entry {entry:?} is not a router route"
        );
    }
}

// --- Correction round: C1-C13 -------------------------------------------

fn all_bytes_body() -> Vec<u8> {
    let mut body: Vec<u8> = (0u16..=255).map(|b| b as u8).collect();
    body.extend_from_slice(CREDENTIAL.as_bytes());
    body.extend_from_slice(&(0u16..=255).map(|b| b as u8).collect::<Vec<u8>>());
    body
}

#[tokio::test]
async fn download_to_stdout_is_byte_identical() {
    let body = all_bytes_body();
    let server = FakeServer::start(vec![Reply::Raw(200, body.clone(), "application/zip")]).await;
    let (code, out, _) = run_bytes(&server, &["state", "export"], &[]).await;
    assert!(is(code, 0), "{code:?}");
    assert_eq!(out, body);
}

#[tokio::test]
async fn download_to_output_file_is_byte_identical() {
    let body = all_bytes_body();
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("state.zip");
    let server = FakeServer::start(vec![Reply::Raw(200, body.clone(), "application/zip")]).await;
    let (code, _, _) = run(
        &server,
        &["state", "export", "--output", output.to_str().unwrap()],
        &[],
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(std::fs::read(&output).unwrap(), body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&output).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn json_output_is_the_body_as_received() {
    let body = format!("{{\"note\":\"{CREDENTIAL}\"}}");
    let server = FakeServer::start(vec![Reply::Json(200, body.clone())]).await;
    let (code, out, _) = run_bytes(&server, &["workers", "list", "--json"], &[]).await;
    assert!(is(code, 0));
    assert_eq!(String::from_utf8(out).unwrap(), body);
}

#[tokio::test]
async fn write_error_on_text_output_exits_one() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"ok\":true}".into())]).await;
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(&["workers", "list", "--json"]),
        &server.base,
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(Vec::new()),
        &mut FailWriter,
        &mut err,
    )
    .await;
    assert!(is(code, 1), "{code:?}");
    assert!(!String::from_utf8_lossy(&err).is_empty());
}

#[tokio::test]
async fn broken_pipe_on_text_output_is_silent_success() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"ok\":true}".into())]).await;
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(&["workers", "list", "--json"]),
        &server.base,
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(Vec::new()),
        &mut BrokenPipeWriter,
        &mut err,
    )
    .await;
    assert!(is(code, 0), "{code:?}");
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
}

#[tokio::test]
async fn broken_pipe_on_download_exits_one() {
    let server = FakeServer::start(vec![Reply::Raw(200, vec![1, 2, 3], "application/zip")]).await;
    let mut err: Vec<u8> = Vec::new();
    let code = execute(
        &args(&["state", "export"]),
        &server.base,
        Some(CREDENTIAL.to_string()),
        &StdinSource::Bytes(Vec::new()),
        &mut BrokenPipeWriter,
        &mut err,
    )
    .await;
    assert!(is(code, 1), "{code:?}");
}

#[tokio::test]
async fn dot_names_are_usage_errors_without_request() {
    let server = FakeServer::start(vec![]).await;
    for words in [
        &["workers", "delete", "..", "--yes"][..],
        &["workers", "enable", "."][..],
        &["workers", "enable", ""][..],
        &["secrets", "set", "app", ".."][..],
        &["keys", "revoke", ".", "--yes"][..],
    ] {
        let (code, _, _) = run(&server, words, b"v").await;
        assert!(is(code, 2), "{words:?} -> {code:?}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn call_cannot_escape_the_admin_prefix_after_parsing() {
    let server = FakeServer::start(vec![]).await;
    for path in [
        "/api/admin/../../x",
        "/api/admin/%2e%2e/x",
        "/api/admin/..%2fx",
        "/api/admin/workers/a%2F%2e%2e%2Fb",
        "/api/admin//workers",
        "/api/admin/\\x",
        "/api/admin/session#frag",
        "/api/admin/session?",
    ] {
        let (code, _, _) = run(&server, &["call", "GET", path], &[]).await;
        // The bare "?" query is accepted (empty query); the others are not.
        if path.ends_with('?') {
            assert!(is(code, 0) || is(code, 1), "{path} -> {code:?}");
        } else {
            assert!(is(code, 2), "{path} -> {code:?}");
        }
    }
    assert!(
        server
            .requests()
            .iter()
            .filter(|r| r.target.contains(".."))
            .count()
            <= 1
    );
}

#[tokio::test]
async fn call_accepts_a_query_string() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"ok\":true}".into())]).await;
    let (code, _, _) = run(&server, &["call", "GET", "/api/admin/session?a=b"], &[]).await;
    assert!(is(code, 0));
    assert_eq!(server.requests()[0].target, "/api/admin/session?a=b");
}

#[tokio::test]
async fn equals_in_positional_is_not_an_option() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a=b.zip");
    std::fs::write(&file, b"PK zip").unwrap();
    let server = FakeServer::start(vec![Reply::Json(201, "{\"name\":\"app\"}".into())]).await;
    let (code, _, err) = run(
        &server,
        &["workers", "install", file.to_str().unwrap()],
        &[],
    )
    .await;
    assert!(is(code, 0), "{code:?} {err}");
    assert_eq!(server.requests()[0].body, b"PK zip");
}

#[tokio::test]
async fn secrets_set_extra_argument_with_equals_is_not_repeated() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, err) = run(&server, &["secrets", "set", "app", "NAME", "abc=def"], b"x").await;
    assert!(is(code, 2));
    assert!(!err.contains("abc"), "{err}");
    assert!(!err.contains("def"), "{err}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn dashdash_ends_option_parsing() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"enabled\"}".into())]).await;
    let (code, _, err) = run(&server, &["workers", "enable", "--", "--json"], &[]).await;
    assert!(is(code, 0), "{err}");
    assert_eq!(
        server.requests()[0].target,
        "/api/admin/workers/--json/enable"
    );
}

#[tokio::test]
async fn an_empty_option_is_a_usage_error_without_request() {
    let server = FakeServer::start(vec![]).await;
    for words in [
        &["workers", "delete", "app", "--version", "", "--yes"][..],
        &["workers", "delete", "app", "--version=", "--yes"][..],
        &["workers", "disable", "app", "--version", ""][..],
    ] {
        let (code, _, err) = run(&server, words, &[]).await;
        assert!(is(code, 2), "{words:?}: {err}");
        assert!(err.contains("--version must not be empty"), "{err}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn secrets_set_never_repeats_what_looks_like_an_option() {
    let server = FakeServer::start(vec![]).await;
    for value in ["--s3cret", "--s3cret=more"] {
        let (code, out, err) = run(&server, &["secrets", "set", "app", "TOKEN", value], &[]).await;
        assert!(is(code, 2));
        assert!(!out.contains("s3cret") && !err.contains("s3cret"), "{err}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_package_with_a_name_that_no_header_takes_is_still_sent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aplica\u{e7}\u{e3}o.zip");
    std::fs::write(&file, b"PK\x03\x04").unwrap();
    let server = FakeServer::start(vec![]).await;
    let words = ["workers", "install", file.to_str().unwrap()];
    let (code, _, err) = run(&server, &words, &[]).await;
    assert!(is(code, 0), "{err}");
    let requests = server.requests();
    assert_eq!(header(&requests[0], "x-edger-package-name"), None);
    assert_eq!(requests[0].body, b"PK\x03\x04");
}

#[tokio::test]
async fn secrets_set_non_utf8_value_is_usage_without_request() {
    let server = FakeServer::start(vec![]).await;
    let (code, _, err) = run(&server, &["secrets", "set", "app", "TOKEN"], &[0xff, 0xfe]).await;
    assert!(is(code, 2), "{code:?} {err}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn workers_delete_requires_version_or_all_versions() {
    let server = FakeServer::start(vec![Reply::Json(200, "{\"status\":\"deleted\"}".into())]).await;
    let (code, _, _) = run(&server, &["workers", "delete", "app", "--yes"], &[]).await;
    assert!(is(code, 2));
    let (code, _, _) = run(
        &server,
        &[
            "workers",
            "delete",
            "app",
            "--version",
            "1.0.0",
            "--all-versions",
            "--yes",
        ],
        &[],
    )
    .await;
    assert!(is(code, 2));
    let (code, _, err) = run(
        &server,
        &["workers", "delete", "app", "--version", "1.0.0"],
        &[],
    )
    .await;
    assert!(is(code, 2));
    assert!(err.contains("1.0.0"), "{err}");
    let (code, _, _) = run(
        &server,
        &["workers", "delete", "app", "--all-versions", "--yes"],
        &[],
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(server.requests()[0].target, "/api/admin/workers/app");
}

#[tokio::test]
async fn a_whole_app_is_turned_off_or_deleted_with_its_data_only_when_asked() {
    let ok = || Reply::Json(200, "{}".into());
    let server = FakeServer::start(vec![ok(), ok(), ok()]).await;
    for words in [
        &["workers", "disable", "app"][..],
        &["workers", "disable", "app", "--all-versions"][..],
        &[
            "workers",
            "delete",
            "app",
            "--all-versions",
            "--purge",
            "--yes",
        ][..],
    ] {
        let (code, _, err) = run(&server, words, &[]).await;
        assert!(is(code, 0), "{words:?} -> {code:?} {err}");
    }
    let asked: Vec<String> = server
        .requests()
        .iter()
        .map(|request| format!("{} {}", request.method, request.target))
        .collect();
    assert_eq!(
        asked,
        [
            "POST /api/admin/workers/app/disable",
            "POST /api/admin/workers/app/disable?all=true",
            "DELETE /api/admin/workers/app?purge=true",
        ]
    );

    // Refused here, and nothing is sent.
    let of_one = [
        "workers",
        "delete",
        "app",
        "--version",
        "1.0.0",
        "--purge",
        "--yes",
    ];
    let (code, _, err) = run(&server, &of_one, &[]).await;
    assert!(is(code, 2) && err.contains("--all-versions"), "{err}");
    let without_yes = ["workers", "delete", "app", "--all-versions", "--purge"];
    let (code, _, err) = run(&server, &without_yes, &[]).await;
    assert!(
        is(code, 2) && err.contains("the data and the secrets"),
        "{err}"
    );
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn install_force_requires_expected_revision_and_sends_headers() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.zip");
    std::fs::write(&file, b"PK").unwrap();
    let server = FakeServer::start(vec![Reply::Json(201, "{\"name\":\"app\"}".into())]).await;
    let (code, _, _) = run(
        &server,
        &["workers", "install", file.to_str().unwrap(), "--force"],
        &[],
    )
    .await;
    assert!(is(code, 2));
    let (code, _, _) = run(
        &server,
        &[
            "workers",
            "install",
            file.to_str().unwrap(),
            "--expected-revision",
            "r1",
        ],
        &[],
    )
    .await;
    assert!(is(code, 2));
    assert!(server.requests().is_empty());
    let (code, _, _) = run(
        &server,
        &[
            "workers",
            "install",
            file.to_str().unwrap(),
            "--force",
            "--expected-revision",
            "r1",
        ],
        &[],
    )
    .await;
    assert!(is(code, 0));
    let request = &server.requests()[0];
    assert_eq!(header(request, "x-edger-expected-revision"), Some("r1"));
    assert_eq!(header(request, "x-edger-package-name"), Some("app.zip"));
    assert_eq!(request.target, "/api/admin/workers/install?force=true");
}

#[tokio::test]
async fn call_body_content_type_is_json_or_zip() {
    let server = FakeServer::start(vec![
        Reply::Json(200, "{\"ok\":true}".into()),
        Reply::Json(200, "{\"ok\":true}".into()),
    ])
    .await;
    let (code, _, _) = run(
        &server,
        &["call", "POST", "/api/admin/workers/rescan", "--body", "-"],
        br#"{"dryRun":true}"#,
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(
        header(&server.requests()[0], "content-type"),
        Some("application/json")
    );
    let (code, _, _) = run(
        &server,
        &["call", "POST", "/api/admin/workers/install", "--body", "-"],
        b"PK\x03\x04zip",
    )
    .await;
    assert!(is(code, 0));
    assert_eq!(
        header(&server.requests()[1], "content-type"),
        Some("application/zip")
    );
}

#[tokio::test]
async fn list_columns_are_aligned() {
    let server = FakeServer::start(vec![Reply::Json(
        200,
        "{\"workers\":[{\"name\":\"hello\",\"version\":\"1.0.0\",\"status\":\"enabled\",\"kind\":\"FetchHandler\",\"origin\":\"User\",\"visibility\":\"Public\"},{\"name\":\"a\",\"version\":\"2\",\"status\":\"disabled\",\"kind\":\"FetchHandler\",\"origin\":\"User\",\"visibility\":\"Internal\"}]}".into(),
    )])
    .await;
    let (code, out, _) = run(&server, &["workers", "list"], &[]).await;
    assert!(is(code, 0));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert_eq!(
        lines[0],
        "name   version  status    kind          origin  visibility"
    );
    assert_eq!(
        lines[1],
        "hello  1.0.0    enabled   FetchHandler  User    Public"
    );
    assert_eq!(
        lines[2],
        "a      2        disabled  FetchHandler  User    Internal"
    );
}

#[tokio::test]
async fn destructive_messages_name_what_would_be_deleted() {
    let server = FakeServer::start(vec![]).await;
    let (_, _, err) = run(&server, &["secrets", "delete", "myapp", "TOKEN"], &[]).await;
    assert!(err.contains("myapp") && err.contains("TOKEN"), "{err}");
    let (_, _, err) = run(&server, &["keys", "delete", "42"], &[]).await;
    assert!(err.contains("42"), "{err}");
    let (_, _, err) = run(&server, &["data", "delete", "myapp"], &[]).await;
    assert!(err.contains("myapp"), "{err}");
    let (_, _, err) = run(
        &server,
        &["workers", "delete", "myapp", "--all-versions"],
        &[],
    )
    .await;
    assert!(err.contains("all versions"), "{err}");
}

/// A note from before the rule can have a mark that turns the text around or
/// that nobody sees: the row stays one line, and what joins letters stays.
#[tokio::test]
async fn the_history_prints_each_row_in_one_line_without_invisible_marks() {
    let body = serde_json::json!({ "deployments": [{
        "id": 7,
        "version": "1.0.0",
        "action": "published",
        "at": "2027-01-01T00:00:00Z",
        "via": "console",
        "note": "a\u{202E}b\u{200B}c\u{2028}d\ne\u{200D}f",
    }], "next": null });
    let server = FakeServer::start(vec![Reply::Json(200, body.to_string())]).await;
    let (code, out, _) = run(&server, &["deployments", "list", "app"], &[]).await;
    assert!(is(code, 0));
    assert!(
        out.lines().nth(1).unwrap().ends_with("abcd e\u{200D}f"),
        "{out:?}"
    );
    assert_eq!(out.lines().count(), 2, "{out:?}");
}
