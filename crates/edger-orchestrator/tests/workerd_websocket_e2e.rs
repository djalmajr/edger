//! EDG-216: WebSockets of apps on workerd, through the real `edger` binary, a
//! real workerd (`EDGER_WORKERD_BIN`) and a client that is not ours.
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::fs;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::WebSocketStream;
use workerd_lab::*;

const APP: &str = r#"
import { DurableObject } from "cloudflare:workers";
const VERSION = "@VERSION@";
let id, closed = 0;
export class Room extends DurableObject {
  constructor(ctx, env) { super(ctx, env); this.born = crypto.randomUUID(); }
  async fetch() {
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server);
    return new Response(null, { status: 101, webSocket: client });
  }
  webSocketMessage(from, text) {
    const said = (this.ctx.storage.kv.get("said") ?? 0) + 1;
    this.ctx.storage.kv.put("said", said);
    for (const socket of this.ctx.getWebSockets()) socket.send(JSON.stringify({ text, said, born: this.born, version: VERSION }));
  }
  webSocketClose(socket, code) { socket.close(code === 1006 ? 1001 : code); }
}
export default {
  async fetch(request, env) {
    id ??= crypto.randomUUID();
    const url = new URL(request.url);
    if (url.pathname === "/id") return new Response(id);
    if (url.pathname === "/closed") return new Response(String(closed));
    if (url.pathname === "/forbidden") return new Response("not you", { status: 403 });
    if (request.headers.get("upgrade") !== "websocket") return new Response("only for a WebSocket", { status: 426 });
    if (url.pathname === "/room") return env.ROOM.getByName("one").fetch(request);
    const [client, server] = Object.values(new WebSocketPair());
    server.accept();
    server.addEventListener("close", () => { closed++; server.close(); });
    server.addEventListener("message", ({ data }) => {
      if (data === "id") server.send(id);
      else if (data === "url") server.send(request.url + " " + request.headers.get("x-sent"));
      else if (data === "bye") server.close(4001, "the app said so");
      else if (data === "loop") for (;;) {}
      else server.send(data);
    });
    const headers = new Headers({ "set-cookie": "seen=1" });
    if (request.headers.has("sec-websocket-protocol")) headers.set("sec-websocket-protocol", "chat");
    return new Response(null, { status: 101, webSocket: client, headers });
  },
};
"#;

type Socket = WebSocketStream<TcpStream>;

fn room() -> Value {
    let mut config = wrangler();
    config["durable_objects"] = json!({ "bindings": [{ "name": "ROOM", "class_name": "Room" }] });
    config["migrations"] = json!([{ "tag": "v1", "new_sqlite_classes": ["Room"] }]);
    config
}

fn add(volume: &Volume, version: &str, manifest: &str, config: &Value) {
    let dir = volume.path("apps").join(format!("w@{version}"));
    write_app(&dir, "w", version, manifest, config);
    fs::write(
        dir.join("dist/worker.js"),
        APP.replace("@VERSION@", version),
    )
    .unwrap();
}

/// `w` in two versions, of which `1.0.0` answers.
async fn two_versions(config: &Value) -> (Volume, Edger) {
    let volume = Volume::new();
    add(&volume, "1.0.0", "", config);
    add(&volume, "2.0.0", "", config);
    let edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;
    (volume, edger)
}

async fn promote(edger: &Edger, version: &str) {
    let path = format!("/workers/w/promote?version={version}");
    edger.admin_ok(edger.admin(Method::POST, &path)).await;
}

async fn with_app(manifest: &str) -> (Volume, Edger) {
    let volume = Volume::new();
    add(&volume, "1.0.0", manifest, &wrangler());
    let edger = Edger::start(&volume).await;
    (volume, edger)
}

