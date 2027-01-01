//! EDG-231: an app on workerd reaches the addresses of its `allowNet` and no other
//! one, through the real `edger` binary and a real workerd (`EDGER_WORKERD_BIN`).
#![cfg(target_os = "linux")]

mod workerd_lab;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use reqwest::Method;
use serde_json::{json, Value};

use workerd_lab::*;

/// Every way out that the module has, each with the destination of the request.
const MODULE: &str = r#"
import { connect } from "cloudflare:sockets";
import net from "node:net";
import http from "node:http";

const ways = {
  fetch: async (to) => (await fetch("http://" + to + "/")).text(),
  redirect: async (to) => (await fetch("http://" + to + "/redirect")).text(),
  tls: async (to) => (await fetch("https://" + to + "/")).text(),
  websocket: async (to) =>
    "status " + (await fetch("http://" + to + "/", { headers: { upgrade: "websocket" } })).status,
  connect: async (to) => { await connect(to).opened; return "opened"; },
  net: (to) => new Promise((done, failed) => {
    const [host, port] = to.split(":");
    net.connect(Number(port), host, () => done("opened")).on("error", failed);
  }),
  http: (to) => new Promise((done, failed) => {
    http.get("http://" + to + "/", (answer) => {
      let text = "";
      answer.on("data", (part) => { text += part; }).on("end", () => done(text));
    }).on("error", failed);
  }),
};
const late = () => new Promise((_, failed) => setTimeout(() => failed(new Error("late")), 8000));

export default {
  async fetch(request) {
    const { pathname, searchParams } = new URL(request.url);
    const way = ways[pathname.slice(1)];
    if (!way) return new Response("ready");
    try { return new Response("reached: " + (await Promise.race([way(searchParams.get("to")), late()]))); }
    catch (error) { return new Response("refused: " + error.message); }
  },
};
"#;

/// A public address, never reached here: without a limit the answer depends on the
/// network of the machine, and with one it never opens.
const PUBLIC: &str = "1.1.1.1:443";

/// An HTTP server that counts what reaches it. `/redirect` sends to `away`.
struct Destination {
    port: u16,
    seen: Arc<AtomicUsize>,
}

