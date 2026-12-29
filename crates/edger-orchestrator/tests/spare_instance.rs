//! EDG-164: the real binary with `EDGER_SPARE=on`. The ones that need `deno` are
//! `#[ignore]`d and never skip:
//!
//! `EDGER_DENO_BIN=... cargo test -p edger-orchestrator --test spare_instance -- --include-ignored`
#![cfg(target_os = "linux")]

#[path = "spare_lab/mod.rs"]
mod spare_lab;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use spare_lab::*;

// --- the switch ------------------------------------------------------------

/// How many times the busiest test kills the active one.
fn swaps() -> usize {
    std::env::var("EDGER_SPARE_SWAPS").map_or(8, |swaps| swaps.parse().unwrap())
}

#[derive(Debug)]
struct Failure {
    connected: Instant,
    at: Instant,
    what: String,
}

#[derive(Default)]
struct Visits {
    answered: usize,
    slowest: Duration,
    failures: Vec<Failure>,
    refused: usize,
}

fn visit(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.write_all(
        b"GET /page/ HTTP/1.1\r\nhost: localhost\r\naccept-encoding: identity\r\n\r\n",
    )?;
    let mut answer = Vec::new();
    let mut part = [0; 4096];
    loop {
        let read = stream.read(&mut part)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        answer.extend_from_slice(&part[..read]);
        let text = String::from_utf8_lossy(&answer);
        if text.contains("the page") {
            assert!(text.starts_with("HTTP/1.1 200"), "{text}");
            return Ok(());
        }
        assert!(
            !text.contains("\r\n\r\n") || text.contains(" 200 "),
            "{text}"
        );
    }
}