async fn try_open(
    edger: &Edger,
    path: &str,
    headers: &[(&'static str, &str)],
) -> Result<(Socket, tungstenite::handshake::client::Response), tungstenite::Error> {
    let mut request = format!("ws://127.0.0.1:{}{path}", edger.port)
        .into_client_request()
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    let stream = TcpStream::connect(("127.0.0.1", edger.port)).await.unwrap();
    let opening = tokio_tungstenite::client_async(request, stream);
    tokio::time::timeout(PATIENCE, opening).await.unwrap()
}

async fn open(edger: &Edger, path: &str) -> Socket {
    try_open(edger, path, &[]).await.unwrap().0
}

/// The refusal of a WebSocket: its status, `Retry-After` and body.
async fn refused(edger: &Edger, path: &str) -> (u16, Option<String>, String) {
    match try_open(edger, path, &[]).await {
        Err(tungstenite::Error::Http(response)) => (
            response.status().as_u16(),
            response
                .headers()
                .get("retry-after")
                .map(|value| value.to_str().unwrap().to_owned()),
            String::from_utf8_lossy(response.body().as_deref().unwrap_or_default()).into_owned(),
        ),
        other => panic!("not refused: {:?}", other.map(|_| ())),
    }
}

/// The next message, `None` when the connection ended, cleanly or not.
async fn next(socket: &mut Socket) -> Option<Message> {
    let message = tokio::time::timeout(PATIENCE, socket.next()).await;
    message.expect("a message or the end").and_then(Result::ok)
}

async fn say(socket: &mut Socket, text: &str) -> String {
    socket.send(Message::text(text)).await.unwrap();
    next(socket).await.unwrap().into_text().unwrap().to_string()
}

async fn say_in_room(socket: &mut Socket, text: &str) -> Value {
    serde_json::from_str(&say(socket, text).await).unwrap()
}

async fn open_now(edger: &Edger) -> Option<String> {
    edger
        .metric("edger_websocket_connections{worker=\"w\"}")
        .await
}

async fn until_open(edger: &Edger, many: &str) {
    let deadline = Instant::now() + PATIENCE;
    while open_now(edger).await.as_deref() != Some(many) {
        assert!(Instant::now() < deadline, "never {many} open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn both_sides_send_what_they_want() {
    let (_volume, edger) = with_app("hosts: [app.test]\n").await;
    let headers = [
        ("host", "app.test"),
        ("x-sent", "by the client"),
        ("x-forwarded-proto", "https"),
        ("sec-websocket-protocol", "chat, other"),
    ];
    let (mut socket, answer) = try_open(&edger, "/any?a=1", &headers).await.unwrap();
    assert_eq!(answer.status(), 101);
    assert_eq!(answer.headers()["sec-websocket-protocol"], "chat");
    assert_eq!(answer.headers()["set-cookie"], "seen=1");
    assert_eq!(
        say(&mut socket, "url").await,
        "https://app.test/any?a=1 by the client"
    );
    assert_eq!(say(&mut socket, "olá").await, "olá");

    // More than any buffer on the way, in one message and in many.
    let large: Vec<u8> = (0..900_000u32).map(|n| n as u8).collect();
    socket.send(Message::binary(large.clone())).await.unwrap();
    assert_eq!(next(&mut socket).await.unwrap().into_data(), large);
    let (mut send, mut receive) = socket.split();
    let sending = tokio::spawn(async move {
        for n in 0..2000 {
            send.send(Message::text(format!("{n} {}", "x".repeat(1000))))
                .await
                .unwrap();
        }
        send
    });
    for n in 0..2000 {
        let text = receive.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(text.starts_with(&format!("{n} ")), "{n}: {text:.20}");
    }
    let mut socket = receive.reunite(sending.await.unwrap()).unwrap();

    // The app ends it, with its own code.
    socket.send(Message::text("bye")).await.unwrap();
    let Some(Message::Close(Some(close))) = next(&mut socket).await else {
        panic!("no close");
    };
    assert_eq!(u16::from(close.code), 4001);
    assert_eq!(close.reason.as_str(), "the app said so");
    while next(&mut socket).await.is_some() {}
    until_open(&edger, "0").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_websocket_holds_no_slot_has_no_time_limit_and_keeps_its_process() {
    let limits = "maxProcesses: 1\ntimeout: 1s\nstreamTimeout: 1s\nttl: 1s\n";
    let (_volume, edger) = with_app(limits).await;
    let mut sockets = Vec::new();
    for _ in 0..3 {
        sockets.push(open(&edger, "/w/").await);
    }
    let id = say(&mut sockets[0], "id").await;
    assert_eq!(edger.text("/w/id").await, id, "the only slot is free");
    // Past every limit, without a byte.
    tokio::time::sleep(Duration::from_secs(4)).await;
    for socket in &mut sockets {
        assert_eq!(say(socket, "id").await, id);
    }
    assert_eq!(
        edger.text("/w/id").await,
        id,
        "a new slot joins the process"
    );
    assert_eq!(open_now(&edger).await.as_deref(), Some("3"));
    for mut socket in sockets {
        socket.close(None).await.unwrap();
        while next(&mut socket).await.is_some() {}
    }
    eventually("end of the process", || edger.workerds().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_app_decides_who_gets_one() {
    let (_volume, edger) = with_app("").await;
    let (status, _, body) = refused(&edger, "/w/forbidden").await;
    assert_eq!((status, body.as_str()), (403, "not you"));
    assert_eq!(edger.get("/w/").await.0, 426, "not a WebSocket");
    until_open(&edger, "0").await;
    let refused = edger.metric("edger_websocket_refused_total{worker=\"w\"}");
    assert_eq!(refused.await.as_deref(), Some("0"));
    // The control plane calls an app, and never joins anybody to it.
    let invoke = edger
        .request(Method::GET, "/api/admin/workers/w/invoke")
        .header(
            "x-edger-control-authorization",
            format!("Bearer {ROOT_KEY}"),
        )
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tungstenite::handshake::client::generate_key(),
        );
    assert_eq!(invoke.send().await.unwrap().status(), 426);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_client_that_vanishes_gives_its_place_back_and_the_app_learns_it() {
    let volume = Volume::new();
    add(&volume, "1.0.0", "", &wrangler());
    let limit = ("EDGER_WEBSOCKET_MAX_CONNECTIONS_PER_APP", "2".to_owned());
    let edger = Edger::start_with(&volume, &[limit]).await;
    let first = open(&edger, "/w/").await;
    let mut second = open(&edger, "/w/").await;
    let (status, retry, body) = refused(&edger, "/w/").await;
    assert_eq!((status, retry.as_deref()), (503, Some("5")), "{body}");
    assert!(body.contains("WEBSOCKET_CAPACITY"), "{body}");
    // No close frame: the connection just ends.
    drop(first);
    until_open(&edger, "1").await;
    assert_eq!(edger.text("/w/closed").await, "1");
    let mut third = open(&edger, "/w/").await;
    assert_eq!(say(&mut third, "one").await, "one");
    assert_eq!(say(&mut second, "two").await, "two");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_room_sleeps_and_its_websockets_stay() {
    let volume = Volume::new();
    add(&volume, "1.0.0", "", &room());
    let edger = Edger::start(&volume).await;
    let (mut one, mut two) = (open(&edger, "/w/room").await, open(&edger, "/w/room").await);
    let first = say_in_room(&mut one, "hello").await;
    let heard = next(&mut two).await.unwrap().into_text().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&heard).unwrap(), first);
    assert_eq!(
        (&first["text"], &first["said"]),
        (&json!("hello"), &json!(1))
    );
    // workerd puts an object to sleep after 10 s without work.
    tokio::time::sleep(Duration::from_secs(12)).await;
    let later = say_in_room(&mut two, "still here").await;
    assert_eq!(later["said"], 2);
    assert_ne!(later["born"], first["born"], "it did not sleep");
    assert!(next(&mut one).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_recycle_ends_them_and_the_client_comes_back_to_a_new_process() {
    let (_volume, edger) = with_app("").await;
    let mut socket = open(&edger, "/w/").await;
    let id = say(&mut socket, "id").await;
    let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    assert!(next(&mut socket).await.is_none());
    let mut socket = open(&edger, "/w/").await;
    assert_ne!(say(&mut socket, "id").await, id);
    eventually("one process", || edger.workerds().len() == 1).await;
    // The process ends by itself: the same for the client.
    let pid = edger.workerds()[0];
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    assert!(killed.unwrap().success());
    assert!(next(&mut socket).await.is_none());
    until_open(&edger, "0").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn another_version_gets_the_data_at_once_with_websockets_open() {
    let (_volume, edger) = two_versions(&room()).await;
    let mut old = open(&edger, "/w/room").await;
    assert_eq!(say_in_room(&mut old, "a").await["version"], "1.0.0");
    let started = Instant::now();
    promote(&edger, "2.0.0").await;
    assert!(next(&mut old).await.is_none(), "the old version ended it");
    let mut new = open(&edger, "/w/room").await;
    let said = say_in_room(&mut new, "b").await;
    assert_eq!(
        (&said["version"], &said["said"]),
        (&json!("2.0.0"), &json!(2))
    );
    // The visits of the old process have 10 s, and a WebSocket is none.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn without_data_a_promote_leaves_them_until_the_old_version_is_turned_off() {
    let (_volume, edger) = two_versions(&wrangler()).await;
    let mut old = open(&edger, "/w/").await;
    let id = say(&mut old, "id").await;
    promote(&edger, "2.0.0").await;
    let mut new = open(&edger, "/w/").await;
    assert_ne!(say(&mut new, "id").await, id);
    assert_eq!(say(&mut old, "id").await, id);
    let disable = edger.admin(Method::POST, "/workers/w/disable?version=1.0.0");
    edger.admin_ok(disable).await;
    assert!(next(&mut old).await.is_none());
    assert_eq!(say(&mut new, "still").await, "still");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn edger_ends_without_waiting_for_them() {
    let volume = Volume::new();
    add(&volume, "1.0.0", "", &wrangler());
    let mut edger = Edger::start(&volume).await;
    let mut socket = open(&edger, "/w/").await;
    say(&mut socket, "hello").await;
    let started = Instant::now();
    edger.signal("-TERM");
    assert!(next(&mut socket).await.is_none());
    let mut status = None;
    eventually("end of edger", || {
        status = edger.child.try_wait().unwrap();
        status.is_some()
    })
    .await;
    assert!(status.unwrap().success());
    let took = started.elapsed();
    assert!(took < Duration::from_secs(4), "{took:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_loop_in_a_message_does_not_last_after_the_client_left() {
    let (_volume, edger) = with_app("").await;
    let mut socket = open(&edger, "/w/").await;
    say(&mut socket, "hello").await;
    let pid = edger.workerds()[0];
    socket.send(Message::text("loop")).await.unwrap();
    drop(socket);
    // No visit notices it.
    eventually("end of the loop", || !is_running(pid)).await;
    until_open(&edger, "0").await;
    assert_eq!(edger.get("/w/id").await.0, 200);
}
