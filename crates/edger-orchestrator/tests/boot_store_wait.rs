//! EDG-160: an instance starts while another one uses its databases.
#![cfg(target_os = "linux")]

mod store_wait;

use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use store_wait::*;

const WAITS: &str = "the start waits for it";

/// A volume that an instance used before.
fn used() -> Arc<tempfile::TempDir> {
    let edger = Edger::start();
    edger.done(
        ROOT_KEY,
        "PUT",
        "/api/admin/workers/page/secrets/TOKEN",
        r#"{"value":"v"}"#,
    );
    edger.volume()
}

fn lines_with(edger: &Edger, store: &str) -> usize {
    let log = edger.log();
    log.lines()
        .filter(|line| line.contains(WAITS) && line.contains(store))
        .count()
}

fn ended(edger: &mut Edger, within: Duration) -> ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = edger.child.try_wait().unwrap() {
            return status;
        }
        assert!(started.elapsed() < within, "{}", edger.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Twice as long as an operation of a running instance waits.
#[test]
fn the_start_waits_for_a_database_in_use() {
    for (file, store, other) in [
        ("keys.db", "console database", "app secrets vault"),
        ("vault.db", "app secrets vault", "console database"),
        (
            "registry/registry.db",
            "managed database registry",
            "console database",
        ),
    ] {
        let dir = used();
        let settings = managed_database(&dir);
        // It writes the registry for the first time.
        let mut before = Edger::spawn(dir.clone(), "first", 2, &settings);
        before.ready();
        drop(before);
        let keeper = kept(&dir.path().join(file), "BEGIN EXCLUSIVE");
        let started = Instant::now();
        let mut edger = Edger::spawn(dir, "second", 2, &settings);
        std::thread::sleep(Duration::from_secs(11));
        assert!(!edger.is_ready(), "{store}");
        assert!(edger.child.try_wait().unwrap().is_none(), "{}", edger.log());
        assert_eq!(lines_with(&edger, store), 1, "{}", edger.log());
        keeper.execute_batch("COMMIT").unwrap();
        edger.ready();
        println!("{store}: ready after {:?}", started.elapsed());
        assert_eq!(lines_with(&edger, store), 1, "{}", edger.log());
        assert_eq!(lines_with(&edger, other), 0, "{}", edger.log());
        // With everything that it has.
        edger.login("root");
        let secrets = "/api/admin/workers/page/secrets";
        let secrets = edger.done(ROOT_KEY, "GET", secrets, "");
        assert_eq!(secrets[0]["name"], "TOKEN", "{secrets}");
    }
}

/// Two real instances. The first one writes its two databases without a pause
/// for 30 s, and another program has each file for a longer moment, as a copy.
#[test]
fn an_instance_starts_next_to_one_that_writes_without_a_pause() {
    let first = Edger::start();
    let over = AtomicBool::new(false);
    let written = AtomicUsize::new(0);
    /// The writers end with the test, also when it fails.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let stop = Stop(&over);
        for writer in 0..4 {
            let (first, over, written) = (&first, &over, &written);
            scope.spawn(move || {
                let mut number = 0;
                while !over.load(Ordering::Relaxed) {
                    number += 1;
                    let (method, path, body) = if writer % 2 == 0 {
                        let body = key(&format!("key-{writer}-{number}"));
                        ("POST", "/api/admin/keys".to_string(), body)
                    } else {
                        let path = format!("/api/admin/workers/page/secrets/TOKEN_{writer}");
                        ("PUT", path, r#"{"value":"v"}"#.to_string())
                    };
                    let reply = first.call(ROOT_KEY, method, &path, &body);
                    if reply.status < 300 {
                        written.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        let started = Instant::now();
        let mut starts = 0;
        while started.elapsed() < Duration::from_secs(30) {
            let asked = Instant::now();
            let keepers = ["vault.db", "keys.db"]
                .map(|file| kept(&first.volume().path().join(file), "BEGIN IMMEDIATE"));
            let mut second = Edger::spawn(first.volume(), "second", 2, &[]);
            while lines_with(&second, "console database") == 0 {
                let ended = second.child.try_wait().unwrap().is_some();
                let waited = asked.elapsed();
                assert!(!ended && waited < PATIENCE, "{}", second.log());
                std::thread::sleep(Duration::from_millis(20));
            }
            for keeper in keepers {
                keeper.execute_batch("COMMIT").unwrap();
            }
            second.ready();
            starts += 1;
            assert_eq!(lines_with(&second, "console database"), 1);
            println!("start {starts}: ready in {:?}", asked.elapsed());
        }
        drop(stop);
        println!(
            "{} changes of the first one",
            written.load(Ordering::Relaxed)
        );
        assert!(starts >= 2);
    });
    assert!(written.into_inner() > 100);
}

#[test]
fn a_signal_ends_the_wait() {
    let dir = used();
    let _keeper = kept(&dir.path().join("keys.db"), "BEGIN EXCLUSIVE");
    let mut edger = Edger::spawn(dir, "second", 2, &[]);
    let started = Instant::now();
    while lines_with(&edger, "console database") == 0 {
        assert!(started.elapsed() < PATIENCE, "{}", edger.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    let asked = Instant::now();
    let pid = edger.child.id().to_string();
    let sent = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(sent.unwrap().success());
    let status = ended(&mut edger, Duration::from_secs(5));
    println!("ended {:?} after the signal", asked.elapsed());
    assert_eq!(status.code(), Some(143), "{}", edger.log());
}

/// All the databases share the 60 s, and then the start fails.
#[test]
fn the_wait_of_the_start_has_an_end() {
    let dir = used();
    let vault = kept(&dir.path().join("vault.db"), "BEGIN EXCLUSIVE");
    let _console = kept(&dir.path().join("keys.db"), "BEGIN EXCLUSIVE");
    let started = Instant::now();
    let mut edger = Edger::spawn(dir, "second", 2, &[]);
    std::thread::sleep(Duration::from_secs(20));
    vault.execute_batch("COMMIT").unwrap();
    let status = ended(&mut edger, Duration::from_secs(60));
    let took = started.elapsed();
    println!("ended after {took:?}");
    assert_eq!(status.code(), Some(1), "{}", edger.log());
    let time = Duration::from_secs(55)..Duration::from_secs(72);
    assert!(time.contains(&took), "{took:?}");
    let reason = "the console database is still in use by another instance";
    assert!(edger.log().contains(reason), "{}", edger.log());
}

/// (EDG-181) Also for the registry, and for the console without a root key,
/// where the password is the only credential.
#[test]
fn the_end_of_the_wait_names_the_database_in_use() {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let dir = used();
            let settings = managed_database(&dir);
            // It writes the registry for the first time.
            let mut before = Edger::spawn(dir.clone(), "first", 2, &settings);
            before.ready();
            drop(before);
            ends_in_use(
                dir,
                "registry/registry.db",
                "managed database registry",
                &settings,
            );
        });
        scope.spawn(|| {
            let no_root_key = [("ROOT_API_KEY", String::new())];
            ends_in_use(used(), "keys.db", "console database", &no_root_key);
        });
    });
}

#[track_caller]
fn ends_in_use(dir: Arc<tempfile::TempDir>, file: &str, store: &str, settings: &[(&str, String)]) {
    let _keeper = kept(&dir.path().join(file), "BEGIN EXCLUSIVE");
    let mut edger = Edger::spawn(dir, "second", 2, settings);
    let status = ended(&mut edger, Duration::from_secs(90));
    assert_eq!(status.code(), Some(1), "{}", edger.log());
    let reason = format!("the {store} is still in use by another instance");
    assert!(edger.log().contains(&reason), "{}", edger.log());
}