/// One client: a connection for each visit, or one for as long as it lasts.
///
/// A visit counts from its connection. The kernel makes that one alone while the
/// port is open, whoever accepts it later, and a closed port is a refusal. What it
/// can lose is the packet that asks for it, when the table of the firewall is full,
/// and then it asks again only after a whole second (EDG-173). How many the port
/// keeps is of `the_port_keeps_the_connections_that_nobody_accepts_yet`.
fn visit_until(stop: &AtomicBool, port: u16, keep: bool, visits: &Mutex<Visits>) {
    let mut kept: Option<(TcpStream, Instant)> = None;
    while !stop.load(Ordering::Relaxed) {
        let (mut stream, connected) = match kept.take() {
            Some(kept) => kept,
            None => {
                // Each connection stays in that table for two minutes.
                std::thread::sleep(Duration::from_millis(10));
                let asked = Instant::now();
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                match TcpStream::connect(address) {
                    Ok(stream) => (stream, asked),
                    Err(_) => {
                        visits.lock().unwrap().refused += 1;
                        continue;
                    }
                }
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let started = Instant::now();
        let done = visit(&mut stream);
        let mut visits = visits.lock().unwrap();
        match done {
            Ok(()) => {
                visits.answered += 1;
                visits.slowest = visits.slowest.max(started.elapsed());
                kept = keep.then_some((stream, connected));
            }
            Err(error) => visits.failures.push(Failure {
                connected,
                at: Instant::now(),
                what: error.to_string(),
            }),
        }
    }
}

/// W1: nobody is refused, nobody waits for a second, and only what was in the
/// process that died is lost.
#[test]
fn a_killed_instance_costs_only_what_it_was_serving() {
    let volume = Volume::new();
    volume.page("page", "the page");
    // Only what the lab reads: the lines of each visit would fill the disk.
    let quiet = "edger_orchestrator::spare=info,edger_orchestrator::server=info";
    let edger = Edger::start(&volume, &[("EDGER_LOG", quiet)]);
    let visits = Mutex::new(Visits::default());
    let stop = AtomicBool::new(false);
    let mut kills = Vec::new();
    std::thread::scope(|scope| {
        for client in 0..16 {
            let (stop, visits, port) = (&stop, &visits, edger.port());
            scope.spawn(move || visit_until(stop, port, client % 2 == 0, visits));
        }
        let _stop = StopOnDrop(&stop);
        for _ in 0..swaps() {
            edger.wait_spare();
            std::thread::sleep(Duration::from_millis(150));
            let before = Instant::now();
            let taken = edger.kill_active();
            kills.push((before, Instant::now()));
            edger.wait_accepting(taken);
        }
        std::thread::sleep(Duration::from_millis(300));
    });
    let visits = visits.into_inner().unwrap();
    println!(
        "{} kills: {} visits answered, {} lost, {} refused, the longest took {:?}",
        kills.len(),
        visits.answered,
        visits.failures.len(),
        visits.refused,
        visits.slowest
    );
    assert_eq!(visits.refused, 0);
    assert!(visits.answered > 100 * kills.len());
    let log = edger.log();
    let takeovers: Vec<_> = log
        .lines()
        .filter(|l| l.contains("took its place"))
        .collect();
    assert!(
        visits.slowest < Duration::from_secs(1),
        "{:?}; {takeovers:#?}",
        visits.slowest
    );
    assert!(visits.failures.len() <= 16 * kills.len());
    for failure in &visits.failures {
        assert!(
            kills
                .iter()
                .any(|(before, after)| failure.connected <= *after && failure.at >= *before),
            "not in a process that was killed: {}, {failure:?}",
            failure.what
        );
    }
}

/// W3: what the active one changed right before its end is in the first answer
/// after it. The spare had loaded everything as it was.
#[test]
fn the_first_answer_after_the_end_has_the_last_changes() {
    let volume = Volume::new();
    volume.page("removed", "still here");
    volume.page("kept", "kept");
    let edger = Edger::start(&volume, &[]);
    for (version, text) in [("1.0.0", "first"), ("2.0.0", "second")] {
        edger.install(&page_zip("two", version, text));
    }
    let revoked = edger.create_key("goes");
    let kept_key = edger.create_key("stays");
    let ended = edger.login();
    // The spare that will take over knows all of the above, the key included.
    let taken = edger.kill_active();
    edger.wait_accepting(taken);
    edger.wait_spare();
    assert_eq!(edger.status_as(&revoked.0, "/api/admin/workers"), 200);

    let session = edger.login();
    edger.ok("POST", "/api/admin/workers/two/promote?version=1.0.0", b"");
    edger.ok(
        "POST",
        "/api/admin/workers/removed/disable?version=1.0.0",
        b"",
    );
    edger.ok(
        "PUT",
        "/api/admin/workers/kept/secrets/TOKEN",
        json!({ "value": "new" }).to_string().as_bytes(),
    );
    edger.ok(
        "POST",
        &format!("/api/admin/keys/{}/revoke", revoked.1),
        b"",
    );
    let out = edger
        .call_as(&ended, "POST", "/api/admin/logout", b"")
        .unwrap();
    assert!(out.status < 300, "{out:?}");
    edger.install(&page_zip("late", "1.0.0", "late page"));

    edger.kill_active();
    // All of them wait together for the first answers.
    std::thread::scope(|scope| {
        let edger = &edger;
        let expect = |path: &'static str, token: String, status: u16, text: &'static str| {
            scope.spawn(move || {
                let reply = edger.call_as(&token, "GET", path, b"").unwrap();
                assert_eq!(reply.status, status, "{path}: {reply:?}");
                assert!(reply.body.contains(text), "{path}: {reply:?}");
            })
        };
        let root = || ROOT_KEY.to_string();
        let answers = [
            expect("/late/", root(), 200, "late page"),
            expect("/two/", root(), 200, "first"),
            expect("/removed/", root(), 404, ""),
            expect("/api/admin/workers/kept/secrets", root(), 200, "TOKEN"),
            expect("/api/admin/workers", revoked.0.clone(), 401, ""),
            expect("/api/admin/workers", kept_key.0.clone(), 200, "late"),
            expect("/api/admin/session", session, 200, "root"),
            expect("/api/admin/session", ended, 401, ""),
        ];
        for answer in answers {
            answer.join().unwrap();
        }
    });
    let events = edger.ok("GET", "/api/admin/observability/events?limit=200", b"");
    let events = events.json();
    let takeover = events["events"]
        .as_array()
        .unwrap_or_else(|| panic!("{events}"))
        .iter()
        .find(|event| event["kind"] == "instance.takeover")
        .unwrap_or_else(|| panic!("no event: {events}"));
    assert_eq!(takeover["code"], "crash");
    assert_eq!(takeover["outcome"], "completed");
    assert!(takeover["durationMs"].as_u64().is_some_and(|ms| ms < 1000));
}

/// Z2: a spare neither has the lock nor answers, however long the active one is
/// there, and `/metrics` of the active one tells about it.
#[test]
fn the_spare_is_silent_until_it_is_asked() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    edger.wait_metric("edger_spare_ready 1");
    let (active, spare) = (edger.active(), edger.spare().unwrap());
    let lock = volume.path("apps/.edger/leader.lock");
    let has_lock = |pid| open_files(pid).contains(&lock);
    for _ in 0..40 {
        assert!(has_lock(active) && !has_lock(spare));
        std::thread::sleep(Duration::from_millis(50));
        assert!(edger.metrics().contains("\nedger_leader 1\n"));
    }
    let log = edger.log();
    let second: Vec<_> = log.lines().filter(|l| l.ends_with(" instance=2")).collect();
    assert!(!second.is_empty(), "{log}");
    assert!(
        !second.iter().any(|line| line.contains("listening")),
        "{log}"
    );
    assert!(
        log.contains("edger listening config.addr=127.0.0.1"),
        "{log}"
    );
    assert!(log.lines().any(|line| line.ends_with(" instance=guardian")));
    signal(spare, "KILL");
    edger.wait_metric("edger_spare_ready 0");
    edger.wait_metric("edger_spare_ready 1");
    assert_eq!(
        edger.active(),
        active,
        "the end of the spare changes nothing"
    );
}

/// Where the lock does not work the active one leads without it, and so does who
/// takes its place.
#[test]
fn the_spare_takes_over_where_the_lock_does_not_work() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let state = volume.path("apps/.edger");
    fs::create_dir(&state).unwrap();
    std::os::unix::fs::symlink(volume.path("elsewhere"), state.join("leader.lock")).unwrap();
    let edger = Edger::start(&volume, &[]);
    edger.wait_metric("edger_leader 1");
    edger.wait_spare();
    edger.kill_active();
    assert!(edger.metrics().contains("\nedger_leader 1\n"));
    edger.install(&page_zip("late", "1.0.0", "late page"));
    assert_eq!(edger.ok("GET", "/late/", b"").body, "late page");
}

/// Z2: the lock gets free while the active one, on standby, cannot take it. Its
/// spare could, and it must not.
#[test]
fn the_spare_leaves_a_free_lock_alone() {
    use rustix::fs::{flock, FlockOperation};
    let volume = Volume::new();
    fs::create_dir(volume.path("apps/.edger")).unwrap();
    let lock = fs::File::create(volume.path("apps/.edger/leader.lock")).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    assert!(edger.metrics().contains("\nedger_leader 0\n"));
    signal(edger.active(), "STOP");
    flock(&lock, FlockOperation::Unlock).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    flock(&lock, FlockOperation::NonBlockingLockExclusive).expect("nobody took it");
    flock(&lock, FlockOperation::Unlock).unwrap();
    signal(edger.active(), "CONT");
    edger.wait_metric("edger_leader 1");
}

