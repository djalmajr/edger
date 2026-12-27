//! EDG-157: the database of the console cannot be read in time. That says
//! nothing about a credential: the answer is 503, never "invalid session" nor
//! "forbidden", and the credential works again afterwards.
#![cfg(target_os = "linux")]

mod store_wait;

use std::time::{Duration, Instant};

use serde_json::json;
use store_wait::*;

const CODE: &str = "CONSOLE_STORE_UNAVAILABLE";
const HELD: Duration = Duration::from_secs(8);

/// A request with more headers than the harness sends.
struct Call<'a> {
    what: &'static str,
    /// The credential, with the lines of the headers that it needs.
    token: String,
    method: &'a str,
    path: &'a str,
    body: String,
    /// The answer once the database can be read again.
    after: u16,
}

#[test]
fn an_unreadable_credential_is_a_503_and_works_afterwards() {
    let edger = Edger::with_threads(2);
    let session = edger.login("root");
    edger.new_user("op");
    // A new user first chooses a password.
    let chosen = json!({ "current": PASSWORD, "new": NEW_PASSWORD }).to_string();
    let path = "/api/admin/me/password";
    let operator = edger.done(&edger.login("op"), "POST", path, &chosen);
    let operator = operator["token"].as_str().unwrap().to_string();
    let made = edger.done(ROOT_KEY, "POST", "/api/admin/keys", &key("k"));
    let made = made["rawKey"].as_str().unwrap().to_string();
    let call = |what, token: &str, method, path, body: &str, after| Call {
        what,
        token: token.into(),
        method,
        path,
        body: body.into(),
        after,
    };
    let invoke = format!("{operator}\r\nx-edger-control-authorization: Bearer {ROOT_KEY}");
    let internal = format!("{session}\r\nx-edger-internal: true");
    let password = json!({ "current": NEW_PASSWORD, "new": NEW_PASSWORD }).to_string();
    let tools = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let calls = [
        call("session", &session, "GET", "/api/admin/session", "", 200),
        call("operator", &operator, "GET", "/api/admin/workers", "", 200),
        // Every unknown key is read too.
        call("key", &made, "GET", "/api/admin/workers", "", 200),
        call("metrics", &session, "GET", "/metrics", "", 200),
        // The same password again: the current one is right, so it is a 400.
        call(
            "password",
            &operator,
            "POST",
            "/api/admin/me/password",
            &password,
            400,
        ),
        call("mcp session", &session, "POST", "/api/mcp", tools, 200),
        call("mcp key", &made, "POST", "/api/mcp", tools, 200),
        call(
            "invoke",
            &invoke,
            "GET",
            "/api/admin/workers/page/invoke/index.html",
            "",
            200,
        ),
        call("internal visit", &internal, "GET", "/page/", "", 200),
        call("logout", &operator, "POST", "/api/admin/logout", "", 204),
    ];
    let other = edger.kept("BEGIN EXCLUSIVE");
    let replies: Vec<Reply> = std::thread::scope(|scope| {
        let edger = &edger;
        let asked = Instant::now();
        let all: Vec<_> = calls
            .iter()
            .map(|it| scope.spawn(move || edger.call(&it.token, it.method, it.path, &it.body)))
            .collect();
        let replies = all.into_iter().map(|one| one.join().unwrap()).collect();
        std::thread::sleep(HELD.saturating_sub(asked.elapsed()));
        replies
    });
    other.execute_batch("COMMIT").unwrap();
    let mut wrong = Vec::new();
    for (call, reply) in calls.iter().zip(&replies) {
        println!(
            "{}: {} {} in {:?}",
            call.what, reply.status, reply.body["code"], reply.took
        );
        if reply.status != 503 || reply.body["code"] != CODE {
            wrong.push(format!("{}: {} {}", call.what, reply.status, reply.body));
        }
    }
    for call in &calls {
        let reply = edger.call(&call.token, call.method, call.path, &call.body);
        if reply.status != call.after {
            wrong.push(format!(
                "{} afterwards: {} {}",
                call.what, reply.status, reply.body
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What does not exist answers as before, and as fast.
#[test]
fn a_credential_that_does_not_exist_is_refused_as_before() {
    let edger = Edger::with_threads(2);
    let session = edger.login("root");
    let login =
        |name: &str, password: &str| json!({ "username": name, "password": password }).to_string();
    let current = json!({ "current": "wrong", "new": NEW_PASSWORD }).to_string();
    let admin = "/api/admin/session";
    let marked = "ses-none\r\nx-edger-internal: true";
    for (what, token, method, path, body, status, code) in [
        ("session", "ses-none", "GET", admin, "", 401, "UNAUTHORIZED"),
        ("key", "egk_none", "GET", admin, "", 401, "UNAUTHORIZED"),
        (
            "mcp",
            "ses-none",
            "POST",
            "/api/mcp",
            "{}",
            401,
            "UNAUTHORIZED",
        ),
        (
            "user",
            "",
            "POST",
            "/api/admin/login",
            &login("nobody", PASSWORD),
            401,
            "UNAUTHORIZED",
        ),
        (
            "password",
            "",
            "POST",
            "/api/admin/login",
            &login("root", "wrong"),
            401,
            "UNAUTHORIZED",
        ),
        (
            "current password",
            &session,
            "POST",
            "/api/admin/me/password",
            &current,
            401,
            "UNAUTHORIZED",
        ),
        ("internal visit", marked, "GET", "/page/", "", 200, ""),
    ] {
        let mut took: Vec<_> = (0..3)
            .map(|_| {
                let reply = edger.call(token, method, path, body);
                assert_eq!(reply.status, status, "{what}: {}", reply.body);
                assert_eq!(reply.body["code"].as_str().unwrap_or(""), code, "{what}");
                reply.took
            })
            .collect();
        took.sort();
        println!("{what}: {status} {code}, median {:?}", took[1]);
        assert!(took[1] < MARGIN, "{what}: {took:?}");
    }
}
