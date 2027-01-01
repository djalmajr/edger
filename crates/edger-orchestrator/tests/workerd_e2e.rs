//! EDG-152: apps on workerd, through the real `edger` binary and a real
//! workerd (`EDGER_WORKERD_BIN`).
//!
//! Every app is a built module with a `wrangler.json`, as `wrangler deploy
//! --dry-run --outdir` leaves it. `/id` answers a value that the module makes
//! once, so two equal answers came from the same process.
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

use edger_orchestrator::sqld_registry::{SqldProvisionRegistry, SqldRegistryOwner};
use reqwest::Method;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use workerd_lab::*;

const WAT: &str = include_str!("../../../workers/examples/wasm-hello/index.wat");

/// (EDG-230) Without its own format, workerd starts from the `wrangler.json`:
/// the app works, and only the scheme is missing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_starts_when_its_configuration_cannot_be_compiled() {
    let workerd = std::env::var("EDGER_WORKERD_BIN").expect("EDGER_WORKERD_BIN");
    for (compile, reason) in [
        ("exit 3", "workerd compile failed"),
        ("echo something", "workerd compile wrote something else"),
        ("exec sleep 60", "workerd compile took too long"),
    ] {
        let volume = Volume::with_app("hosts: [app.test]\n");
        let wrapper = volume.path("workerd");
        let script = format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\n[ \"$1\" = compile ] && {{ {compile}; exit; }}\nexec '{workerd}' \"$@\"\n"
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let binary = ("EDGER_WORKERD_BIN", wrapper.display().to_string());
        let edger = Edger::start_with(&volume, &[binary]).await;
        for _ in 0..2 {
            let url = edger
                .request(Method::GET, "/url")
                .header("host", "app.test")
                .header("x-forwarded-proto", "https");
            assert_eq!(
                url.send().await.unwrap().text().await.unwrap(),
                "http://app.test/url",
                "{compile}"
            );
        }
        assert_eq!(volume.log().matches(reason).count(), 1, "{}", volume.log());
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_answers_as_on_cloudflare() {
    let volume = Volume::new();
    let mut config = wrangler();
    config["assets"] = json!({ "directory": "./public", "binding": "ASSETS" });
    volume.app("w", "hosts: [app.test]\n", &config);
    fs::create_dir(volume.path("apps/w/public")).unwrap();
    fs::write(volume.path("apps/w/public/note.txt"), "an asset").unwrap();
    volume.app("named", "", &wrangler());
    // The other kinds do not depend on the engine.
    let page = volume.path("apps/page");
    fs::create_dir(&page).unwrap();
    fs::write(page.join("index.html"), "<h1>static</h1>").unwrap();
    fs::write(page.join("manifest.yaml"), "name: page\nversion: 1.0.0\n").unwrap();
    let module = volume.path("apps/module");
    fs::create_dir(&module).unwrap();
    fs::write(module.join("index.wat"), WAT).unwrap();
    fs::write(
        module.join("manifest.yaml"),
        "name: module\nversion: 1.0.0\n",
    )
    .unwrap();
    let edger = Edger::start(&volume).await;

    let on_host = |path: &str| edger.request(Method::GET, path).header("host", "app.test");
    let hello = on_host("/hello").send().await.unwrap();
    assert_eq!(hello.status(), 200);
    assert_eq!(hello.text().await.unwrap(), "the app answers /hello");
    // The scheme of the visitor, by the rule of EDG-33: the first value, and
    // only `https` counts. A header that EdgeR uses inside is never of a visitor.
    for (sent, scheme) in [
        (vec![("x-forwarded-proto", "https")], "https"),
        (vec![("x-forwarded-proto", "HTTPS, http")], "https"),
        (vec![("x-forwarded-proto", "http")], "http"),
        (vec![("x-edger-scheme", "https")], "http"),
        (
            vec![("x-forwarded-proto", "https"), ("x-edger-scheme", "ftp")],
            "https",
        ),
        (vec![], "http"),
    ] {
        let mut url = on_host("/url?a=1&b=%20");
        for (name, value) in &sent {
            url = url.header(*name, *value);
        }
        assert_eq!(
            url.send().await.unwrap().text().await.unwrap(),
            format!("{scheme}://app.test/url?a=1&b=%20"),
            "{sent:?}"
        );
    }
    assert_eq!(
        on_host("/note.txt")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "an asset"
    );

    let sent = "x".repeat(3 << 20);
    let echo = edger
        .request(Method::POST, "/echo")
        .header("host", "app.test")
        .body(sent.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(echo.status(), 418);
    assert_eq!(echo.headers()["x-method"], "POST");
    assert_eq!(echo.text().await.unwrap(), sent);

    let twice = on_host("/twice").header("x-twice", "1");
    let twice = twice.header("x-twice", "2").send().await.unwrap();
    assert_eq!(twice.text().await.unwrap(), "1, 2");
    let cookies = on_host("/cookies").send().await.unwrap();
    assert_eq!(cookies.headers()["x-one"], "1");
    let cookies: Vec<_> = cookies.headers().get_all("set-cookie").iter().collect();
    assert_eq!(cookies, ["a=1; Path=/", "b=2; Path=/"]);

    let large = on_host("/large").send().await.unwrap();
    let large = large.bytes().await.unwrap();
    assert_eq!(large.len(), 20 << 20);
    assert!(large.iter().all(|byte| *byte == b'a'));

    assert!(edger.text("/page/").await.contains("static"));
    edger.text("/module/").await;
    assert_eq!(edger.workerds().len(), 1);

    // Away from a host of its own, an app gets the address that it always got.
    let by_name = edger
        .request(Method::GET, "/named/url")
        .header("x-forwarded-proto", "https");
    assert_eq!(
        by_name.send().await.unwrap().text().await.unwrap(),
        "http://edger.local/url"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_private_address_is_not_reached() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    let own = format!("/w/private?to=http://127.0.0.1:{}/ready", edger.port);
    let answer = edger.text(&own).await;
    assert!(answer.starts_with("refused: "), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn events_arrive_one_by_one_and_the_app_learns_that_the_client_left() {
    // One slot: it has to be free again after each client that leaves.
    let volume = Volume::with_app("maxProcesses: 1\n");
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    for path in ["/w/events", "/w/stall"] {
        let aborted: u32 = edger.text("/w/aborted").await.parse().unwrap();
        let mut stream = edger.open(path).await;
        let first = stream.chunk().await.unwrap().unwrap();
        if path == "/w/events" {
            assert_eq!(first, "data: tick\n\n");
            let before = Instant::now();
            assert_eq!(stream.chunk().await.unwrap().unwrap(), "data: tick\n\n");
            assert!(before.elapsed() > Duration::from_millis(100), "all at once");
        }
        // `/stall` sends nothing more: only the end of the connection tells.
        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(5);
        while edger.text("/w/aborted").await.parse::<u32>().unwrap() == aborted {
            assert!(Instant::now() < deadline, "{path}: the app was not told");
        }
    }
    assert_eq!(edger.text("/w/id").await, id, "the process stays");
    let cancelled = edger
        .metric("edger_stream_abandoned_total{outcome=\"cancelled\"}")
        .await;
    assert_eq!(cancelled.as_deref(), Some("2"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn ten_first_requests_at_once_share_one_process() {
    let volume = Volume::with_app("maxProcesses: 10\n");
    let edger = Edger::start(&volume).await;
    // The app answers none before it has the ten.
    let calls: Vec<_> = (0..10).map(|_| edger.later("/w/together?n=10")).collect();
    let mut ids = Vec::new();
    for call in calls {
        let (status, id) = call.await.unwrap();
        assert_eq!(status, 200, "{id}");
        ids.push(id);
    }
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(edger.workerds().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_floor_of_an_app_is_of_slots_in_one_process() {
    let volume = Volume::with_app("minProcesses: 3\nmaxProcesses: 4\n");
    let edger = Edger::start(&volume).await;
    let first = edger.workerds();
    assert_eq!(first.len(), 1, "it starts before the first request");
    edger.text("/w/id").await;
    assert_eq!(edger.workerds(), first);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_process_ends_with_its_last_slot_and_not_before() {
    let volume = Volume::with_app("maxProcesses: 2\nttl: 1s\n");
    let edger = Edger::start(&volume).await;
    edger.fill_two_slots().await;
    let id = edger.text("/w/id").await;
    // One slot works while the time of the other one ends.
    let slow = edger.later("/w/slow?ms=3000");
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(edger.text("/w/id").await, id);
    assert_eq!(slow.await.unwrap(), (200, id));
    eventually("end of the process", || edger.workerds().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_slow_request_ends_in_time_and_the_process_stays() {
    let volume = Volume::with_app("maxProcesses: 1\ntimeout: 1s\n");
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    let started = Instant::now();
    let (status, body) = edger.get("/w/slow?ms=60000").await;
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("WORKER_ERROR"), "{body}");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(edger.text("/w/id").await, id);
    assert_eq!(edger.text("/w/aborted").await, "1");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_body_that_stops_or_lasts_too_long_is_cut_and_the_process_stays() {
    let volume = Volume::with_app(
        "maxProcesses: 1\ntimeout: 1s\nstreamTimeout: 2s\nenv: { EDGER_STREAM_MAX_BYTES: \"1048577\" }\n",
    );
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    // Both end cleanly, with what the app had sent.
    assert_eq!(edger.text("/w/stall").await, "first");
    let events = edger.text("/w/events").await;
    assert!(
        (3..=8).contains(&events.matches("tick").count()),
        "{events}"
    );
    let large = edger.text("/w/large").await;
    assert_eq!(large.len(), 1_048_577);
    assert_eq!(edger.text("/w/id").await, id);
    for line in [
        "edger_stream_frame_timeout_total{outcome=\"cancelled\"}",
        "edger_stream_max_duration_total{outcome=\"cancelled\"}",
    ] {
        assert_eq!(edger.metric(line).await.as_deref(), Some("1"), "{line}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_endless_loop_costs_one_process_and_no_neighbor() {
    let volume = Volume::with_app("maxProcesses: 4\ntimeout: 6s\n");
    volume.app("neighbor", "", &wrangler());
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    let pid = edger.workerds()[0];
    let neighbor = Neighbor::watch(&edger, "/neighbor/id");
    let started = Instant::now();
    let looping = edger.later("/w/loop");
    // Another request of the same process, whose own time ends after the
    // process does. A `POST` is never tried again.
    tokio::time::sleep(Duration::from_millis(5500)).await;
    let other = edger.request(Method::POST, "/w/id").send();
    let other = tokio::spawn(other);
    let (status, body) = looping.await.unwrap();
    assert_eq!(status, 500, "{body}");
    assert!(started.elapsed() < Duration::from_secs(8), "{started:?}");
    // It waits for the end of the hung process, not for its own time to end.
    let next = edger.text("/w/id").await;
    assert_ne!(next, id);
    assert!(started.elapsed() < Duration::from_secs(15), "{started:?}");
    assert!(!is_running(pid), "the hung process is still there");
    let other = other.await.unwrap().unwrap();
    assert_eq!(other.status(), 500);
    let body = other.text().await.unwrap();
    assert!(
        !body.contains("timed out"),
        "it fell with the process: {body}"
    );
    neighbor.never_noticed().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_loop_whose_client_left_does_not_wait_for_the_time_limit() {
    let volume = Volume::with_app("maxProcesses: 4\ntimeout: 30s\n");
    let edger = Edger::start(&volume).await;
    // The slot of the client that leaves goes with it; the other one stays,
    // and the process with it.
    edger.fill_two_slots().await;
    let id = edger.text("/w/id").await;
    let gone = edger
        .request(Method::GET, "/w/loop")
        .timeout(Duration::from_millis(500))
        .send()
        .await;
    assert!(gone.unwrap_err().is_timeout());
    let started = Instant::now();
    assert_ne!(edger.text("/w/id").await, id);
    let waited = started.elapsed();
    assert!(waited > Duration::from_secs(4), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_long_computation_survives_the_clients_that_leave() {
    let volume = Volume::with_app("timeout: 30s\n");
    let edger = Edger::start(&volume).await;
    // The clock of the app stops while it computes, and how fast it computes
    // changes with what else the machine does: a round says something only when
    // its computation lasted more than a second of silence and less than the
    // limit. Another one follows, with the speed just seen, when it did not.
    const LONG_ENOUGH: std::ops::Range<Duration> =
        Duration::from_millis(1800)..Duration::from_millis(4500);
    let mut steps = 100_000_000u64;
    for _ in 0..12 {
        let id = edger.text("/w/id").await;
        let idle = edger.unix_sockets();
        let leaving: Vec<_> = (0..8)
            .map(|_| {
                let request = edger.request(Method::GET, "/w/slow?ms=60000");
                tokio::spawn(request.timeout(Duration::from_millis(600)).send())
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = Instant::now();
        let burning = edger.later(&format!("/w/burn?n={steps}"));
        for gone in leaving {
            assert!(gone.await.unwrap().unwrap_err().is_timeout());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let connections = edger.unix_sockets();
        let was_computing = !burning.is_finished();
        let answer = burning.await.unwrap();
        let took = started.elapsed();
        if !LONG_ENOUGH.contains(&took) {
            steps = (steps as f64 * 2.7 / took.as_secs_f64()) as u64;
            continue;
        }
        assert_eq!(answer, (200, id.clone()), "{took:?}");
        // The connection that computes, and one question for the eight that left.
        assert!(was_computing);
        assert_eq!(connections - idle, 2);
        assert_eq!(edger.text("/w/id").await, id);
        eventually("end of the question", || edger.unix_sockets() == idle).await;
        return;
    }
    panic!("no computation of the right length");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_idle_process_outlives_the_threads_of_the_runtime() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    // An idle thread of the blocking pool ends after 10 s, and with it what
    // would be tied to it.
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(edger.text("/w/id").await, id);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn without_a_limit_in_the_manifest_32_requests_run_at_once() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    let visits: Vec<_> = (0..32).map(|_| edger.later("/w/together?n=32")).collect();
    for visit in visits {
        assert_eq!(visit.await.unwrap().0, 200);
    }
    assert_eq!(edger.workerds().len(), 1);
    let stats = edger.request(Method::GET, "/metrics/stats");
    let stats = edger.admin_ok(stats.bearer_auth(ROOT_KEY)).await;
    let text = stats.to_string();
    assert!(text.contains("\"maxProcesses\":32"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_that_leaks_falls_alone() {
    let volume = Volume::with_app("memoryMb: 300\ntimeout: 20s\n");
    volume.app("neighbor", "", &wrangler());
    let edger = Edger::start(&volume).await;
    let id = edger.text("/w/id").await;
    let neighbor = Neighbor::watch(&edger, "/neighbor/id");
    let (status, body) = edger.get("/w/leak").await;
    assert_eq!(status, 500, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["code"], "WORKER_MEMORY_LIMIT", "{error}");
    assert!(error["message"].to_string().contains("300 MB"), "{error}");
    assert_ne!(edger.text("/w/id").await, id);
    neighbor.never_noticed().await;
}

/// A request of the old process, and the change that has to leave it behind.
async fn old_process_is_left_behind(
    edger: &Edger,
    change: impl std::future::Future<Output = Value>,
    path: &str,
) {
    let old = edger.text("/w/id").await;
    let before = edger.workerds();
    let slow = edger.later("/w/slow?ms=2500");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let started = Instant::now();
    let visits = async {
        // Whatever the change is doing, a request that comes after it began to
        // take effect never sees the old process again.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut seen = Vec::new();
        while started.elapsed() < Duration::from_millis(1500) {
            seen.push(edger.text(path).await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        seen
    };
    let (_, seen) = tokio::join!(change, visits);
    assert!(seen.len() > 5, "{}", seen.len());
    assert!(!seen.contains(&old), "a new request in the old process");
    assert!(seen.iter().all(|id| *id == seen[0]), "{seen:?}");
    assert_eq!(slow.await.unwrap(), (200, old), "the request in progress");
    eventually("end of the old process", || {
        before.iter().all(|pid| !is_running(*pid))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_recycle_never_gives_a_new_request_to_the_old_process() {
    let volume = Volume::with_app("maxProcesses: 4\n");
    let edger = Edger::start(&volume).await;
    let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    old_process_is_left_behind(&edger, edger.admin_ok(recycle), "/w/id").await;

    // An idle process ends by itself, well before anyone loses patience.
    let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    eventually("end of the idle process", || edger.workerds().is_empty()).await;
    let events = edger.admin(Method::GET, "/observability/events?kind=process.terminated");
    let events = edger.admin_ok(events).await.to_string();
    assert!(events.contains("worker_recycle"), "{events}");
    assert!(!events.contains("drain_timeout"), "{events}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_new_secret_and_a_recycle_reach_every_new_request() {
    let volume = Volume::with_app("maxProcesses: 4\nsecrets: [TOKEN]\n");
    let edger = Edger::start(&volume).await;
    let put = |value: &str| {
        edger
            .admin(Method::PUT, "/workers/w/secrets/TOKEN")
            .json(&json!({ "value": value }))
    };
    edger.admin_ok(put("one")).await;
    let env: Value = serde_json::from_str(&edger.text("/w/env").await).unwrap();
    assert_eq!(env["env"]["TOKEN"], "one");
    edger.admin_ok(put("two")).await;
    let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    old_process_is_left_behind(&edger, edger.admin_ok(recycle), "/w/id").await;
    let env: Value = serde_json::from_str(&edger.text("/w/env").await).unwrap();
    assert_eq!(env["env"]["TOKEN"], "two");
}

/// (EDG-66) A version of the secret that is not there stops the start.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_gets_the_version_of_a_secret_that_it_asks_for_or_does_not_start() {
    let volume = Volume::with_app("secrets: [TOKEN]\nsecretVersions: { TOKEN: 1 }\n");
    let edger = Edger::start(&volume).await;
    let (status, body) = edger.get("/w/env").await;
    assert!(status >= 500, "{status} {body}");
    assert!(edger.workerds().is_empty());
    assert!(body.contains("version 1 of the secret TOKEN"), "{body}");
    for value in ["one", "two"] {
        let put = edger.admin(Method::PUT, "/workers/w/secrets/TOKEN");
        edger.admin_ok(put.json(&json!({ "value": value }))).await;
    }
    let env: Value = serde_json::from_str(&edger.text("/w/env").await).unwrap();
    assert_eq!(env["env"]["TOKEN"], "one");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_promote_and_a_disable_let_the_requests_in_progress_end() {
    let volume = Volume::with_app("maxProcesses: 4\n");
    let staged = volume.path("apps/w@2.0.0");
    write_app(&staged, "w", "2.0.0", "maxProcesses: 4\n", &wrangler());
    let edger = Edger::start(&volume).await;
    let promote = |version: &str| {
        edger.admin(
            Method::POST,
            &format!("/workers/w/promote?version={version}"),
        )
    };
    edger.admin_ok(promote("1.0.0")).await;
    let old = edger.text("/w/id").await;
    let slow = edger.later("/w/slow?ms=1500");
    tokio::time::sleep(Duration::from_millis(300)).await;
    edger.admin_ok(promote("2.0.0")).await;
    let new = edger.text("/w/id").await;
    assert_ne!(new, old);
    assert_eq!(slow.await.unwrap(), (200, old));

    // The version that is turned off ends what it has, and then its process.
    let slow = edger.later("/w@2.0.0/slow?ms=1500");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let disable = edger.admin(Method::POST, "/workers/w/disable?version=2.0.0");
    edger.admin_ok(disable).await;
    assert_eq!(edger.get("/w@2.0.0/id").await.0, 404);
    assert_eq!(slow.await.unwrap(), (200, new));
    let disable = edger.admin(Method::POST, "/workers/w/disable?version=1.0.0");
    edger.admin_ok(disable).await;
    eventually("end of every process", || edger.workerds().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_sees_only_what_it_declares() {
    let volume = Volume::new();
    let mut config = wrangler();
    config["vars"] = json!({ "PLAIN": "from the app", "SHARED": "from the app" });
    config["secrets"] = json!({ "required": ["TOKEN", "MISSING"] });
    config["observability"] = json!({ "enabled": true });
    volume.app("w", "env: { SHARED: from the manifest }\n", &config);
    let edger = Edger::start(&volume).await;
    for (name, value) in [("TOKEN", "the-token-value"), ("OTHER", "not-declared")] {
        let put = edger.admin(Method::PUT, &format!("/workers/w/secrets/{name}"));
        edger.admin_ok(put.json(&json!({ "value": value }))).await;
    }
    let seen: Value = serde_json::from_str(&edger.text("/w/env").await).unwrap();
    let expected = json!({
        "PLAIN": "from the app",
        "SHARED": "from the manifest",
        "TOKEN": "the-token-value",
    });
    assert_eq!(seen["env"], expected);
    assert_eq!(seen["process"], expected);

    // The process itself has nothing else either, and the value of the secret
    // is only there: not in its command line, its files or the log.
    let pid = edger.workerds()[0];
    let environ = fs::read_to_string(format!("/proc/{pid}/environ")).unwrap();
    let environ: Vec<_> = environ
        .split_terminator('\0')
        // workerd sets this one itself, and starts again.
        .filter(|entry| !entry.starts_with("GLIBC_TUNABLES="))
        .collect();
    // The way out of its calls (EDG-231), which the app does not see above.
    let (proxies, others): (Vec<_>, Vec<_>) = environ
        .into_iter()
        .partition(|entry| entry.contains("_PROXY=http://127.0.0.1:"));
    assert_eq!(others, ["TOKEN=the-token-value"]);
    assert_eq!(proxies.len(), 2, "{proxies:?}");
    let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(!String::from_utf8_lossy(&command).contains("the-token-value"));
    let workdir = fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
    let written = workdir.parent().unwrap().join("wrangler.json");
    let written = fs::read_to_string(written).unwrap();
    assert!(written.contains("TOKEN") && !written.contains("the-token-value"));
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    assert!(log.contains("MISSING"), "the absent secret is reported");
    assert!(!log.contains("the-token-value"));

    // A field that changes nothing here is reported once for the version, and
    // not for each process.
    let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    edger.text("/w/id").await;
    eventually("report", || {
        let log = fs::read_to_string(volume.path("edger.log")).unwrap();
        log.contains("observability")
    })
    .await;
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    assert_eq!(log.matches("\"observability\"").count(), 1, "{log}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_unknown_engine_is_the_default_one_with_a_warning() {
    let volume = Volume::with_app("");
    let edger = Edger::start_with(&volume, &[("EDGER_JS_RUNTIME", "node".into())]).await;
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    assert!(log.contains("expected deno, bridge or workerd"), "{log}");
    assert!(!log.contains("run on workerd"), "{log}");
    drop(edger);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn nothing_of_the_package_runs_outside_workerd() {
    let volume = Volume::with_app("");
    let mut unbuilt = wrangler();
    unbuilt.as_object_mut().unwrap().remove("no_bundle");
    volume.app("unbuilt", "", &unbuilt);
    let marker = volume.path("esbuild-ran");
    for app in ["w", "unbuilt"] {
        let bin = volume.path("apps").join(app).join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        let esbuild = bin.join("esbuild");
        fs::write(&esbuild, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&esbuild, mode).unwrap();
    }
    let edger = Edger::start(&volume).await;
    assert_eq!(edger.text("/w/").await, "the app answers /");
    assert_eq!(edger.get("/unbuilt/").await.0, 404, "left out of the boot");
    assert!(!marker.exists(), "the esbuild of the package ran");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_with_a_managed_database_does_not_start() {
    let volume = Volume::with_app("");
    volume.app("other", "", &wrangler());
    fs::write(volume.path("admin.key"), "an-admin-key").unwrap();
    fs::write(volume.path("signer.key"), [9u8; 32]).unwrap();
    fs::create_dir_all(volume.path("state/backups")).unwrap();
    for (name, mode) in [
        ("admin.key", 0o600),
        ("signer.key", 0o600),
        ("vault.key", 0o600),
        ("state", 0o700),
        ("state/backups", 0o700),
    ] {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
        fs::set_permissions(volume.path(name), mode).unwrap();
    }
    let path = |name: &str| volume.path(name).display().to_string();
    // A database made while the installation ran on Deno. Only the record of
    // EdgeR counts: nobody listens on the addresses below.
    let registry = SqldProvisionRegistry::open(
        &volume.path("state/registry.db"),
        Zeroizing::new([9; 32]),
        1 << 30,
    )
    .unwrap();
    let owner = SqldRegistryOwner {
        worker: "w",
        rbac_namespace: None,
    };
    registry.ensure_intent(&owner, 16 << 20).unwrap();
    drop(registry);
    let edger = Edger::start_with(
        &volume,
        &[
            ("EDGER_SQLD_ADMIN_URL", "http://127.0.0.1:9".into()),
            ("EDGER_SQLD_USER_URL", "http://127.0.0.1:10".into()),
            ("EDGER_SQLD_ADMIN_KEY_FILE", path("admin.key")),
            ("EDGER_SQLD_SIGNER_KEY_FILE", path("signer.key")),
            ("EDGER_SQLD_REGISTRY_DB", path("state/registry.db")),
            ("EDGER_SQLD_BACKUP_DIR", path("state/backups")),
            ("EDGER_SQLD_MANAGED_BUDGET_BYTES", (1u64 << 30).to_string()),
        ],
    )
    .await;
    let (status, body) = edger.get("/w/id").await;
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("managed database"), "{body}");
    edger.text("/other/id").await;
    // And none can be made for an app of this engine.
    let put = edger.admin(Method::PUT, "/workers/other/database");
    let put = put.json(&json!({ "quotaBytes": 16 << 20 })).send().await;
    assert_eq!(put.unwrap().status(), 409);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_console_of_the_app_is_in_the_events() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    edger.text("/w/log").await;
    let deadline = Instant::now() + PATIENCE;
    loop {
        let events = edger
            .admin_ok(edger.admin(Method::GET, "/observability/events?worker=w"))
            .await
            .to_string();
        if events.contains("a line of the app") && events.contains("an error line of the app") {
            return;
        }
        assert!(Instant::now() < deadline, "{events}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_that_does_not_load_says_why() {
    let volume = Volume::with_app("");
    fs::write(
        volume.path("apps/w/dist/worker.js"),
        "throw new Error('broken at load');",
    )
    .unwrap();
    let edger = Edger::start(&volume).await;
    let (status, body) = edger.get("/w/").await;
    assert_eq!(status, 500);
    assert!(body.contains("broken at load"), "{body}");
    assert_eq!(edger.workerds(), [0u32; 0]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn no_process_outlives_edger() {
    // Asked to stop: the request in progress ends first.
    let volume = Volume::with_app("");
    let mut edger = Edger::start(&volume).await;
    edger.text("/w/id").await;
    let pid = edger.workerds()[0];
    let slow = edger.later("/w/slow?ms=1500");
    tokio::time::sleep(Duration::from_millis(300)).await;
    edger.signal("-TERM");
    assert_eq!(slow.await.unwrap().0, 200);
    let mut code = None;
    eventually("exit", || {
        code = edger.child.try_wait().unwrap();
        code.is_some()
    })
    .await;
    assert!(code.unwrap().success());
    assert!(!is_running(pid));
    assert_eq!(fs::read_dir(volume.path("tmp")).unwrap().count(), 0);

    // Killed: nobody is left to stop it, and it may even be in a loop.
    let edger = Edger::start(&volume).await;
    edger.text("/w/id").await;
    let pid = edger.workerds()[0];
    let hung = edger.request(Method::GET, "/w/loop").send();
    let hung = tokio::spawn(hung);
    tokio::time::sleep(Duration::from_millis(300)).await;
    edger.signal("-KILL");
    assert!(hung.await.unwrap().is_err());
    eventually("end of workerd", || !is_running(pid)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_package_of_the_guide_is_installed_and_stays() {
    let volume = Volume::new();
    let edger = Edger::start(&volume).await;
    let guide = include_str!("../../../planning/edger/docs/workerd.md");
    // The first block of code after the name of each file, as the text has it.
    let block = |name: &str| {
        let (_, after) = guide.split_once(&format!("`{name}`, ")).expect(name);
        let code = after.split("```").nth(1).unwrap();
        code.split_once('\n').unwrap().1.to_owned()
    };
    let package =
        ["manifest.yaml", "wrangler.json", "dist/worker.js"].map(|name| (name, block(name)));
    let install = edger.zipped("/workers/install", &package);
    edger.admin_ok(install).await;
    // The same process, with what it has in memory.
    for visit in 1..=4 {
        assert_eq!(edger.text("/contador/").await, format!("visita {visit}"));
    }
    assert_eq!(edger.workerds().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn only_an_explicit_ttl_of_zero_makes_an_app_ephemeral() {
    let volume = Volume::with_app("");
    volume.app("floor", "minProcesses: 1\n", &wrangler());
    volume.app("ephemeral", "ttl: 0\n", &wrangler());
    let edger = Edger::start(&volume).await;
    for app in ["w", "floor"] {
        let path = format!("/{app}/id");
        assert_eq!(edger.text(&path).await, edger.text(&path).await, "{app}");
    }
    let one = edger.text("/ephemeral/id").await;
    assert_ne!(edger.text("/ephemeral/id").await, one);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_page_in_the_root_does_not_hide_the_worker() {
    let volume = Volume::with_app("");
    fs::write(volume.path("apps/w/index.html"), "a page").unwrap();
    let edger = Edger::start(&volume).await;
    assert_eq!(edger.text("/w/").await, "the app answers /");
    let package = [
        ("manifest.yaml", "name: sent\nversion: 1.0.0\n".to_owned()),
        ("wrangler.json", wrangler().to_string()),
        ("dist/worker.js", APP.to_owned()),
        ("index.html", "a page".to_owned()),
    ];
    edger
        .admin_ok(edger.zipped("/workers/install", &package))
        .await;
    assert_eq!(edger.text("/sent/").await, "the app answers /");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_names_of_the_secrets_change_with_the_files_and_a_recycle() {
    let volume = Volume::new();
    // Already with one when EdgeR loads them.
    let mut config = wrangler();
    config["secrets"] = json!({ "required": ["ONE"] });
    volume.app("w", "", &config);
    volume.app("both", "secrets: [ONE]\n", &config);
    let edger = Edger::start(&volume).await;
    for app in ["w", "both"] {
        for name in ["ONE", "TWO"] {
            let put = edger.admin(Method::PUT, &format!("/workers/{app}/secrets/{name}"));
            edger
                .admin_ok(put.json(&json!({ "value": format!("v{name}") })))
                .await;
        }
    }
    // `w` names them only in `secrets.required`, and `both` in the two lists.
    for names in [&["ONE", "TWO"][..], &["TWO"], &["ONE"], &[], &["ONE"]] {
        let mut config = wrangler();
        config["secrets"] = json!({ "required": names });
        let manifest = format!("name: both\nversion: 1.0.0\nsecrets: {}\n", json!(names));
        let files = [
            ("wrangler.json", config.to_string()),
            ("manifest.yaml", manifest),
        ];
        for (app, files) in [("w", &files[..1]), ("both", &files[..])] {
            let upload = edger.zipped(&format!("/workers/{app}/files?version=1.0.0"), files);
            edger.admin_ok(upload).await;
            let recycle = format!("/workers/{app}/recycle?version=1.0.0");
            edger.admin_ok(edger.admin(Method::POST, &recycle)).await;
            let seen: Value =
                serde_json::from_str(&edger.text(&format!("/{app}/env")).await).unwrap();
            let expected: serde_json::Map<_, _> = names
                .iter()
                .map(|name| (name.to_string(), json!(format!("v{name}"))))
                .collect();
            assert_eq!(seen["env"], Value::Object(expected), "{app} {names:?}");
        }
    }
    // Lists that do not agree are still refused.
    let mut config = wrangler();
    config["secrets"] = json!({ "required": ["ONE"] });
    let manifest = "name: both\nversion: 1.0.0\nsecrets: [TWO]\n".to_owned();
    let files = [
        ("wrangler.json", config.to_string()),
        ("manifest.yaml", manifest),
    ];
    edger
        .admin_ok(edger.zipped("/workers/both/files?version=1.0.0", &files))
        .await;
    let recycle = edger.admin(Method::POST, "/workers/both/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    let (status, body) = edger.get("/both/env").await;
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("name different secrets"), "{body}");
}

/// A module that never finishes loading.
const HANGS: &str = "for (;;) {}\nexport default {};";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn requests_that_wait_for_one_start_share_its_failure() {
    let volume = Volume::with_app("timeout: 2s\n");
    let worker = volume.path("apps/w/dist/worker.js");
    fs::write(&worker, HANGS).unwrap();
    let edger = Edger::start(&volume).await;
    let started = Instant::now();
    let visits: Vec<_> = (0..8).map(|_| edger.later("/w/id")).collect();
    for visit in visits {
        let (status, body) = visit.await.unwrap();
        assert_eq!(status, 500, "{body}");
        assert!(body.contains("WORKERD_SPAWN_FAILED"), "{body}");
    }
    assert!(
        started.elapsed() < Duration::from_millis(3500),
        "{started:?}"
    );

    // The failure is not kept, and it was one for the circuit breaker, which
    // opens at the third in a row.
    fs::write(&worker, APP).unwrap();
    let id = edger.text("/w/id").await;
    assert_eq!(edger.text("/w/id").await, id);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn requests_that_wait_for_a_start_do_not_repeat_it() {
    let volume = Volume::with_app("");
    // It takes about a second to fail.
    let slow_to_fail = "let x = 1;
        for (let i = 0; i < 60_000_000; i++) x = (x * 1103515245 + 12345) % 2147483648;
        throw new Error('broken at load ' + x);";
    fs::write(volume.path("apps/w/dist/worker.js"), slow_to_fail).unwrap();
    let edger = Edger::start(&volume).await;
    let started = Instant::now();
    let visits: Vec<_> = (0..8)
        .map(|_| {
            let visit = edger.later("/w/id");
            tokio::spawn(async move { (visit.await.unwrap(), started.elapsed()) })
        })
        .collect();
    let mut took = Vec::new();
    for visit in visits {
        let ((status, body), after) = visit.await.unwrap();
        assert_eq!(status, 500, "{body}");
        // The error of the start, and not one of the wait.
        assert!(body.contains("broken at load"), "{body}");
        took.push(after);
    }
    let (first, last) = (took.iter().min().unwrap(), took.iter().max().unwrap());
    assert!(*first > Duration::from_millis(200), "{took:?}");
    assert!(*last < *first * 2, "one start for all of them: {took:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_failed_start_is_not_kept_by_the_slots_that_stay() {
    let volume = Volume::with_app("");
    let worker = volume.path("apps/w/dist/worker.js");
    let edger = Edger::start(&volume).await;
    edger.fill_two_slots().await;
    let id = edger.text("/w/id").await;
    // The process ends, and its slots stay in the pool.
    let pid = edger.workerds()[0];
    fs::write(&worker, "throw new Error('broken at load');").unwrap();
    let killed = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
    assert!(killed.unwrap().success());
    eventually("end of the process", || !is_running(pid)).await;
    // Its last threads may still hold the socket for a moment: that request
    // fails on its own, before any start.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let post = edger.request(Method::POST, "/w/id").send().await.unwrap();
        assert_eq!(post.status(), 500);
        let body = post.text().await.unwrap();
        if body.contains("broken at load") {
            break;
        }
        assert!(body.contains("WORKERD_IO"), "{body}");
        assert!(Instant::now() < deadline, "{body}");
    }
    fs::write(&worker, APP).unwrap();
    assert_ne!(edger.text("/w/id").await, id);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_version_that_never_starts_opens_the_circuit_breaker() {
    // Each start lasts as long as the breaker looks back, as with the defaults.
    let volume = Volume::with_app("timeout: 2s\ncooldown: 2s\n");
    volume.app("rare", "timeout: 1s\ncooldown: 1s\n", &wrangler());
    for app in ["w", "rare"] {
        fs::write(volume.path(&format!("apps/{app}/dist/worker.js")), HANGS).unwrap();
    }
    let edger = Edger::start(&volume).await;
    // Failures further apart than a cooldown are not in a row: the third one
    // would open the breaker for the last visit, which comes right after it.
    for wait in [0, 1300, 1300, 0] {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let (_, body) = edger.get("/rare/id").await;
        assert!(body.contains("WORKERD_SPAWN_FAILED"), "{body}");
    }
    for _ in 0..3 {
        let round: Vec<_> = (0..8).map(|_| edger.later("/w/id")).collect();
        for visit in round {
            let (_, body) = visit.await.unwrap();
            assert!(body.contains("WORKERD_SPAWN_FAILED"), "{body}");
        }
    }
    let started = Instant::now();
    let (_, body) = edger.get("/w/id").await;
    assert!(body.contains("WORKER_CIRCUIT_OPEN"), "{body}");
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn nobody_waits_for_a_start_longer_than_its_own_time() {
    let volume = Volume::with_app("timeout: 2s\n");
    fs::write(volume.path("apps/w/dist/worker.js"), HANGS).unwrap();
    let edger = Edger::start(&volume).await;
    // The one that starts the process leaves, and another starts it again.
    let first = edger
        .request(Method::GET, "/w/id")
        .timeout(Duration::from_millis(1200));
    let first = tokio::spawn(first.send());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let visits: Vec<_> = (0..4)
        .map(|_| {
            let visit = edger.later("/w/id");
            tokio::spawn(async move {
                let (status, body) = visit.await.unwrap();
                (status, body, started.elapsed())
            })
        })
        .collect();
    assert!(first.await.unwrap().unwrap_err().is_timeout());
    let mut late = 0;
    for visit in visits {
        let (status, body, took) = visit.await.unwrap();
        assert_eq!(status, 500, "{body}");
        assert!(body.contains("was not ready in time"), "{body}");
        late += usize::from(took > Duration::from_millis(2500));
    }
    assert!(late <= 1, "only the one that started it again: {late}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn no_setting_of_an_app_makes_the_process_send_traces() {
    const NAME: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
    let collector = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    collector.set_nonblocking(true).unwrap();
    let address = format!("http://{}", collector.local_addr().unwrap());
    let volume = Volume::new();
    let mut config = wrangler();
    config["vars"] = json!({ NAME: address });
    volume.app("vars", "", &config);
    volume.app(
        "env",
        &format!("env: {{ {NAME}: \"{address}\" }}\n"),
        &wrangler(),
    );
    let edger = Edger::start(&volume).await;
    for app in ["vars", "env"] {
        let seen: Value = serde_json::from_str(&edger.text(&format!("/{app}/env")).await).unwrap();
        assert_eq!(seen["env"][NAME], address, "{app}");
        // The app has to call something for the process to have a trace.
        let call = format!("/{app}/private?to={address}");
        assert!(edger.text(&call).await.starts_with("refused"));
    }
    // As a secret it would go to the environment of the process.
    let package = |manifest: &str, config: Value| {
        [
            (
                "manifest.yaml",
                format!("name: sent\nversion: 1.0.0\n{manifest}"),
            ),
            ("wrangler.json", config.to_string()),
            ("dist/worker.js", APP.to_owned()),
        ]
    };
    let mut required = wrangler();
    required["secrets"] = json!({ "required": [NAME] });
    for package in [
        package(&format!("secrets: [{NAME}]\n"), wrangler()),
        package("", required),
    ] {
        let install = edger.zipped("/workers/install", &package);
        let install = install.send().await.unwrap();
        assert_eq!(install.status(), 400);
        let body = install.text().await.unwrap();
        assert!(body.contains("is reserved"), "{body}");
    }
    // workerd sends its traces some seconds later.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let none = collector.accept().unwrap_err();
    assert_eq!(none.kind(), std::io::ErrorKind::WouldBlock);
}

// --- a process that ends as a request arrives (EDG-185) ------------------------

fn kill(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
}

/// The socket of the only process that runs.
fn remove_socket(volume: &Volume) {
    let sockets: Vec<_> = fs::read_dir(volume.path("tmp"))
        .unwrap()
        .map(|dir| dir.unwrap().path().join("w.sock"))
        .filter(|socket| socket.exists())
        .collect();
    assert_eq!(sockets.len(), 1, "{sockets:?}");
    fs::remove_file(&sockets[0]).unwrap();
}

/// A `POST`, which the pipeline never repeats: it does it once for a `GET`.
fn post(edger: &Edger, path: &str) -> tokio::task::JoinHandle<(u16, String)> {
    let request = edger.request(Method::POST, path);
    tokio::spawn(async move {
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_request_that_the_process_never_received_goes_to_the_next_one() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    // Nobody accepts, and the process is seen as gone only later.
    let id = edger.text("/w/id").await;
    let pid = edger.workerds()[0];
    remove_socket(&volume);
    let visits = [(); 8].map(|()| post(&edger, "/w/id"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    kill(pid);
    for visit in visits {
        let (status, body) = visit.await.unwrap();
        assert_eq!(status, 200, "{body}");
        assert_ne!(body, id);
    }

    // As it happens: some visits lose their connection, and none is refused.
    for _ in 0..25 {
        edger.text("/w/id").await;
        kill(edger.workerds()[0]);
        for visit in [(); 8].map(|()| post(&edger, "/w/id")) {
            let (_, body) = visit.await.unwrap();
            assert!(!body.contains("connect failed"), "{body}");
        }
    }
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    assert!(!log.contains("connect failed"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_request_that_the_process_received_is_not_repeated() {
    let volume = Volume::with_app("");
    let module = "export default { async fetch(request) {
        if (new URL(request.url).pathname !== '/order') return new Response('ok');
        console.log('an order began');
        await new Promise((done) => setTimeout(done, 60000));
    } };";
    fs::write(volume.path("apps/w/dist/worker.js"), module).unwrap();
    let edger = Edger::start(&volume).await;
    edger.text("/w/").await;
    let order = post(&edger, "/w/order");
    let orders = || async {
        let events = edger.admin(Method::GET, "/observability/events?worker=w");
        let events = edger.admin_ok(events).await.to_string();
        events.matches("an order began").count()
    };
    let deadline = Instant::now() + PATIENCE;
    while orders().await == 0 {
        assert!(Instant::now() < deadline, "the order never began");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    kill(edger.workerds()[0]);
    let (status, body) = order.await.unwrap();
    assert_eq!(status, 500, "{body}");
    edger.text("/w/").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(orders().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_process_that_nobody_can_reach_is_replaced() {
    let volume = Volume::with_app("");
    let edger = Edger::start(&volume).await;
    // With one slot, the request that fails ends the process itself.
    edger.fill_two_slots().await;
    let id = edger.text("/w/id").await;
    let pid = edger.workerds()[0];
    remove_socket(&volume);
    let started = Instant::now();
    let (status, body) = post(&edger, "/w/id").await.unwrap();
    assert_eq!(status, 500, "{body}");
    let (status, body) = post(&edger, "/w/id").await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_ne!(body, id);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!is_running(pid));
}