// --- hang ------------------------------------------------------------------

/// W2: a process that is stopped, and one whose async runtime is.
#[test]
fn an_instance_that_hangs_is_replaced() {
    for runtime_only in [false, true] {
        let volume = Volume::new();
        volume.page("page", "the page");
        let edger = Edger::start(&volume, &[]);
        edger.wait_spare();
        // After its first answer to the guardian.
        std::thread::sleep(Duration::from_secs(1));
        let hung = edger.active();
        let started = Instant::now();
        let stopped = runtime_only.then(|| StoppedThreads::of(hung, "tokio-rt-worker"));
        if !runtime_only {
            signal(hung, "STOP");
        }
        // A connection of its own until one is answered: the ones that the hung
        // one accepted are lost with it.
        let answered = loop {
            assert!(started.elapsed() < PATIENCE, "{}", edger.log());
            if edger
                .try_call(Duration::from_secs(1), "GET", "/page/")
                .is_some_and(|reply| reply.body.contains("the page"))
            {
                break started.elapsed();
            }
        };
        println!("runtime only: {runtime_only}, replaced after {answered:?}");
        assert!(answered > Duration::from_secs(8), "{answered:?}");
        // Each time that the guardian itself stopped, the count began again.
        let late: Duration = edger
            .fields("the guardian itself did not run", "late_ms")
            .into_iter()
            .map(|late| Duration::from_secs(10) + Duration::from_millis(late))
            .sum();
        assert!(answered < Duration::from_secs(12) + late, "{answered:?}");
        assert_ne!(edger.active(), hung);
        assert!(edger.log().contains("reason=\"hang\""), "{}", edger.log());
        drop(stopped);
    }
}

/// One that was told to take over and never says that it accepts connections: it
/// is known by its channel, for it never answered through the port.
#[test]
fn an_instance_that_never_takes_over_is_replaced() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    signal(edger.spare().unwrap(), "STOP");
    let started = Instant::now();
    let stuck = edger.kill_active();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    let took = started.elapsed();
    println!("replaced after {took:?}");
    assert!(took < Duration::from_secs(12), "{took:?}");
    assert!(!is_alive(stuck));
}

