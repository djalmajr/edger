//! EDG-160: what the visits to an app feel while something else keeps the file
//! of the app secrets vault or of the managed database registry.
#![cfg(target_os = "linux")]

mod store_wait;

use std::fs;
use std::time::Duration;

use store_wait::*;

const SECRET: &str = "/api/admin/workers/page/secrets/TOKEN";
const SECRETS: &str = "/api/admin/workers/page/secrets";
const HELD: Duration = Duration::from_secs(4);

fn while_kept(
    edger: &Edger,
    file: &str,
    how: &str,
    calls: &[(&str, &str, &str)],
) -> (Vec<Reply>, Duration) {
    let other = kept(&edger.volume().path().join(file), how);
    let (replies, visit, _) = edger.meanwhile(ROOT_KEY, || {
        let other = other;
        std::thread::scope(|scope| {
            let all: Vec<_> = calls
                .iter()
                .map(|(method, path, body)| {
                    scope.spawn(move || edger.call(ROOT_KEY, method, path, body))
                })
                .collect();
            std::thread::sleep(HELD);
            other.execute_batch("COMMIT").unwrap();
            all.into_iter()
                .map(|one| one.join().unwrap())
                .collect::<Vec<_>>()
        })
    });
    for ((method, path, _), reply) in calls.iter().zip(&replies) {
        println!("{method} {path}: {} in {:?}", reply.status, reply.took);
    }
    println!("longest visit {visit:?}");
    (replies, visit)
}

#[test]
fn a_secret_that_waits_does_not_hold_the_visits() {
    for threads in [1, 2] {
        let edger = Edger::with_threads(threads);
        edger.done(ROOT_KEY, "PUT", SECRET, r#"{"value":"first"}"#);
        for (method, how) in [
            ("PUT", "BEGIN IMMEDIATE"),
            ("GET", "BEGIN EXCLUSIVE"),
            ("DELETE", "BEGIN IMMEDIATE"),
        ] {
            let path = if method == "GET" { SECRETS } else { SECRET };
            let call = (method, path, r#"{"value":"second"}"#);
            let (replies, visit) = while_kept(&edger, "vault.db", how, &[call]);
            let reply = &replies[0];
            assert_eq!(reply.status, 200, "{method}: {}", reply.body);
            assert!(
                reply.took > Duration::from_secs(3),
                "{method}: {:?}",
                reply.took
            );
            assert!(visit < VISIT, "{method}: a visit took {visit:?}");
        }
    }
}

/// The whole queue ends together, and what did not begin changed nothing.
#[test]
fn many_secrets_that_wait_end_within_the_time_of_one() {
    let edger = Edger::with_threads(2);
    let other = kept(&edger.volume().path().join("vault.db"), "BEGIN IMMEDIATE");
    let paths: Vec<_> = (0..8).map(|number| format!("{SECRET}_{number}")).collect();
    let replies: Vec<_> = std::thread::scope(|scope| {
        let edger = &edger;
        let all: Vec<_> = paths
            .iter()
            .map(|path| {
                let one =
                    scope.spawn(move || edger.call(ROOT_KEY, "PUT", path, r#"{"value":"v"}"#));
                std::thread::sleep(Duration::from_millis(500));
                one
            })
            .collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    for reply in &replies {
        assert_eq!(reply.status, 503, "{}", reply.body);
        assert_eq!(reply.body["code"], "STORE_ERROR");
        println!("{:?}", reply.took);
        // What each one waited in the queue counts.
        assert!(reply.took < WAIT / 2 + MARGIN, "{:?}", reply.took);
    }
    other.execute_batch("COMMIT").unwrap();
    let left = edger.done(ROOT_KEY, "GET", SECRETS, "");
    assert_eq!(left.as_array().unwrap().len(), 0, "{left}");
    edger.done(ROOT_KEY, "PUT", SECRET, r#"{"value":"after"}"#);
}

/// Another file at the path is refused, or used, by the routes too.
#[test]
fn a_replaced_vault_is_still_followed_by_the_routes() {
    let edger = Edger::with_threads(2);
    edger.done(ROOT_KEY, "PUT", SECRET, r#"{"value":"first"}"#);
    let path = |name: &str| edger.volume().path().join(name);
    let copy = format!("VACUUM INTO '{}'", path("copy.db").display());
    kept(&path("vault.db"), &copy);
    edger.done(ROOT_KEY, "DELETE", SECRET, "");
    fs::rename(path("vault.db"), path("away.db")).unwrap();
    let gone = edger.call(ROOT_KEY, "PUT", SECRET, r#"{"value":"lost"}"#);
    assert_eq!(
        (gone.status, &gone.body["code"]),
        (503, &"STORE_ERROR".into())
    );
    assert!(!path("vault.db").exists());
    fs::rename(path("copy.db"), path("vault.db")).unwrap();
    let there = edger.done(ROOT_KEY, "GET", SECRETS, "");
    assert_eq!(there[0]["name"], "TOKEN", "{there}");
}

#[test]
fn the_registry_does_not_hold_the_visits() {
    let dir = volume();
    let settings = managed_database(&dir);
    let mut edger = Edger::spawn(dir.clone(), "log", 1, &settings);
    edger.ready();
    let call = ("GET", "/api/admin/workers/page/database", "");
    let calls = [call; 6];
    let (replies, visit) = while_kept(&edger, "registry/registry.db", "BEGIN IMMEDIATE", &calls);
    for reply in replies {
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(reply.took > Duration::from_secs(3), "{:?}", reply.took);
    }
    assert!(visit < VISIT, "a visit took {visit:?}");
}
