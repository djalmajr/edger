//! EDG-234: an instance on standby forwards the visits of apps that keep
//! data on workerd to the instance that leads, through the real `edger`
//! binaries and a real workerd (`EDGER_WORKERD_BIN`).
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use workerd_lab::*;

const APP: &str = r#"
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const value = url.searchParams.get("v");
    switch (url.pathname) {
      case "/insert": {
        await env.DB.exec("CREATE TABLE IF NOT EXISTS lines (what TEXT)");
        await env.DB.prepare("INSERT INTO lines VALUES (?)").bind(value).run();
        return new Response("ok");
      }
      case "/lines": {
        try {
          return Response.json((await env.DB.prepare("SELECT what FROM lines ORDER BY rowid").all()).results.map((row) => row.what));
        } catch { return Response.json([]); }
      }
      case "/echo": return new Response(await request.text(), { status: 201, headers: { "x-echo": "yes" } });
      case "/stream": {
        let left = 3;
        return new Response(new ReadableStream({
          pull(c) { if (left-- > 0) c.enqueue(new TextEncoder().encode("a")); else c.close(); },
        }));
      }
      case "/who": return Response.json({
        url: request.url,
        host: request.headers.get("host"),
        xff: request.headers.get("x-forwarded-for"),
      });
      case "/small": return new Response("ok");
      case "/file": return new Response("b".repeat(2048), { headers: { "content-type": "text/plain" } });
      case "/slow-stream": {
        await scheduler.wait(3000);
        let left = 4;
        return new Response(new ReadableStream({
          pull(c) { if (left-- > 0) c.enqueue(new Uint8Array(1 << 20).fill(97)); else c.close(); },
        }));
      }
    }
    return new Response("no");
  },
};
"#;

fn database() -> Value {
    let mut config = wrangler();
    config["d1_databases"] =
        json!([{ "binding": "DB", "database_name": "main", "database_id": "one" }]);
    config
}

fn add_version(volume: &Volume, manifest: &str) {
    let dir = volume.path("apps").join("w");
    write_app(&dir, "w", "1.0.0", manifest, &database());
    fs::write(dir.join("dist/worker.js"), APP).unwrap();
}

fn socket_path(volume: &Volume) -> PathBuf {
    volume.path("apps/.edger/leader.sock")
}

fn is_socket(path: &std::path::Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
}