/// Z6: a hang with nothing to take its place is left alone.
#[test]
fn an_instance_that_hangs_without_a_spare_is_not_killed() {
    let volume = Volume::new();
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    // Loaded and mute, which is not ready.
    signal(edger.spare().unwrap(), "STOP");
    edger.wait_metric("edger_spare_ready 0");
    let hung = edger.active();
    signal(hung, "STOP");
    wait_until(
        "the notice",
        || edger.log().contains("nothing can take its place"),
        || edger.log(),
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(is_alive(hung));
    signal(hung, "CONT");
    assert_eq!(edger.ok("GET", "/livez", b"").status, 200);
    assert_eq!(edger.active(), hung);
}

// --- orphans ---------------------------------------------------------------

/// W5: a `release` and a bundle in progress, with what they started, and who
/// could have the port or the channel.
#[test]
fn nothing_that_the_dead_instance_started_goes_on() {
    let volume = Volume::new();
    volume.page("page", "the page");
    // Bundles for ever, with a process of its own that ignores its parent.
    let deno = volume.bundled(
        "case \"$1\" in --version) echo 'deno 2.5.0';; *) (sleep 300 & sleep 300); sleep 300;; esac",
    );
    let edger = Edger::start(&volume, &[("EDGER_DENO_BIN", &deno)]);
    edger.wait_spare();
    // Only the first time: the takeover runs it again.
    let started = volume.path("released");
    let release = format!(
        "release: \"[ -e {0} ] && exit; echo x > {0}; (setsid sleep 300 &) ; sleep 300\"\n",
        started.display()
    );
    std::thread::scope(|scope| {
        let edger = &edger;
        let package = page_zip_with("slow", "1.0.0", "slow", &release);
        scope
            .spawn(move || edger.call_as(ROOT_KEY, "POST", "/api/admin/workers/install", &package));
        scope.spawn(move || edger.call_as(ROOT_KEY, "GET", "/bundled/", b""));
        wait_until(
            "both",
            || {
                let names = names_below(edger.guardian());
                started.exists() && names.iter().filter(|name| *name == "sleep").count() >= 4
            },
            || edger.log(),
        );
        let active = edger.active();
        // The orphans of the `release` are already children of the guardian.
        let instances = [active, edger.spare().unwrap()];
        let mut below = descendants(edger.guardian());
        below.retain(|pid| !instances.contains(pid));
        assert!(below.len() >= 6, "{below:?}");
        let private = sockets(active);
        for pid in &below {
            assert!(
                sockets(*pid).is_disjoint(&private),
                "a child has the port or the channel"
            );
        }
        let taken = edger.kill_active();
        edger.wait_accepting(taken);
        let left: Vec<_> = below.iter().filter(|pid| is_alive(**pid)).collect();
        assert!(left.is_empty(), "{left:?} of {below:?}\n{}", edger.log());
    });
}

/// What a `release` of the active one left on purpose goes on when only the spare
/// ends, and not after the active one.
#[test]
fn the_end_of_the_spare_stops_nothing_of_the_active_one() {
    let volume = Volume::new();
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    let quiet = "sleep 300 >/dev/null 2>&1 </dev/null &";
    let release = format!("release: \"({quiet}) ; (setsid {quiet})\"\n");
    edger.install(&page_zip_with("left", "1.0.0", "left", &release));
    // They are orphans, so they are below the guardian.
    let left: Vec<_> = descendants(edger.guardian())
        .into_iter()
        .filter(|pid| name_of(*pid).as_deref() == Some("sleep"))
        .collect();
    assert_eq!(left.len(), 2);
    signal(edger.spare().unwrap(), "KILL");
    edger.wait_started(3);
    assert!(left.iter().all(|pid| is_alive(*pid)), "{}", edger.log());
    edger.wait_spare();
    edger.kill_active();
    assert!(!left.iter().any(|pid| is_alive(*pid)), "{}", edger.log());
}

/// The end of the guardian is the end of both, and of a bundle in progress.
#[test]
fn the_instances_end_with_the_guardian() {
    let volume = Volume::new();
    let deno =
        volume.bundled("case \"$1\" in --version) echo 'deno 2.5.0';; *) exec sleep 300;; esac");
    let mut edger = Edger::start(&volume, &[("EDGER_DENO_BIN", &deno)]);
    edger.wait_spare();
    let mut visit = TcpStream::connect((Ipv4Addr::LOCALHOST, edger.port())).unwrap();
    visit
        .write_all(b"GET /bundled/ HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .unwrap();
    wait_until(
        "bundle",
        || names_below(edger.active()).contains(&"sleep".to_string()),
        || edger.log(),
    );
    let all = descendants(edger.guardian());
    assert!(all.len() >= 3, "{all:?}");
    edger.kill_guardian();
    wait_until(
        "the end of all",
        || !all.iter().any(|pid| is_alive(*pid)),
        || edger.log(),
    );
}

// --- bad moments -----------------------------------------------------------

/// W6: the active one ends while the spare loads, and again right after that.
#[test]
fn two_ends_in_a_row_and_one_during_the_load_of_the_spare() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    // Not ready yet.
    let first = edger.kill_active_now();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    let second = edger.active();
    assert_ne!(first, second);
    edger.kill_active_now();
    let started = Instant::now();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    println!("the second end in a row cost {:?}", started.elapsed());
    edger.wait_spare();
    edger.wait_metric("edger_leader 1");
}

/// W6: the takeover cannot read the vault. The connections wait for five seconds
/// at most, and the end of that instance in the middle of it is one more.
#[test]
fn a_takeover_that_waits_does_not_hold_the_connections_for_ever() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    edger.ok(
        "PUT",
        "/api/admin/workers/page/secrets/TOKEN",
        json!({ "value": "x" }).to_string().as_bytes(),
    );
    edger.wait_spare();
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let started = Instant::now();
    let taken = edger.kill_active();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    let waited = started.elapsed();
    assert!(waited > Duration::from_millis(4500), "{waited:?}");
    assert!(waited < Duration::from_secs(7), "{waited:?}");
    assert_eq!(edger.active(), taken);
    assert!(edger.log().contains("could not be read again in time"));
    assert!(
        edger.metrics().contains("\nedger_leader 0\n"),
        "it did not read the state"
    );
    let refused = edger
        .call_as(
            ROOT_KEY,
            "POST",
            "/api/admin/workers/page/disable?version=1.0.0",
            b"",
        )
        .unwrap();
    assert_eq!(refused.status, 503, "{refused:?}");
    vault.execute_batch("COMMIT").unwrap();
    edger.wait_metric("edger_leader 1");

    // Killed in the middle of it.
    edger.wait_spare();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    edger.kill_active();
    std::thread::sleep(Duration::from_millis(500));
    edger.kill_active_now();
    vault.execute_batch("COMMIT").unwrap();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    edger.wait_metric("edger_leader 1");
}

/// W6: a spare that never starts is tried again, later each time, and costs the
/// active one nothing.
#[test]
fn a_spare_that_does_not_start_is_tried_again_after_a_wait() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    let (core, aside) = (volume.path("core"), volume.path("core-aside"));
    // The start of an instance aborts without its core apps.
    fs::rename(&core, &aside).unwrap();
    signal(edger.spare().unwrap(), "KILL");
    let waits = || -> Vec<u64> { edger.fields("starts after a wait", "wait_ms") };
    wait_until("three failures", || waits().len() >= 3, || edger.log());
    assert_eq!(waits()[..3], [1000, 2000, 4000][..]);
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    assert!(edger.metrics().contains("\nedger_spare_ready 0\n"));
    fs::rename(&aside, &core).unwrap();
    edger.wait_metric("edger_spare_ready 1");
}

/// The wait of the spare is of the spare: when the active one ends during it,
/// another one starts at once.
#[test]
fn the_wait_of_the_spare_does_not_hold_an_active_one() {
    std::thread::scope(|scope| {
        for case in ["memory", "memory and end at once", "failures"] {
            scope.spawn(move || {
                let volume = Volume::new();
                volume.page("page", "the page");
                let edger = Edger::start(&volume, &[]);
                edger.wait_spare();
                let waits = || edger.fields("starts after a wait", "wait_ms");
                if case == "failures" {
                    let (core, aside) = (volume.path("core"), volume.path("core-aside"));
                    fs::rename(&core, &aside).unwrap();
                    signal(edger.spare().unwrap(), "KILL");
                    wait_until(
                        "a long wait",
                        || waits().last() == Some(&8000),
                        || edger.log(),
                    );
                    fs::rename(&aside, &core).unwrap();
                } else {
                    edger.say_as_active("memory\n");
                    if case == "memory" {
                        wait_until("a long wait", || !waits().is_empty(), || edger.log());
                        assert_eq!(waits(), [30_000]);
                    }
                }
                let started = Instant::now();
                edger.kill_active_now();
                assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
                let took = started.elapsed();
                println!("{case}: the next one answered after {took:?}");
                assert!(took < Duration::from_secs(5), "{case}: {took:?}");
                edger.wait_metric("edger_leader 1");
                if case == "failures" {
                    // And then the spare, without the rest of that wait.
                    edger.wait_metric("edger_spare_ready 1");
                    return;
                }
                if edger.log().contains("takes the place of the active one") {
                    // The end was seen before the message: the spare was still whole.
                    assert_eq!(case, "memory and end at once");
                    assert_eq!(edger.log().matches("the active instance ended").count(), 1);
                    return;
                }
                // The memory did not come back with it: the spare still waits.
                let left = || waits().last().copied().unwrap_or(30_000);
                wait_until("the rest", || left() < 30_000, || edger.log());
                assert!(left() > 20_000, "{case}: {}", left());
                std::thread::sleep(Duration::from_secs(2));
                assert_eq!(edger.spare(), None, "{case}");
            });
        }
    });
}