impl Destination {
    fn new(away: Option<u16>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let answer = if head.starts_with(b"GET /redirect ") {
                    let away = away.expect("where to");
                    format!("HTTP/1.1 302 Found\r\nlocation: http://localhost:{away}/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\narrived"
                        .into()
                };
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        Self { port, seen }
    }

    fn address(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn seen(&self) -> usize {
        self.seen.load(Ordering::SeqCst)
    }
}

fn volume(apps: &[(&str, String)]) -> Volume {
    let volume = Volume::new();
    for (name, manifest) in apps {
        volume.app(name, manifest, &wrangler());
        fs::write(volume.path(&format!("apps/{name}/dist/worker.js")), MODULE).unwrap();
    }
    volume
}

/// The machine itself is the destination of these tests.
fn with_loopback(default: Option<&str>) -> Vec<(&'static str, String)> {
    let mut env = vec![(
        "EDGER_EGRESS_ALLOW_CIDRS",
        "127.0.0.0/8,::1/128".to_string(),
    )];
    env.extend(default.map(|value| ("EDGER_WORKERD_ALLOW_NET", value.to_string())));
    env
}

async fn call(edger: &Edger, app: &str, way: &str, to: &str) -> String {
    edger.text(&format!("/{app}/{way}?to={to}")).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_reaches_only_what_it_declares_and_its_neighbour_nothing() {
    let other = Destination::new(None);
    let listed = Destination::new(Some(other.port));
    let volume = volume(&[
        ("listed", format!("allowNet: [\"{}\"]\n", listed.address())),
        ("empty", "allowNet: []\n".into()),
        ("silent", String::new()),
    ]);
    let edger = Edger::start_with(&volume, &with_loopback(None)).await;
    for way in ["fetch", "http"] {
        let answer = call(&edger, "listed", way, &listed.address()).await;
        assert_eq!(answer, "reached: arrived", "{way}");
    }
    let before = listed.seen();
    assert_eq!(before, 2);

    for app in ["empty", "silent"] {
        for way in ["fetch", "http", "tls", "websocket", "connect", "net"] {
            let answer = call(&edger, app, way, &listed.address()).await;
            assert!(answer.starts_with("refused: "), "{app} {way}: {answer}");
        }
    }
    assert_eq!(listed.seen(), before);

    for way in ["fetch", "http", "tls", "websocket", "connect", "net"] {
        let answer = call(&edger, "listed", way, &other.address()).await;
        assert!(answer.starts_with("refused: "), "{way}: {answer}");
    }
    // The list allows the first step only.
    let redirected = call(&edger, "listed", "redirect", &listed.address()).await;
    assert!(redirected.starts_with("refused: "), "{redirected}");
    assert_eq!(listed.seen(), before + 1);
    assert_eq!(other.seen(), 0);

    // workerd does not ask the gate for these two, and allows a public address.
    for app in ["listed", "empty", "silent"] {
        for way in ["connect", "net"] {
            let answer = call(&edger, app, way, PUBLIC).await;
            assert!(answer.starts_with("refused: "), "{app} {way}: {answer}");
            assert!(!answer.contains("late"), "{app} {way}: {answer}");
        }
    }

    let log = volume.log();
    let refused = format!("EdgeR: a call to {} did not go out", other.address());
    assert!(log.contains(&refused), "{log}");
    let closed: Vec<_> = log
        .lines()
        .filter(|line| line.contains("closed network"))
        .collect();
    assert_eq!(closed.len(), 1, "{log}");
    assert!(closed[0].contains("silent"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_listed_name_with_a_private_address_is_not_reached() {
    let listed = Destination::new(None);
    let volume = volume(&[("w", format!("allowNet: [\"{}\"]\n", listed.address()))]);
    let edger = Edger::start(&volume).await;
    let answer = call(&edger, "w", "fetch", &listed.address()).await;
    assert!(answer.starts_with("refused: "), "{answer}");
    assert_eq!(listed.seen(), 0);
    let log = volume.log();
    assert!(log.contains("an address that no app may reach"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_operator_decides_for_the_apps_that_declare_nothing() {
    let listed = Destination::new(None);
    let volume = volume(&[
        ("silent", String::new()),
        ("empty", "allowNet: []\n".into()),
    ]);
    {
        let env = with_loopback(Some(&listed.address()));
        let edger = Edger::start_with(&volume, &env).await;
        let answer = call(&edger, "silent", "fetch", &listed.address()).await;
        assert_eq!(answer, "reached: arrived");
        let answer = call(&edger, "empty", "fetch", &listed.address()).await;
        assert!(answer.starts_with("refused: "), "{answer}");
        assert_eq!(listed.seen(), 1);
    }
    let edger = Edger::start_with(&volume, &with_loopback(Some("true"))).await;
    for (app, limited) in [("silent", false), ("empty", true)] {
        let before = edger.workerds();
        assert_eq!(edger.text(&format!("/{app}/")).await, "ready");
        let started = edger.workerds();
        let process = started.iter().find(|pid| !before.contains(pid)).unwrap();
        let env = fs::read(format!("/proc/{process}/environ")).unwrap();
        let env = String::from_utf8_lossy(&env);
        assert_eq!(
            env.contains("HTTPS_PROXY=http://127.0.0.1:"),
            limited,
            "{app}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_entry_that_is_not_a_host_is_refused_at_the_install() {
    let volume = Volume::new();
    let edger = Edger::start(&volume).await;
    let files = |allow_net: &str| {
        [
            (
                "manifest.yaml",
                format!("name: w\nversion: 1.0.0\nallowNet: [\"{allow_net}\"]\n"),
            ),
            ("wrangler.json", wrangler().to_string()),
            ("dist/worker.js", MODULE.to_string()),
        ]
    };
    let refused = edger.zipped("/workers/install", &files("https://api.test/v1"));
    let refused = refused.send().await.unwrap();
    assert_eq!(refused.status(), 400);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["code"], json!("DEPLOY_INVALID_PACKAGE"));
    assert!(
        body["message"].as_str().unwrap().contains("allowNet"),
        "{body}"
    );
    edger
        .admin_ok(edger.zipped("/workers/install", &files("*.api.test:443")))
        .await;
    let (status, _) = edger.get("/w/").await;
    assert_eq!(status, 200);
    let listed = edger.admin_ok(edger.admin(Method::GET, "/workers")).await;
    assert!(listed.to_string().contains("\"w\""), "{listed}");
}