async fn lines(edger: &Edger) -> Vec<String> {
    serde_json::from_str(&edger.text("/w/lines").await).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn standby_forwards_read_and_write_and_starts_no_workerd() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let first = Edger::start(&volume).await;
    first.text("/w/insert?v=seed").await;
    assert!(is_socket(&socket_path(&volume)), "the leader has no socket");
    let second = Edger::start(&volume).await;
    assert_eq!(second.text("/w/lines").await, r#"["seed"]"#);
    second.text("/w/insert?v=from-standby").await;
    assert_eq!(lines(&first).await, ["seed", "from-standby"]);
    assert!(second.workerds().is_empty(), "the standby opened data");
    let forwarded = second
        .metric("edger_workerd_forwarded_total{outcome=\"ok\"}")
        .await
        .expect("forward counter");
    assert!(forwarded.parse::<u64>().unwrap() > 0, "{forwarded}");

    let direct: Value = serde_json::from_str(&first.text("/w/who").await).unwrap();
    let forwarded: Value = serde_json::from_str(&second.text("/w/who").await).unwrap();
    // The app sees exactly the same headers through the standby as on
    // the leader: `X-Forwarded-For` is not touched.
    assert_eq!(forwarded, direct);
    let with_xff = |edger: &Edger| {
        let request = edger
            .request(Method::GET, "/w/who")
            .header("x-forwarded-for", "203.0.113.7, 10.0.0.1");
        async move {
            let response = request.send().await.unwrap();
            serde_json::from_str::<Value>(&response.text().await.unwrap()).unwrap()
        }
    };
    assert_eq!(with_xff(&second).await, with_xff(&first).await);
}

fn header_map(response: reqwest::Response) -> (u16, std::collections::BTreeMap<String, String>) {
    let mut map = std::collections::BTreeMap::new();
    for (name, value) in response.headers().iter() {
        let name = name.as_str().to_ascii_lowercase();
        if name == "date" || name == "x-request-id" {
            continue;
        }
        map.insert(name, value.to_str().unwrap_or("").to_owned());
    }
    (response.status().as_u16(), map)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn head_small_and_file_answers_match_header_by_header() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let first = Edger::start(&volume).await;
    let second = Edger::start(&volume).await;
    let compare = |edger: &Edger, method: Method, path: &str, encoding: &str| {
        let request = edger
            .request(method, path)
            .header("accept-encoding", encoding);
        async move { header_map(request.send().await.unwrap()) }
    };
    for (method, path, encoding) in [
        (Method::HEAD, "/w/file", "gzip"),
        (Method::GET, "/w/small", "gzip"),
        (Method::GET, "/w/file", "gzip"),
        (Method::GET, "/w/file", "identity"),
    ] {
        let direct = compare(&first, method.clone(), path, encoding).await;
        let forwarded = compare(&second, method.clone(), path, encoding).await;
        if forwarded != direct {
            eprintln!("{method} {path} {encoding} direct: {direct:?}\nforwarded: {forwarded:?}");
        }
        assert_eq!(forwarded, direct, "{method} {path} {encoding}");
        if method == Method::GET && path == "/w/file" && encoding == "identity" {
            // The length survives the forward: dropping it here was E7.
            assert_eq!(forwarded.1["content-length"], "2048", "{path}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_streamed_answer_survives_sigterm_to_the_leader() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 30s\n");
    let first = Edger::start(&volume).await;
    let second = Edger::start(&volume).await;
    let client = second.client.clone();
    let port = second.port;
    let request = tokio::spawn(async move {
        let response = client
            .get(format!("http://127.0.0.1:{port}/w/slow-stream"))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.bytes().await.unwrap())
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    first.signal("-TERM");
    let (status, body) = request.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body.len(), 4 * (1 << 20), "the answer was cut");
    assert!(body.iter().all(|byte| *byte == b'a'));
}

const SOCKET_APP: &str = r#"
import { connect } from "cloudflare:sockets";
export default {
  async fetch(request) {
    const url = new URL(request.url);
    const path = "@SOCKET@";
    try {
      if (url.pathname === "/socket") {
        const socket = connect({ hostname: "unix:" + path });
        const writer = socket.writable.getWriter();
        await writer.write(new TextEncoder().encode("GET /w/lines HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"));
        writer.releaseLock();
        const reader = socket.readable.getReader();
        let text = "";
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          text += new TextDecoder().decode(value);
        }
        return new Response(text.startsWith("HTTP/1.1 200") ? "reached" : "refused: " + text.slice(0, 40));
      }
      if (url.pathname === "/fetch-unix") {
        const response = await fetch("unix:" + path);
        return new Response("reached: " + response.status);
      }
      if (url.pathname === "/fetch-host") {
        const response = await fetch("http://unix:" + path + "/");
        return new Response("reached: " + response.status);
      }
    } catch (error) {
      return new Response("refused: " + error.message);
    }
    return new Response("no");
  },
};
"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_cannot_reach_the_leader_socket() {
    for manifest in ["allowNet: [\"example.com\"]\n", "allowNet: []\n"] {
        let volume = Volume::new();
        let dir = volume.path("apps").join("w");
        write_app(
            &dir,
            "w",
            "1.0.0",
            &format!("timeout: 5s\n{manifest}"),
            &database(),
        );
        fs::write(
            dir.join("dist/worker.js"),
            SOCKET_APP.replace("@SOCKET@", &socket_path(&volume).to_string_lossy()),
        )
        .unwrap();
        let _first = Edger::start(&volume).await;
        let second = Edger::start(&volume).await;
        if second.get("/w/socket").await.0 != 200 {
            eprintln!("{manifest} the app did not load:\n{}", volume.log());
        }
        for path in ["/w/socket", "/w/fetch-unix", "/w/fetch-host"] {
            let body = second.text(path).await;
            assert!(body.starts_with("refused"), "{manifest} {path}: {body}");
        }
        // The socket still serves forwards afterwards.
        assert_eq!(second.get("/w/lines").await.0, 200);
        assert!(second.workerds().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn step_down_removes_the_socket_before_the_process_goes() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let mut edger = Edger::start(&volume).await;
    assert!(is_socket(&socket_path(&volume)));
    edger.signal("-TERM");
    edger.child.wait().unwrap();
    assert!(
        !socket_path(&volume).exists(),
        "the socket file stayed after step_down"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_leader_without_a_socket_is_served_as_before() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let first = Edger::start(&volume).await;
    first.text("/w/insert?v=seed").await;
    fs::remove_file(socket_path(&volume)).unwrap();
    let second = Edger::start(&volume).await;
    let (status, body) = second.get("/w/lines").await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("WORKERD_DATA_BUSY"), "{body}");
    assert!(second.workerds().is_empty());
    assert_eq!(lines(&first).await, ["seed"]);
}

/// Writes one value after the other against the last port, keeping what
/// was confirmed and every refusal with its body.
struct Writers {
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<Written>>,
}

#[derive(Default)]
struct Written {
    confirmed: Vec<String>,
    refused: Vec<(u16, String)>,
    /// The HTTP port itself was gone (a writer read the old port just
    /// before its EdgeR was killed): no answer was ever made.
    dropped: usize,
}

impl Writers {
    fn start(ports: Arc<Mutex<Vec<u16>>>, many: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let tasks = (0..many)
            .map(|writer| {
                let (stop, ports) = (Arc::clone(&stop), Arc::clone(&ports));
                tokio::spawn(async move {
                    let mut written = Written::default();
                    for n in 0.. {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let port = *ports.lock().unwrap().last().unwrap();
                        let value = format!("{writer}-{n}");
                        let answer = reqwest::Client::new()
                            .post(format!("http://127.0.0.1:{port}/w/insert?v={value}"))
                            .send()
                            .await;
                        match answer {
                            Ok(answer) => {
                                let status = answer.status().as_u16();
                                let body = answer.text().await.unwrap_or_default();
                                if status == 200 {
                                    written.confirmed.push(value);
                                } else {
                                    written.refused.push((status, body));
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                            }
                            Err(_) => {
                                written.dropped += 1;
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                    }
                    written
                })
            })
            .collect();
        Self { stop, tasks }
    }

    async fn stop(self) -> Written {
        self.stop.store(true, Ordering::SeqCst);
        let mut all = Written::default();
        for task in self.tasks {
            let written = task.await.unwrap();
            all.confirmed.extend(written.confirmed);
            all.refused.extend(written.refused);
            all.dropped += written.dropped;
        }
        all
    }
}

fn nothing_was_lost(found: &[String], written: &Written) {
    let unique: BTreeSet<_> = found.iter().collect();
    assert_eq!(unique.len(), found.len(), "a write happened twice");
    let lost: Vec<_> = written
        .confirmed
        .iter()
        .filter(|value| !unique.contains(value))
        .collect();
    assert!(lost.is_empty(), "lost: {lost:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn writers_survive_sigterm_three_rounds_with_no_failure() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let first = Edger::start(&volume).await;
    first.text("/w/lines").await;
    let ports = Arc::new(Mutex::new(vec![first.port]));
    let writers = Writers::start(Arc::clone(&ports), 4);
    let mut leader = first;
    for signal in ["-TERM", "-TERM", "-TERM"] {
        let next = Edger::start(&volume).await;
        ports.lock().unwrap().push(next.port);
        // As in a cluster, where the signal comes only after the visits stopped
        // going to the one that leaves: what its own port gets from then on is
        // refused, with or without the socket.
        tokio::time::sleep(Duration::from_millis(500)).await;
        leader.signal(signal);
        let deadline = Instant::now() + PATIENCE;
        while next.get("/w/lines").await.0 != 200 {
            assert!(Instant::now() < deadline);
        }
        leader.child.wait().unwrap();
        leader = next;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let written = writers.stop().await;
    assert!(written.refused.is_empty(), "{:?}", written.refused);
    assert!(written.confirmed.len() > 50, "{}", written.confirmed.len());
    nothing_was_lost(&lines(&leader).await, &written);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn writers_survive_kill_minus_9_only_with_leader_lost() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let first = Edger::start(&volume).await;
    first.text("/w/lines").await;
    let ports = Arc::new(Mutex::new(vec![first.port]));
    let writers = Writers::start(Arc::clone(&ports), 4);
    let mut leader = first;
    for _ in 0..3 {
        let next = Edger::start(&volume).await;
        ports.lock().unwrap().push(next.port);
        leader.signal("-KILL");
        let deadline = Instant::now() + PATIENCE;
        while next.get("/w/lines").await.0 != 200 {
            assert!(Instant::now() < deadline);
        }
        assert!(
            is_socket(&socket_path(&volume)),
            "the next leader has no socket"
        );
        leader.child.wait().unwrap();
        leader = next;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let written = writers.stop().await;
    for (status, body) in &written.refused {
        assert_eq!(*status, 502, "{body}");
        is_leader_lost(body);
    }
    assert!(written.confirmed.len() > 20, "{}", written.confirmed.len());
    nothing_was_lost(&lines(&leader).await, &written);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn post_body_and_streamed_answer_cross_whole_and_over_limit_is_413() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\nmaxBodySize: 1kb\n");
    let first = Edger::start(&volume).await;
    let second = Edger::start(&volume).await;
    let response = second
        .request(Method::POST, "/w/echo")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    assert_eq!(response.headers()["x-echo"], "yes");
    assert_eq!(response.text().await.unwrap(), "hello");
    let (status, body) = second.get("/w/stream").await;
    assert_eq!((status, body), (200, "aaa".into()));
    let response = second
        .request(Method::POST, "/w/echo")
        .body("x".repeat(2048))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(second.workerds().is_empty());
    assert!(first.workerds().len() == 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_state_export_and_a_backup_work_with_the_socket_there() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let edger = Edger::start(&volume).await;
    edger.text("/w/insert?v=seed").await;
    assert!(is_socket(&socket_path(&volume)));
    let export = edger
        .admin(Method::GET, "/state/export")
        .send()
        .await
        .unwrap();
    assert_eq!(export.status(), 200);
    let bytes = export.bytes().await.unwrap();
    let package = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    assert!(package
        .file_names()
        .all(|name| name.unwrap() != "leader.sock"));
    let backup = edger
        .admin(Method::POST, "/workers/w/data/backup")
        .send()
        .await
        .unwrap();
    let status = backup.status();
    let body = backup.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(is_socket(&socket_path(&volume)));
}

/// In the shape of every other error of EdgeR.
fn is_leader_lost(body: &str) {
    let error: Value = serde_json::from_str(body).unwrap();
    assert_eq!(error["code"], "WORKERD_LEADER_LOST", "{body}");
    assert!(error["message"].is_string(), "{body}");
}

/// A visit that the leader gives back is counted by the instance that serves
/// it, and not by the leader too.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_visit_that_the_leader_gives_back_is_not_counted_there() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let volume = Volume::new();
    add_version(&volume, "");
    let mut first = Edger::start(&volume).await;
    first.text("/w/lines").await;
    // Connected while it leads, and asking when it does not any more.
    let mut late = tokio::net::UnixStream::connect(socket_path(&volume))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.signal("-TERM");
    eventually("the socket leaves", || !socket_path(&volume).exists()).await;
    late.write_all(b"GET /w/lines HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    late.read_to_string(&mut answer).await.unwrap();
    assert!(answer.contains("x-edger-leader-not-run: 1"), "{answer}");
    first.child.wait().unwrap();

    let second = Edger::start(&volume).await;
    let report = second
        .admin_ok(second.admin(Method::GET, "/observability/access?range=24h"))
        .await;
    assert_eq!(report["totals"]["requests"], 1, "{report}");
}

/// A fake socket in the place of the leader's: it answers with the
/// `not run` mark, or it closes after the request was written. The
/// standby must serve once itself in the first case, and answer 502 in
/// the second, never running the visit locally.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_fake_socket_not_run_retries_locally_and_a_lost_one_never_runs() {
    let volume = Volume::new();
    add_version(&volume, "timeout: 5s\n");
    let _first = Edger::start(&volume).await;
    let second = Edger::start(&volume).await;
    fs::remove_file(socket_path(&volume)).unwrap();

    // Not run: the standby serves the visit itself (it waits for the data
    // and gets the 503 of today), and the fake saw exactly one request.
    let path = socket_path(&volume);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let seen = Arc::new(Mutex::new(0usize));
    let counted = Arc::clone(&seen);
    let fake = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        *counted.lock().unwrap() += 1;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") || read == 0 {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nx-edger-leader-not-run: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
    });
    let (status, body) = second.get("/w/lines").await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("WORKERD_DATA_BUSY"), "{body}");
    fake.await.unwrap();
    assert_eq!(*seen.lock().unwrap(), 1);
    // Dropping the listener does not unlink the file.
    fs::remove_file(&path).unwrap();

    // Lost: the fake closes after the request was written. The standby
    // answers 502 and never dispatches locally.
    let path = socket_path(&volume);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let fake = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") || read == 0 {
                break;
            }
        }
        let _ = stream.flush().await;
        // Drop the stream: the request was written, no answer comes.
    });
    let (status, body) = second.get("/w/lines").await;
    assert_eq!(status, 502, "{body}");
    is_leader_lost(&body);
    fake.await.unwrap();
    assert!(second.workerds().is_empty());
}