/// Both were already gone when the guardian looked: the dead spare does not take
/// the place, and another active one starts.
#[test]
fn a_spare_that_ended_with_the_active_one_does_not_take_the_place() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    let (active, spare) = (edger.active(), edger.spare().unwrap());
    signal(edger.guardian(), "STOP");
    signal(spare, "KILL");
    signal(active, "KILL");
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    signal(edger.guardian(), "CONT");
    assert_eq!(edger.ok("GET", "/page/", b"").body, "the page");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    let log = edger.log();
    assert!(!log.contains("takes the place of the active one"), "{log}");
    assert_eq!(log.matches("the active instance ended").count(), 1, "{log}");
    edger.wait_metric("edger_spare_ready 1");
}

/// The silence that the guardian could not hear does not count, and it says so.
#[test]
fn a_guardian_that_did_not_run_says_so_and_replaces_nobody() {
    let volume = Volume::new();
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    let active = edger.active();
    signal(edger.guardian(), "STOP");
    std::thread::sleep(Duration::from_millis(2500));
    signal(edger.guardian(), "CONT");
    let late = || edger.fields("the guardian itself did not run", "late_ms");
    wait_until("the late look", || !late().is_empty(), || edger.log());
    assert!(late()[0] >= 2400, "{:?}", late());
    assert_eq!(edger.active(), active);
}

/// Z4 and Z5: an active one that never was ready, and both ends before any is.
#[test]
fn the_guardian_ends_when_nobody_can_serve() {
    let volume = Volume::new();
    let (core, aside) = (volume.path("core"), volume.path("core-aside"));
    fs::rename(&core, &aside).unwrap();
    let mut alone = Edger::spawn(&volume, &[("EDGER_SPARE", "off")]);
    let alone = (alone.wait_exit(), alone.log());
    let mut edger = Edger::spawn(&volume, &[]);
    assert_eq!(edger.wait_exit(), alone.0, "{}", edger.log());
    for log in [edger.log(), alone.1] {
        assert!(log.lines().any(|line| line.starts_with("Error: ")), "{log}");
    }
    assert_eq!(edger.log().matches("instance started").count(), 1);

    fs::rename(&aside, &core).unwrap();
    let mut edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    fs::rename(&core, &aside).unwrap();
    signal(edger.spare().unwrap(), "KILL");
    // Meanwhile no spare can start.
    wait_until(
        "a failure",
        || edger.log().contains("wait_ms=2000"),
        || edger.log(),
    );
    edger.kill_active_now();
    let code = edger.wait_exit();
    assert!(
        code.is_some_and(|code| code != 0),
        "{code:?}\n{}",
        edger.log()
    );
    edger.assert_nobody_left();
}

/// Z5: the active one and then the spare that was loading. Nothing else starts.
#[test]
fn the_guardian_ends_with_a_spare_that_was_not_ready() {
    let volume = Volume::new();
    let mut edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    signal(edger.spare().unwrap(), "KILL");
    edger.wait_started(3);
    let loading = edger.spare().unwrap();
    edger.kill_active_now();
    wait_until(
        "the end of the active one",
        || edger.log().contains("the active instance ended"),
        || edger.log(),
    );
    signal(loading, "KILL");
    assert_eq!(edger.wait_exit(), Some(137), "{}", edger.log());
    assert_eq!(edger.log().matches("instance started").count(), 3);
    edger.assert_nobody_left();
}

/// Z8 and W6: the signal of the operator at each moment.
#[test]
fn a_signal_ends_everything_whenever_it_comes() {
    let blocked = |volume: &Volume| {
        let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
        vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
        vault
    };
    let moments = [
        "both ready",
        "spare loading",
        "nobody is active",
        "during the takeover",
    ];
    std::thread::scope(|scope| {
        for moment in moments {
            scope.spawn(move || {
                let volume = Volume::new();
                volume.page("page", "the page");
                let mut edger = Edger::start(&volume, &[]);
                let mut held = None;
                match moment {
                    "both ready" => edger.wait_spare(),
                    "spare loading" => {
                        // It waits for the vault.
                        edger.wait_spare();
                        held = Some(blocked(&volume));
                        signal(edger.spare().unwrap(), "KILL");
                        edger.wait_started(3);
                    }
                    "nobody is active" => {
                        edger.wait_spare();
                        held = Some(blocked(&volume));
                        signal(edger.spare().unwrap(), "KILL");
                        edger.wait_started(3);
                        edger.kill_active_now();
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    _ => {
                        edger.wait_spare();
                        held = Some(blocked(&volume));
                        edger.kill_active();
                        std::thread::sleep(Duration::from_millis(300));
                    }
                }
                let started = Instant::now();
                edger.signal_guardian("TERM");
                let code = edger.wait_exit();
                let took = started.elapsed();
                println!("{moment}: exit {code:?} after {took:?}");
                let expected = if moment == "nobody is active" { 143 } else { 0 };
                assert_eq!(code, Some(expected), "{moment}\n{}", edger.log());
                assert!(took < Duration::from_secs(15), "{moment}: {took:?}");
                edger.assert_nobody_left();
                drop(held);
            });
        }
    });
}

// --- two of them -----------------------------------------------------------

/// W7: an update, each side with its guardian: one leader, and nobody else of
/// the four has the lock.
#[test]
fn two_guardians_on_one_volume_have_one_leader() {
    let volume = Volume::new();
    volume.page("page", "the page");
    let mut old = Edger::start(&volume, &[]);
    old.wait_spare();
    let new = Edger::start(&volume, &[]);
    new.wait_spare();
    let leads = |edger: &Edger| edger.metrics().contains("\nedger_leader 1\n");
    assert!(leads(&old) && !leads(&new));
    assert_eq!(new.ok("GET", "/page/", b"").body, "the page");

    // An instance of the new one ends: its spare serves at once, on standby.
    let started = Instant::now();
    new.kill_active();
    assert_eq!(new.ok("GET", "/page/", b"").body, "the page");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(leads(&old) && !leads(&new));

    // The leader ends without a word: one of the two takes the lock.
    new.wait_spare();
    let taken = old.kill_active();
    old.wait_accepting(taken);
    wait_until("one leader", || leads(&old) != leads(&new), || old.log());
    let leader_of_old = leads(&old);

    old.signal_guardian("TERM");
    assert_eq!(old.wait_exit(), Some(0), "{}", old.log());
    new.wait_metric("edger_leader 1");
    println!("the old side led after the end of its active one: {leader_of_old}");
    new.install(&page_zip("late", "1.0.0", "late page"));
    assert_eq!(new.ok("GET", "/late/", b"").body, "late page");
}

/// Another instance, for the lock: it leads for as long as it has it.
fn lead_instead(volume: &Volume) -> fs::File {
    use rustix::fs::{flock, FlockOperation};
    let lock = fs::File::open(volume.path("apps/.edger/leader.lock")).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    lock
}

/// The active one ends and `other` gets the lock before its spare can try it.
fn lose_the_lock(edger: &Edger, volume: &Volume) -> fs::File {
    let spare = edger.spare().unwrap();
    signal(spare, "STOP");
    edger.kill_active();
    let lock = lead_instead(volume);
    signal(spare, "CONT");
    lock
}

/// A spare that does not lead serves what is on the volume, not what it loaded
/// at its start, and its first connection waits for that.
#[test]
fn a_spare_that_does_not_lead_reads_the_state_again() {
    let volume = Volume::new();
    volume.page("page", "first");
    volume.page("gone", "gone");
    let edger = Edger::start(&volume, &[]);
    let secret = json!({ "value": "x" }).to_string();
    let secret_path = "/api/admin/workers/page/secrets/TOKEN";
    edger.ok("PUT", secret_path, secret.as_bytes());
    edger.wait_spare();
    edger.install(&page_zip("page", "2.0.0", "second"));
    edger.ok("POST", "/api/admin/workers/gone/disable?version=1.0.0", b"");
    // The state cannot be read for a while.
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let lock = lose_the_lock(&edger, &volume);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| edger.ok("GET", "/page/", b"").body);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!first.is_finished(), "it accepted before it read");
        vault.execute_batch("COMMIT").unwrap();
        assert_eq!(first.join().unwrap(), "second");
    });
    assert_eq!(edger.status_as(ROOT_KEY, "/gone/"), 404);
    assert!(edger.metrics().contains("\nedger_leader 0\n"));
    let refused = edger.call_as(ROOT_KEY, "PUT", secret_path, secret.as_bytes());
    assert_eq!(refused.unwrap().status, 503);
    // It leads once it can, as any instance on standby.
    drop(lock);
    edger.wait_metric("edger_leader 1");
    edger.ok("PUT", secret_path, secret.as_bytes());
}

/// The limit is the one of a takeover, and the state is still read after it.
#[test]
fn a_spare_that_does_not_lead_waits_five_seconds_at_most() {
    let volume = Volume::new();
    volume.page("page", "first");
    let edger = Edger::start(&volume, &[]);
    edger.ok(
        "PUT",
        "/api/admin/workers/page/secrets/TOKEN",
        json!({ "value": "x" }).to_string().as_bytes(),
    );
    edger.wait_spare();
    edger.install(&page_zip("page", "2.0.0", "second"));
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let started = Instant::now();
    let _lock = lose_the_lock(&edger, &volume);
    assert_eq!(edger.ok("GET", "/page/", b"").body, "first");
    let waited = started.elapsed();
    assert!(waited > Duration::from_millis(4500), "{waited:?}");
    assert!(waited < Duration::from_secs(7), "{waited:?}");
    assert!(edger.log().contains("could not be read again in time"));
    vault.execute_batch("COMMIT").unwrap();
    wait_until(
        "the new version",
        || edger.ok("GET", "/page/", b"").body == "second",
        || edger.log(),
    );
    assert!(edger.metrics().contains("\nedger_leader 0\n"));
}

/// The other instance leaves in the middle of that reading: this one leads, and
/// its first answer is already the last state.
#[test]
fn a_lock_that_gets_free_during_the_reading_is_taken() {
    let volume = Volume::new();
    volume.page("page", "first");
    let edger = Edger::start(&volume, &[]);
    let secret = json!({ "value": "x" }).to_string();
    let secret_path = "/api/admin/workers/page/secrets/TOKEN";
    edger.ok("PUT", secret_path, secret.as_bytes());
    edger.wait_spare();
    edger.install(&page_zip("page", "2.0.0", "second"));
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let lock = lose_the_lock(&edger, &volume);
    let said = "another instance has the leader lock";
    wait_until("the reading", || edger.log().contains(said), || edger.log());
    std::thread::sleep(Duration::from_millis(300));
    drop(lock);
    std::thread::sleep(Duration::from_millis(300));
    vault.execute_batch("COMMIT").unwrap();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "second");
    edger.wait_metric("edger_leader 1");
    edger.ok("PUT", secret_path, secret.as_bytes());
}

/// A reading that fails is tried again, and the first connection waits for it.
#[test]
fn a_spare_that_does_not_lead_tries_the_reading_again() {
    let volume = Volume::new();
    volume.page("page", "first");
    let edger = Edger::start(&volume, &[]);
    edger.ok(
        "PUT",
        "/api/admin/workers/page/secrets/TOKEN",
        json!({ "value": "x" }).to_string().as_bytes(),
    );
    edger.wait_spare();
    edger.install(&page_zip("page", "2.0.0", "second"));
    let vault = rusqlite::Connection::open(volume.path("apps/.edger/app-secrets.db")).unwrap();
    vault
        .execute_batch("ALTER TABLE app_secrets RENAME COLUMN nonce TO hidden")
        .unwrap();
    let _lock = lose_the_lock(&edger, &volume);
    wait_until(
        "the first try",
        || {
            edger
                .log()
                .contains("on standby with the apps already loaded")
        },
        || edger.log(),
    );
    vault
        .execute_batch("ALTER TABLE app_secrets RENAME COLUMN hidden TO nonce")
        .unwrap();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "second");
    assert!(edger.metrics().contains("\nedger_leader 0\n"));
}

/// A lock that cannot be opened says so, and says nothing of another instance.
#[test]
fn a_lock_without_permission_is_said_as_it_is() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: root opens a file without permission");
        return;
    }
    let volume = Volume::new();
    volume.page("page", "first");
    let edger = Edger::start(&volume, &[]);
    edger.wait_spare();
    edger.install(&page_zip("page", "2.0.0", "second"));
    let lock = volume.path("apps/.edger/leader.lock");
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
    edger.kill_active();
    assert_eq!(edger.ok("GET", "/page/", b"").body, "second");
    let log = edger.log();
    assert!(
        log.contains("the leader lock is there and cannot be opened"),
        "{log}"
    );
    assert!(
        !log.contains("another instance has the leader lock"),
        "{log}"
    );
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    edger.wait_metric("edger_leader 1");
}

// --- off -------------------------------------------------------------------

/// W9 and Z11.
#[test]
fn without_the_option_there_is_one_process() {
    for value in [None, Some("off"), Some("sideways")] {
        let volume = Volume::new();
        let mut env = vec![];
        env.extend(value.map(|value| ("EDGER_SPARE", value)));
        let edger = Edger::start_alone(&volume, &env);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(descendants(edger.guardian()).is_empty(), "{value:?}");
        assert!(!edger.metrics().contains("edger_spare"), "{value:?}");
        let log = edger.log();
        assert!(!log.contains(" instance="), "{log}");
        assert_eq!(
            log.contains("EDGER_SPARE"),
            value == Some("sideways"),
            "{log}"
        );
    }
}

// --- with Deno -------------------------------------------------------------

/// W5 and Z8: an app in a loop does not see that its EdgeR is gone. Without the
/// option too (EDG-155).
#[test]
#[ignore = "needs deno"]
fn an_app_in_a_loop_ends_with_its_instance() {
    for (engine, killed) in [
        ("deno", "active"),
        ("deno", "guardian"),
        ("deno", "alone"),
        ("bridge", "active"),
        ("bridge", "guardian"),
        ("bridge", "alone"),
    ] {
        let volume = Volume::new();
        volume.app(
            "loop",
            "kind: fetch\nentrypoint: index.ts\nttl: 5m\ntimeout: 60s\n",
            &[(
                "index.ts",
                "Deno.serve((r) => { if (r.url.endsWith(\"/loop\")) for (;;) {} return new Response(\"fine\"); });\n",
            )],
        );
        let env = [
            ("EDGER_DENO_BIN", deno()),
            ("EDGER_JS_RUNTIME", engine.to_string()),
        ];
        let env = env.each_ref().map(|(name, value)| (*name, value.as_str()));
        let (mut edger, active);
        if killed == "alone" {
            edger = Edger::start_alone(&volume, &env);
            active = edger.guardian();
        } else {
            edger = Edger::start(&volume, &env);
            edger.wait_spare();
            active = edger.active();
        }
        // The request stays open, or EdgeR would end the process by itself.
        let mut looping = TcpStream::connect((Ipv4Addr::LOCALHOST, edger.port())).unwrap();
        looping
            .write_all(b"GET /loop/loop HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let below = descendants(active);
        assert!(!below.is_empty());
        let private = sockets(active);
        for pid in &below {
            assert!(sockets(*pid).is_disjoint(&private));
        }
        let started = Instant::now();
        if killed == "active" {
            edger.kill_active();
        } else {
            edger.kill_guardian();
        }
        let gone = || !below.iter().any(|pid| is_alive(*pid));
        wait_until("the end of the app", gone, || edger.log());
        let took = started.elapsed();
        println!("{engine}, {killed}: gone after {took:?}");
        assert!(took < Duration::from_secs(1), "{took:?}");
        if killed == "active" {
            assert_eq!(edger.ok("GET", "/loop/", b"").body, "fine");
        }
    }
}

/// W3, for a process: the spare already had one, started with the old secret.
#[test]
#[ignore = "needs deno"]
fn a_secret_changed_right_before_the_end_is_in_the_first_answer() {
    let volume = Volume::new();
    volume.app(
        "app",
        "kind: fetch\nentrypoint: index.ts\nttl: 5m\nminProcesses: 1\nsecrets: [TOKEN]\n",
        &[(
            "index.ts",
            "Deno.serve(() => new Response(Deno.env.get(\"TOKEN\")));\n",
        )],
    );
    let edger = Edger::start(&volume, &[("EDGER_DENO_BIN", &deno())]);
    for value in ["first", "second", "third"] {
        edger.wait_spare();
        edger.ok(
            "PUT",
            "/api/admin/workers/app/secrets/TOKEN",
            json!({ "value": value }).to_string().as_bytes(),
        );
        edger.kill_active();
        assert_eq!(edger.ok("GET", "/app/", b"").body, value);
    }
}

/// The same when it does not lead: no process with the old value answers.
#[test]
#[ignore = "needs deno"]
fn a_process_with_an_old_secret_does_not_answer_for_a_spare_that_does_not_lead() {
    let volume = Volume::new();
    volume.app(
        "app",
        "kind: fetch\nentrypoint: index.ts\nttl: 5m\nminProcesses: 1\nsecrets: [TOKEN]\n",
        &[(
            "index.ts",
            "Deno.serve(() => new Response(Deno.env.get(\"TOKEN\")));\n",
        )],
    );
    let edger = Edger::start(&volume, &[("EDGER_DENO_BIN", &deno())]);
    let set = |value: &str| {
        let body = json!({ "value": value }).to_string();
        edger.ok(
            "PUT",
            "/api/admin/workers/app/secrets/TOKEN",
            body.as_bytes(),
        );
    };
    set("first");
    edger.wait_spare();
    signal(edger.spare().unwrap(), "KILL");
    edger.wait_started(3);
    edger.wait_spare();
    set("second");
    let lock = lose_the_lock(&edger, &volume);
    for _ in 0..5 {
        assert_eq!(edger.ok("GET", "/app/", b"").body, "second");
    }
    // Nothing changed since, so it leads with the process it has.
    let processes = descendants(edger.active());
    drop(lock);
    edger.wait_metric("edger_leader 1");
    assert_eq!(edger.ok("GET", "/app/", b"").body, "second");
    assert!(processes.iter().all(|pid| is_alive(*pid)));
}

/// W4: a job of every second, through the ends. The job holds a connection to
/// the test for as long as it runs.
#[test]
#[ignore = "needs deno"]
fn a_cron_never_runs_twice_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (now, most, runs) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    {
        let (now, most, runs) = (now.clone(), most.clone(), runs.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (now, most, runs) = (now.clone(), most.clone(), runs.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut part = [0; 1024];
                    if stream.read(&mut part).unwrap_or(0) == 0 {
                        return;
                    }
                    runs.fetch_add(1, Ordering::SeqCst);
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    // It ends when the job does, or with its process.
                    while stream.read(&mut part).unwrap_or(0) > 0 {}
                    now.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
    }
    let volume = Volume::new();
    volume.app(
        "job",
        &format!("kind: fetch\nentrypoint: index.ts\nttl: 5m\nminProcesses: 1\nallowNet: [\"127.0.0.1:{port}\"]\ncron:\n  - schedule: \"@every 1s\"\n    path: /tick\n"),
        &[("index.ts", &format!("Deno.serve(async () => {{\n  const c = await Deno.connect({{ hostname: \"127.0.0.1\", port: {port} }});\n  await c.write(new Uint8Array(1));\n  await new Promise((r) => setTimeout(r, 700));\n  c.close();\n  return new Response(\"done\");\n}});\n"))],
    );
    let edger = Edger::start(&volume, &[("EDGER_DENO_BIN", &deno())]);
    let swaps = swaps().min(20);
    for _ in 0..swaps {
        edger.wait_spare();
        let before = runs.load(Ordering::SeqCst);
        wait_until(
            "a run",
            || runs.load(Ordering::SeqCst) > before,
            || edger.log(),
        );
        // In the middle of a job.
        std::thread::sleep(Duration::from_millis(200));
        edger.kill_active();
    }
    let before = runs.load(Ordering::SeqCst);
    wait_until(
        "another run",
        || runs.load(Ordering::SeqCst) > before + 1,
        || edger.log(),
    );
    println!(
        "{swaps} ends, {} runs, at most {} at once",
        runs.load(Ordering::SeqCst),
        most.load(Ordering::SeqCst)
    );
    assert_eq!(most.load(Ordering::SeqCst), 1);
}

#[test]
fn the_lab_sees_what_is_below_a_process() {
    let mut parent = std::process::Command::new("sh")
        .args(["-c", "sleep 60 & wait"])
        .spawn()
        .unwrap();
    wait_until(
        "the child",
        || !descendants(parent.id()).is_empty(),
        String::new,
    );
    let names: BTreeSet<_> = names_below(parent.id()).into_iter().collect();
    let below = descendants(parent.id());
    signal(parent.id(), "KILL");
    parent.wait().unwrap();
    assert!(is_alive(below[0]), "nobody ends it");
    signal(below[0], "KILL");
    wait_until("its end", || !is_alive(below[0]), String::new);
    assert_eq!(names, BTreeSet::from(["sleep".to_string()]));
}
