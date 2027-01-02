//! EDG-153: what apps on workerd keep, through the real `edger` binary and a
//! real workerd (`EDGER_WORKERD_BIN`).
//!
//! `/add` and `/all` use every store. What runs without a visit (the cron, the
//! queue and the alarm) writes a line in the database, with the version of the
//! code that ran it.
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use workerd_lab::*;

const APP: &str = r#"
import { DurableObject } from "cloudflare:workers";
const VERSION = "@VERSION@";
const id = { value: undefined };
const GOAL = 3000;
const line = async (env, what) => {
  await env.DB.exec("CREATE TABLE IF NOT EXISTS lines (what TEXT)");
  await env.DB.prepare("INSERT INTO lines VALUES (?)").bind(what).run();
};
const lines = async (env) => {
  try { return (await env.DB.prepare("SELECT what FROM lines ORDER BY rowid").all()).results.map((row) => row.what); }
  catch { return []; }
};
const compute = (steps) => {
  let x = 1;
  for (let left = steps; left > 0; left--) x = (x * 1103515245 + 12345) % 2147483648;
  return x;
};
export class Room extends DurableObject {
  add(value) {
    const all = [...(this.ctx.storage.kv.get("all") ?? []), value];
    this.ctx.storage.kv.put("all", all);
    return all;
  }
  all() { return this.ctx.storage.kv.get("all") ?? []; }
  async wake(ms, does, steps) {
    this.ctx.storage.kv.put("steps", steps);
    this.ctx.storage.kv.put("does", does);
    await this.ctx.storage.setAlarm(Date.now() + ms);
  }
  async alarm() {
    const does = this.ctx.storage.kv.get("does");
    if (does === "loop") for (;;) {}
    if (does === "loop once" && !(await lines(this.env)).includes("looped")) {
      await line(this.env, "looped");
      for (;;) {}
    }
    if (does === "compute") {
      // One after the other, with nothing in between, and each one about as
      // long as GOAL: half way from the last one to it, because the machine is
      // not always as fast. The clock stands still while the app computes, and
      // moves with the write.
      const kv = this.ctx.storage.kv;
      const steps = kv.get("steps");
      await line(this.env, "starts " + Date.now());
      const started = Date.now();
      const x = compute(steps);
      await line(this.env, "computed " + x);
      const took = Date.now() - started;
      await line(this.env, "took " + took);
      kv.put("steps", Math.round(steps * Math.sqrt(GOAL / Math.max(took, 1))));
      await this.ctx.storage.setAlarm(Date.now());
      return;
    }
    await line(this.env, "alarm " + VERSION);
  }
}
export default {
  async fetch(request, env) {
    id.value ??= crypto.randomUUID();
    const url = new URL(request.url);
    const value = url.searchParams.get("v");
    const room = env.ROOM?.getByName("one");
    switch (url.pathname) {
      case "/id": return new Response(id.value);
      case "/version": return new Response(VERSION);
      case "/add": {
        await line(env, value);
        await env.KV.put("last", value);
        await env.FILES.put("last", value);
        await room.add(value);
        return new Response(value);
      }
      case "/insert": await line(env, value); return new Response(value);
      case "/all": return Response.json({
        d1: await lines(env),
        kv: await env.KV.get("last"),
        r2: await (await env.FILES.get("last"))?.text() ?? null,
        room: await room.all(),
      });
      case "/lines": return Response.json(await lines(env));
      case "/wake": await room.wake(Number(value), url.searchParams.get("does"), Number(url.searchParams.get("steps"))); return new Response("ok");
      case "/compute": return new Response(String(compute(Number(value))));
      case "/send": await env.JOBS.send(value); return new Response("ok");
      case "/slow": await scheduler.wait(Number(value)); return new Response(VERSION);
    }
    return new Response("the app answers " + url.pathname);
  },
  async queue(batch, env) {
    if (env.LOOP) for (;;) {}
    for (const message of batch.messages) await line(env, `queue ${message.body} ${VERSION}`);
  },
  async scheduled(event, env) {
    if (env.LOOP) for (;;) {}
    await line(env, `cron ${event.scheduledTime / 60000} ${VERSION}`);
  },
};
"#;

/// Every store, and nothing that runs without a visit but the Durable Object.
fn stores() -> Value {
    let mut config = wrangler();
    config["d1_databases"] =
        json!([{ "binding": "DB", "database_name": "main", "database_id": "one" }]);
    config["kv_namespaces"] = json!([{ "binding": "KV", "id": "one" }]);
    config["r2_buckets"] = json!([{ "binding": "FILES", "bucket_name": "one" }]);
    config["durable_objects"] = json!({ "bindings": [{ "name": "ROOM", "class_name": "Room" }] });
    config["migrations"] = json!([{ "tag": "v1", "new_sqlite_classes": ["Room"] }]);
    config
}

/// Only the database, so nothing of the app needs a process without a visit.
fn database() -> Value {
    let mut config = wrangler();
    config["d1_databases"] = stores()["d1_databases"].clone();
    config
}

fn code(version: &str) -> String {
    APP.replace("@VERSION@", version)
}

/// `name@version`, next to its other versions.
fn add_version(volume: &Volume, name: &str, version: &str, manifest: &str, config: &Value) {
    let dir = volume
        .path("apps")
        .join(format!("{}@{version}", name.replace('/', "_")));
    write_app(&dir, &format!("{name:?}"), version, manifest, config);
    fs::write(dir.join("dist/worker.js"), code(version)).unwrap();
}

/// `w` in two versions, of which `1.0.0` is the default.
async fn two_versions(manifest: &str, config: &Value) -> (Volume, Edger) {
    let volume = Volume::new();
    for version in ["1.0.0", "2.0.0"] {
        add_version(&volume, "w", version, manifest, config);
    }
    let edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;
    (volume, edger)
}

async fn promote(edger: &Edger, version: &str) {
    let path = format!("/workers/w/promote?version={version}");
    edger.admin_ok(edger.admin(Method::POST, &path)).await;
}

fn data_folder(volume: &Volume, key: &str) -> PathBuf {
    volume.path("apps/.edger/workerd-data").join(key)
}

/// The workerd processes that run in the folder of an app.
fn owners(volume: &Volume, key: &str) -> Vec<u32> {
    let folder = data_folder(volume, key);
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        // Unreadable for a process that is not ours, or that is gone.
        if fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd == folder) {
            found.push(pid);
        }
    }
    found
}

/// `pid` is a process of the EdgeR of this test.
fn kill(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
}

/// Looks all the time at how many processes have the folder of `w`.
struct Watcher {
    stop: Arc<AtomicBool>,
    most: Arc<AtomicUsize>,
    looks: std::thread::JoinHandle<usize>,
}

impl Watcher {
    /// `parents` start the processes; new ones may be added later.
    fn start(volume: &Volume, parents: Arc<Mutex<Vec<u32>>>) -> Self {
        let (stop, most) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let folder = data_folder(volume, "w");
        let (stopped, seen) = (Arc::clone(&stop), Arc::clone(&most));
        let looks = std::thread::spawn(move || {
            let mut looks = 0;
            while !stopped.load(Ordering::SeqCst) {
                let there: Vec<u32> = parents
                    .lock()
                    .unwrap()
                    .iter()
                    .flat_map(|parent| children_named(*parent, "workerd"))
                    .filter(|pid| {
                        fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == folder)
                    })
                    .collect();
                // Read one after the other: count only the ones still there.
                let running = there.iter().filter(|pid| is_running(**pid)).count();
                let running = if there.len() > 1 && running > 1 {
                    there.iter().filter(|pid| has_lock_open(**pid)).count()
                } else {
                    running
                };
                seen.fetch_max(running, Ordering::SeqCst);
                looks += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            looks
        });
        Self { stop, most, looks }
    }

    fn never_two(self) {
        self.stop.store(true, Ordering::SeqCst);
        let looks = self.looks.join().unwrap();
        assert!(looks > 100, "{looks}");
        assert_eq!(self.most.load(Ordering::SeqCst), 1);
    }
}

/// Whether the process has a descriptor of the lock of a data folder.
fn has_lock_open(pid: u32) -> bool {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|fd| fs::read_link(fd.path()).ok())
        .any(|file| file.ends_with(".edger-lock"))
}

/// Visitors that write one value after the other, and keep what was confirmed.
struct Writers {
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<Written>>,
}

#[derive(Default)]
struct Written {
    confirmed: Vec<String>,
    refused: usize,
    /// The longest time from one confirmed write to the next.
    longest: Duration,
}

impl Writers {
    /// `ports` are tried in turn: the last one first.
    fn start(edger: &Edger, ports: Arc<Mutex<Vec<u16>>>, many: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let tasks = (0..many)
            .map(|writer| {
                let (stop, client) = (Arc::clone(&stop), edger.client.clone());
                let ports = Arc::clone(&ports);
                tokio::spawn(async move {
                    let mut written = Written::default();
                    let mut last = Instant::now();
                    for n in 0.. {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let port = *ports.lock().unwrap().last().unwrap();
                        let value = format!("{writer}-{n}");
                        let url = format!("http://127.0.0.1:{port}/w/insert?v={value}");
                        // A `POST` is never sent twice by EdgeR.
                        let answer = client.post(url).send().await;
                        let status = answer.map(|answer| answer.status().as_u16()).unwrap_or(0);
                        if status == 200 {
                            written.confirmed.push(value);
                            written.longest = written.longest.max(last.elapsed());
                            last = Instant::now();
                        } else {
                            assert!([0, 500, 502, 503].contains(&status), "{status}");
                            written.refused += 1;
                            tokio::time::sleep(Duration::from_millis(5)).await;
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
            all.refused += written.refused;
            all.longest = all.longest.max(written.longest);
        }
        all
    }
}

async fn lines(edger: &Edger, app: &str) -> Vec<String> {
    serde_json::from_str(&edger.text(&format!("/{app}/lines")).await).unwrap()
}

/// Every confirmed write is there, and once.
async fn nothing_was_lost(edger: &Edger, written: &Written) {
    let found = lines(edger, "w").await;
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
async fn every_store_outlives_the_process_the_version_and_edger() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &stores());
    // The same app, with another name on Cloudflare and for the database.
    let mut renamed = stores();
    renamed["name"] = json!("another-name");
    renamed["d1_databases"][0]["database_name"] = json!("another");
    add_version(&volume, "w", "2.0.0", "", &renamed);
    let mut edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;

    let mut all = Vec::new();
    for step in [
        "first",
        "kill workerd",
        "promote",
        "kill edger",
        "rollback",
        "recycle",
    ] {
        match step {
            "kill workerd" => {
                for pid in owners(&volume, "w") {
                    kill(pid);
                }
            }
            "promote" => promote(&edger, "2.0.0").await,
            "rollback" => promote(&edger, "1.0.0").await,
            "kill edger" => {
                drop(edger);
                edger = Edger::start(&volume).await;
            }
            "recycle" => {
                let recycle = edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
                edger.admin_ok(recycle).await;
            }
            _ => {}
        }
        let version = if ["promote", "kill edger"].contains(&step) {
            "2.0.0"
        } else {
            "1.0.0"
        };
        assert_eq!(edger.text("/w/version").await, version, "{step}");
        let last = all.last().cloned();
        let found: Value = serde_json::from_str(&edger.text("/w/all").await).unwrap();
        let expected = json!({ "d1": all, "kv": last, "r2": last, "room": all });
        assert_eq!(found, expected, "after {step}");
        edger
            .text(&format!("/w/add?v={}", step.replace(' ', "-")))
            .await;
        all.push(step.replace(' ', "-"));
    }
    let folder = data_folder(&volume, "w");
    assert_eq!(
        folder.metadata().unwrap().permissions().mode() & 0o7777,
        0o700
    );
    assert!(folder.join("app-Room").is_dir());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_hundred_swaps_have_one_owner_and_lose_no_write() {
    let (volume, edger) = two_versions("", &database()).await;
    edger.text("/w/lines").await;
    let watcher = Watcher::start(&volume, Arc::new(Mutex::new(vec![edger.child.id()])));
    let writers = Writers::start(&edger, Arc::new(Mutex::new(vec![edger.port])), 8);
    let mut stops = Vec::new();
    for swap in 0..100 {
        let version = ["2.0.0", "1.0.0"][swap % 2];
        let started = Instant::now();
        promote(&edger, version).await;
        // Never the other version, once the promotion was answered.
        assert_eq!(edger.text("/w/version").await, version);
        stops.push(started.elapsed());
    }
    let written = writers.stop().await;
    watcher.never_two();
    nothing_was_lost(&edger, &written).await;
    assert!(
        written.confirmed.len() > 1000,
        "{}",
        written.confirmed.len()
    );
    assert_eq!(written.refused, 0);
    stops.sort();
    eprintln!(
        "100 swaps, {} writes; from the promotion to the new version: median {:?}, longest {:?}; longest wait of a writer: {:?}",
        written.confirmed.len(),
        stops[50],
        stops[99],
        written.longest
    );
    assert!(written.longest < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_old_process_ends_its_visits_but_not_for_long() {
    let (volume, edger) = two_versions("", &database()).await;
    let short = edger.later("/w/slow?v=1500");
    let long = edger.later("/w/slow?v=60000");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let old = owners(&volume, "w");
    let started = Instant::now();
    promote(&edger, "2.0.0").await;
    let next = edger.later("/w/version");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(owners(&volume, "w"), old);
    assert!(!next.is_finished());
    assert_eq!(short.await.unwrap(), (200, "1.0.0".into()));
    assert_eq!(next.await.unwrap(), (200, "2.0.0".into()));
    let took = started.elapsed();
    assert!(
        (Duration::from_secs(9)..Duration::from_secs(16)).contains(&took),
        "{took:?}"
    );
    assert!(!is_running(old[0]));
    // Cut, and then sent again to the version that answers now.
    long.abort();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn only_the_default_version_opens_the_data() {
    let manifest = "minProcesses: 1\n";
    let (volume, edger) = two_versions(manifest, &database()).await;
    assert_eq!(edger.text("/w@1.0.0/version").await, "1.0.0");
    let owner = owners(&volume, "w");
    let refused = edger.open("/w@2.0.0/version").await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let body = refused.text().await.unwrap();
    assert!(body.contains("WORKERD_DATA_OTHER_VERSION"), "{body}");
    assert!(!body.contains("workerd-data"), "{body}");
    assert_eq!(edger.workerds(), owner);

    // Nor a staged one, whose install prewarms nothing either.
    let files = [
        (
            "manifest.yaml",
            format!("name: w\nversion: 3.0.0\n{manifest}"),
        ),
        ("dist/worker.js", code("3.0.0")),
        ("wrangler.json", database().to_string()),
    ];
    let staged = edger.zipped("/workers/install?staged=true", &files);
    edger.admin_ok(staged).await;
    let (status, body) = edger.get("/w@3.0.0/version").await;
    assert_eq!(status, 409, "{body}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(edger.workerds(), owner);

    promote(&edger, "2.0.0").await;
    assert_eq!(edger.text("/w@2.0.0/version").await, "2.0.0");
    assert_eq!(edger.get("/w@1.0.0/version").await.0, 409);
    // The refusals say nothing about the app: its breaker stays closed.
    for _ in 0..5 {
        assert_eq!(edger.get("/w@1.0.0/version").await.0, 409);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn who_waits_for_the_data_waits_for_its_own_time() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "timeout: 1s\n", &database());
    let edger = Edger::start(&volume).await;
    edger.text("/w/insert?v=one").await;
    let recycle = || edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0");
    edger.admin_ok(recycle()).await;
    eventually("free folder", || owners(&volume, "w").is_empty()).await;
    // As the process of another EdgeR would.
    let lock = fs::File::open(data_folder(&volume, "w").join(".edger-lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    for _ in 0..4 {
        let started = Instant::now();
        let round: Vec<_> = (0..8)
            .map(|_| {
                let request = edger.request(Method::GET, "/w/lines");
                tokio::spawn(async move { request.send().await.unwrap() })
            })
            .collect();
        for visit in round {
            let answer = visit.await.unwrap();
            assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(answer.headers()["retry-after"], "5");
            let body = answer.text().await.unwrap();
            assert!(body.contains("WORKERD_DATA_BUSY"), "{body}");
            assert!(!body.contains("workerd-data"), "{body}");
        }
        let took = started.elapsed();
        assert!((900..4000).contains(&took.as_millis()), "{took:?}");
    }
    assert!(edger.workerds().is_empty());
    let next = edger.later("/w/lines");
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(lock);
    assert_eq!(next.await.unwrap(), (200, r#"["one"]"#.into()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_alarm_and_a_message_that_wait_survive_the_swap() {
    let mut config = stores();
    config["queues"] = json!({
        "producers": [{ "binding": "JOBS", "queue": "jobs" }],
        "consumers": [{ "queue": "jobs", "max_batch_size": 10, "max_batch_timeout": 6 }],
    });
    let (_volume, edger) = two_versions("", &config).await;
    // Much more than the swap takes, on a machine that does other things too.
    edger.text("/w/wake?v=6000").await;
    edger.text("/w/send?v=one").await;
    promote(&edger, "2.0.0").await;
    // No visit in between: the app does this by itself.
    tokio::time::sleep(Duration::from_secs(9)).await;
    let mut found = lines(&edger, "w").await;
    found.sort();
    assert_eq!(found, ["alarm 2.0.0", "queue one 2.0.0"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_cron_runs_once_per_minute_and_only_in_the_default_version() {
    let mut config = database();
    config["triggers"] = json!({ "crons": ["* * * * *"] });
    // The same app where the crons are turned off.
    let quiet_volume = Volume::new();
    add_version(&quiet_volume, "w", "1.0.0", "", &config);
    let off = [("EDGER_CRON_ENABLED", "false".to_owned())];
    let quiet = Edger::start_with(&quiet_volume, &off).await;

    let minute = |now: std::time::SystemTime| {
        now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 60
    };
    let until = |second: u64| async move {
        let now = std::time::SystemTime::now();
        let into = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            % 60_000;
        let wait = (second * 1000 + 60_000 - into) % 60_000;
        tokio::time::sleep(Duration::from_millis(wait)).await;
    };
    // Away from the start of the minute, or the first one is a matter of luck.
    until(20).await;
    let (volume, edger) = two_versions("ttl: 1s\n", &config).await;
    let first = minute(std::time::SystemTime::now()) + 1;
    // Swaps right after a run, and right around the next one.
    until(2).await;
    promote(&edger, "2.0.0").await;
    until(59).await;
    for version in ["1.0.0", "2.0.0", "1.0.0", "2.0.0", "1.0.0", "2.0.0"] {
        promote(&edger, version).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    until(5).await;
    let found = lines(&edger, "w").await;
    let minutes: Vec<u64> = found
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap().parse().unwrap())
        .collect();
    assert_eq!(minutes, [first, first + 1], "{found:?}");
    assert!(found[0].ends_with(" 1.0.0"), "{found:?}");
    assert_eq!(owners(&volume, "w").len(), 1);

    assert!(quiet.workerds().is_empty());
    assert!(lines(&quiet, "w").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_that_works_without_visits_always_has_a_process() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "ttl: 1s\n", &stores());
    // It has data, and nothing to do without a visit.
    add_version(&volume, "idle", "1.0.0", "ttl: 1s\n", &database());
    let edger = Edger::start(&volume).await;
    let up = || owners(&volume, "w");
    eventually("process", || up().len() == 1).await;
    let id = edger.text("/w/id").await;
    edger.text("/idle/lines").await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(edger.text("/w/id").await, id);
    assert!(owners(&volume, "idle").is_empty());

    let killed = up()[0];
    kill(killed);
    eventually("new process", || !up().is_empty() && up() != [killed]).await;

    let toggle = |on: &str| edger.admin(Method::POST, &format!("/workers/w/{on}?version=1.0.0"));
    edger.admin_ok(toggle("disable")).await;
    eventually("end", || up().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(up().is_empty());
    edger.admin_ok(toggle("enable")).await;
    eventually("process again", || up().len() == 1).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn two_apps_with_the_same_ids_do_not_share_anything() {
    let volume = Volume::new();
    let apps = ["w", "W", "a-b", "@a/b", "@a-b/c", "@a/b-c"];
    for name in apps {
        add_version(&volume, name, "1.0.0", "", &stores());
    }
    let edger = Edger::start(&volume).await;
    for name in apps {
        edger.text(&format!("/{name}/add?v={}", name.len())).await;
        edger
            .text(&format!("/{name}/insert?v={}", name.replace('/', ".")))
            .await;
    }
    for name in apps {
        let found: Value =
            serde_json::from_str(&edger.text(&format!("/{name}/all")).await).unwrap();
        let len = name.len().to_string();
        let expected = json!({
            "d1": [len, name.replace('/', ".")],
            "kv": len,
            "r2": len,
            "room": [len],
        });
        assert_eq!(found, expected, "{name}");
    }
    let folders = fs::read_dir(volume.path("apps/.edger/workerd-data")).unwrap();
    assert_eq!(folders.count(), apps.len());
    // Each process has the lock of its own app, and of no other.
    for pid in edger.workerds() {
        let locks: Vec<_> = fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .flatten()
            .filter_map(|fd| fs::read_link(fd.path()).ok())
            .filter(|file| file.ends_with(".edger-lock"))
            .collect();
        let own = fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
        assert_eq!(locks, [own.join(".edger-lock")]);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_new_leader_waits_for_the_data_of_the_last_one() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "timeout: 3s\n", &stores());
    let first = Edger::start(&volume).await;
    first.text("/w/lines").await;
    let parents = Arc::new(Mutex::new(vec![first.child.id()]));
    let ports = Arc::new(Mutex::new(vec![first.port]));
    let watcher = Watcher::start(&volume, Arc::clone(&parents));
    let writers = Writers::start(&first, Arc::clone(&ports), 4);

    let mut leader = first;
    for (round, signal) in ["-TERM", "-KILL", "-TERM"].into_iter().enumerate() {
        let next = Edger::start(&volume).await;
        parents.lock().unwrap().push(next.child.id());
        // On standby it opens nothing: the visit is forwarded to the leader
        // (EDG-234), so it answers with the data and no process of its own.
        assert_eq!(next.get("/w/lines").await.0, 200);
        assert!(next.workerds().is_empty());

        ports.lock().unwrap().push(next.port);
        leader.signal(signal);
        let deadline = Instant::now() + PATIENCE;
        while next.get("/w/lines").await.0 != 200 {
            assert!(Instant::now() < deadline, "round {round}");
        }
        assert_eq!(owners(&volume, "w"), next.workerds());
        leader.child.wait().unwrap();
        leader = next;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let written = writers.stop().await;
    watcher.never_two();
    nothing_was_lost(&leader, &written).await;
    assert!(written.confirmed.len() > 50, "{}", written.confirmed.len());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn only_the_leader_opens_data_and_it_gives_them_back_at_once() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "timeout: 3s\n", &database());
    add_version(&volume, "plain", "1.0.0", "", &wrangler());
    let mut first = Edger::start(&volume).await;
    let next = Edger::start(&volume).await;
    // The one on standby forwards to the leader (EDG-234) and opens no
    // data of its own, even when nobody has opened it yet.
    assert_eq!(next.get("/w/lines").await.0, 200);
    assert_eq!(next.workerds(), Vec::<u32>::new());
    assert!(owners(&volume, "w")
        .iter()
        .all(|pid| children_named(first.child.id(), "workerd").contains(pid)));
    // An app without data runs there too.
    assert_eq!(next.text("/plain/version").await, "1.0.0");
    first.text("/w/insert?v=one").await;

    // Something else holds the exit of the first one.
    let slow = first.later("/plain/slow?v=8000");
    tokio::time::sleep(Duration::from_millis(300)).await;
    first.signal("-TERM");
    let deadline = Instant::now() + PATIENCE;
    while next.get("/w/lines").await.0 != 200 {
        assert!(Instant::now() < deadline);
    }
    assert!(first.child.try_wait().unwrap().is_none());
    assert_eq!(lines(&next, "w").await, ["one"]);
    assert_eq!(slow.await.unwrap(), (200, "1.0.0".into()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_stay_when_the_app_is_deleted() {
    let (volume, edger) = two_versions("", &database()).await;
    edger.text("/w/insert?v=kept").await;
    let delete =
        |version: &str| edger.admin(Method::DELETE, &format!("/workers/w?version={version}"));
    let one = edger.admin_ok(delete("2.0.0")).await;
    assert_eq!(one.get("data"), None, "{one}");
    let last = edger.admin_ok(delete("1.0.0")).await;
    assert_eq!(last["data"], "kept", "{last}");
    assert_eq!(edger.get("/w/lines").await.0, 404);
    eventually("end", || owners(&volume, "w").is_empty()).await;

    let files = [
        ("manifest.yaml", "name: w\nversion: 9.0.0\n".to_owned()),
        ("dist/worker.js", code("9.0.0")),
        ("wrangler.json", database().to_string()),
    ];
    edger
        .admin_ok(edger.zipped("/workers/install", &files))
        .await;
    assert_eq!(lines(&edger, "w").await, ["kept"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_version_installed_again_gets_the_data_of_the_last_one() {
    let volume = Volume::new();
    let edger = Edger::start(&volume).await;
    // Only an internal version may be replaced.
    let install = |code: String, query: &str| {
        let files = [
            (
                "manifest.yaml",
                "name: w\nversion: 1.0.0\nvisibility: internal\n".to_owned(),
            ),
            ("dist/worker.js", code),
            ("wrangler.json", stores().to_string()),
        ];
        edger.zipped(&format!("/workers/install{query}"), &files)
    };
    let ask = |path: &str| {
        let request = edger
            .admin(Method::GET, &format!("/workers/w/invoke/{path}"))
            .header(
                "x-edger-control-authorization",
                format!("Bearer {ROOT_KEY}"),
            );
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    let first = edger.admin_ok(install(code("first"), "")).await;
    assert_eq!(ask("insert?v=kept").await, "kept");
    let mut revision = first["revision"].as_str().unwrap().to_owned();
    for again in ["second", "third"] {
        let replace =
            install(code(again), "?force=true").header("x-edger-expected-revision", &revision);
        let replaced = edger.admin_ok(replace).await;
        revision = replaced["revision"].as_str().unwrap().to_owned();
        assert_eq!(ask("version").await, again);
        assert_eq!(ask("lines").await, r#"["kept"]"#);
        assert_eq!(edger.workerds().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_size_is_in_the_metrics_and_the_data_are_not_in_the_export() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &database());
    let edger = Edger::start(&volume).await;
    edger.text("/w/insert?v=one").await;
    drop(edger);
    // Measured at the start, and then once a minute.
    let edger = Edger::start(&volume).await;
    let line = "edger_workerd_data_bytes{worker=\"w\",namespace=\"\"}";
    let deadline = Instant::now() + PATIENCE;
    let bytes: u64 = loop {
        if let Some(bytes) = edger.metric(line).await {
            break bytes.parse().unwrap();
        }
        assert!(Instant::now() < deadline);
    };
    assert!(bytes > 4096, "{bytes}");

    let export = edger.admin(Method::GET, "/state/export");
    let export = export.send().await.unwrap().bytes().await.unwrap();
    let mut package = zip::ZipArchive::new(std::io::Cursor::new(export)).unwrap();
    assert!(package
        .file_names()
        .all(|name| !name.unwrap().contains("workerd-data")));
    let manifest: Value =
        serde_json::from_reader(package.by_name("edger-state.json").unwrap()).unwrap();
    assert_eq!(manifest["workerdData"], "excluded", "{manifest}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_link_in_the_place_of_the_data_is_refused() {
    let volume = Volume::new();
    for name in ["w", "other"] {
        add_version(&volume, name, "1.0.0", "", &database());
    }
    let edger = Edger::start(&volume).await;
    edger.text("/other/insert?v=private").await;
    symlink(data_folder(&volume, "other"), data_folder(&volume, "w")).unwrap();
    let (status, body) = edger.get("/w/lines").await;
    assert_eq!(status, 500, "{body}");
    assert!(
        body.contains("the data folder of the app cannot be used"),
        "{body}"
    );
    assert!(!body.contains("workerd-data"), "{body}");
    assert_eq!(edger.workerds().len(), 1);
}

/// A process of an app, seen from outside.
#[derive(Debug)]
struct Life {
    pid: u32,
    started: Instant,
    ended: Option<Instant>,
    /// CPU time in seconds.
    cpu: f64,
}

/// The processes of `w`, until `many` of them ended.
async fn lives(volume: &Volume, many: usize, limit: Duration) -> Vec<Life> {
    let mut lives: Vec<Life> = Vec::new();
    let deadline = Instant::now() + limit;
    while lives.iter().filter(|life| life.ended.is_some()).count() < many {
        assert!(Instant::now() < deadline, "{lives:?}");
        let now = owners(volume, "w");
        for life in lives.iter_mut().filter(|life| life.ended.is_none()) {
            if now.contains(&life.pid) {
                life.cpu = cpu_seconds(life.pid).unwrap_or(life.cpu);
            } else {
                life.ended = Some(Instant::now());
            }
        }
        for pid in now {
            if !lives.iter().any(|life| life.pid == pid) {
                lives.push(Life {
                    pid,
                    started: Instant::now(),
                    ended: None,
                    cpu: 0.0,
                });
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    lives
}

fn cpu_seconds(pid: u32) -> Option<f64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks: u64 = fields[11].parse::<u64>().ok()? + fields[12].parse::<u64>().ok()?;
    // Always 100 a second in what the kernel shows.
    Some(ticks as f64 / 100.0)
}

/// `w` starts to loop without any visit: its process is killed, and each next
/// one, which loops again, is killed sooner and comes later.
async fn a_loop_is_cut(volume: &Volume, many: usize, limit: Duration) {
    let lives = lives(volume, many, limit).await;
    let waits: Vec<_> = lives
        .windows(2)
        .map(|two| two[1].started - two[0].ended.unwrap())
        .collect();
    eprintln!(
        "CPU of each process: {:?}; waits between them: {waits:?}",
        lives.iter().map(|life| life.cpu).collect::<Vec<_>>()
    );
    // At most 30 s until it is asked, and 5 s to answer.
    assert!(lives[0].cpu < 38.0, "{lives:?}");
    for life in &lives[1..many] {
        assert!(life.cpu < 9.0, "{lives:?}");
    }
    for (wait, least) in waits.iter().zip([9.5, 19.5]) {
        assert!(wait.as_secs_f64() > least, "{waits:?}");
    }
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    let said: Vec<_> = log
        .lines()
        .filter(|line| line.contains("workerd process gave no answer in 5000 ms; killed"))
        .collect();
    assert!(said.len() >= many, "{log}");
    assert!(
        said.iter()
            .all(|line| line.contains("worker=w") && line.contains("version=1.0.0")),
        "{said:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_alarm_in_a_loop_is_cut_without_any_visit() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &stores());
    let edger = Edger::start(&volume).await;
    edger.text("/w/wake?v=100&does=loop").await;
    a_loop_is_cut(&volume, 3, Duration::from_secs(120)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_queue_consumer_in_a_loop_is_cut_without_any_visit() {
    let volume = Volume::new();
    let mut config = database();
    config["vars"] = json!({ "LOOP": "yes" });
    config["queues"] = json!({
        "producers": [{ "binding": "JOBS", "queue": "jobs" }],
        "consumers": [{ "queue": "jobs", "max_batch_timeout": 1 }],
    });
    add_version(&volume, "w", "1.0.0", "", &config);
    let edger = Edger::start(&volume).await;
    edger.text("/w/send?v=one").await;
    a_loop_is_cut(&volume, 3, Duration::from_secs(120)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_cron_in_a_loop_is_cut_without_any_visit() {
    let volume = Volume::new();
    let mut config = database();
    config["vars"] = json!({ "LOOP": "yes" });
    config["triggers"] = json!({ "crons": ["* * * * *"] });
    add_version(&volume, "w", "1.0.0", "", &config);
    let _edger = Edger::start(&volume).await;
    // It may take a minute to start, each time.
    a_loop_is_cut(&volume, 2, Duration::from_secs(200)).await;
}

/// Steps that take the app about `goal` to compute, at the speed it has now:
/// measured again until one measure is right.
async fn steps_for(edger: &Edger, goal: Duration) -> u64 {
    let mut steps = 50_000_000u64;
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let started = Instant::now();
        edger.text(&format!("/w/compute?v={steps}")).await;
        let of_goal = started.elapsed().as_secs_f64() / goal.as_secs_f64();
        if (0.8..1.2).contains(&of_goal) {
            return steps;
        }
        assert!(Instant::now() < deadline, "{steps}: {of_goal}");
        steps = (steps as f64 / of_goal) as u64;
    }
}

/// Not a loop: 3 s of work, again and again, for longer than it takes until the
/// process is asked. On a busy machine one of them may take 5 s, and to cut that
/// one is right: then it was not the work that this test is about, which starts
/// again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_alarm_that_computes_for_three_seconds_is_not_cut() {
    for _ in 0..6 {
        if alarms_of_three_seconds_are_not_cut().await {
            return;
        }
    }
    panic!("the machine is too busy: one of the alarms always took 5 s");
}

/// `false` when one of them took too long.
async fn alarms_of_three_seconds_are_not_cut() -> bool {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &stores());
    let edger = Edger::start(&volume).await;
    let steps = steps_for(&edger, Duration::from_secs(3)).await;
    let process = owners(&volume, "w");
    edger
        .text(&format!("/w/wake?v=0&does=compute&steps={steps}"))
        .await;
    let numbers = |lines: &[String], what: &str| -> Vec<u64> {
        let numbers = lines.iter().filter_map(|line| line.strip_prefix(what));
        numbers.map(|number| number.parse().unwrap()).collect()
    };
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(45) {
        if !is_running(process[0]) {
            let cut = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let cut = cut.as_millis() as u64;
            let starts = numbers(&lines(&edger, "w").await, "starts ");
            let ran = cut - starts.iter().filter(|at| **at <= cut).max().unwrap();
            assert!(ran >= 4900, "cut after {ran} ms");
            eprintln!("cut after {ran} ms, which is too long for this test");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut took = numbers(&lines(&edger, "w").await, "took ");
    eprintln!("each one took, in ms: {took:?}");
    assert_eq!(kills(&volume), 0);
    assert_eq!(owners(&volume, "w"), process);
    // There was no pause.
    assert!(took.iter().sum::<u64>() > 30_000, "{took:?}");
    took.sort_unstable();
    (2000..4500).contains(&took[took.len() / 2])
}

/// [`eventually`] with more, or less, patience.
async fn eventually_within(limit: Duration, what: &str, mut reached: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !reached() {
        assert!(Instant::now() < deadline, "no {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The kills that the log has so far.
fn kills(volume: &Volume) -> usize {
    let log = fs::read_to_string(volume.path("edger.log")).unwrap();
    log.matches("gave no answer in 5000 ms; killed").count()
}

/// The app was in a loop, once. From then on it is asked every second, and has
/// visits that compute for longer than an answer may take.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn visits_that_compute_for_long_are_not_cut_after_a_loop() {
    let volume = Volume::new();
    // Only a busy machine needs that long.
    add_version(&volume, "w", "1.0.0", "timeout: 60s\n", &stores());
    let edger = Edger::start(&volume).await;
    edger.text("/w/wake?v=100&does=loop%20once").await;
    eventually_within(Duration::from_secs(60), "kill", || kills(&volume) == 1).await;
    eventually_within(Duration::from_secs(30), "process", || {
        !owners(&volume, "w").is_empty()
    })
    .await;
    let mut steps = steps_for(&edger, Duration::from_secs(8)).await;
    let process = owners(&volume, "w");
    let started = Instant::now();
    let mut visits = Vec::new();
    while started.elapsed() < Duration::from_secs(100) {
        let visit = Instant::now();
        // Not repeated by EdgeR when its process is killed.
        let answer = edger.request(Method::POST, &format!("/w/compute?v={steps}"));
        let status = answer
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        let took = visit.elapsed().as_secs_f64();
        visits.push((status, (took * 10.0).round() / 10.0));
        if status == 200 {
            steps = (steps as f64 * (8.0 / took).sqrt()) as u64;
        }
    }
    eprintln!("status and seconds of each visit: {visits:?}");
    assert!(
        visits.iter().all(|(status, _)| *status == 200),
        "{visits:?}"
    );
    let long = visits.iter().filter(|(_, took)| *took > 6.0).count();
    assert!(long >= 4, "{visits:?}");
    assert_eq!(kills(&volume), 1);
    assert_eq!(owners(&volume, "w"), process);
}

/// With visits all the time, the process is not asked. The `timeout` of the
/// first visit that finds the app in a loop is what notices it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_alarm_in_a_loop_is_cut_while_visits_keep_coming() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &stores());
    let edger = Arc::new(Edger::start(&volume).await);
    edger.text("/w/wake?v=1000&does=loop").await;
    let process = owners(&volume, "w");
    let started = Instant::now();
    let over = Arc::new(AtomicBool::new(false));
    let visitors: Vec<_> = (0..4)
        .map(|_| {
            let (edger, over) = (Arc::clone(&edger), Arc::clone(&over));
            tokio::spawn(async move {
                while !over.load(Ordering::SeqCst) {
                    // It fails when it finds the loop, and does not give up
                    // before that.
                    let visit = edger.request(Method::GET, "/w/version");
                    let _ = visit.timeout(Duration::from_secs(60)).send().await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
        })
        .collect();
    eventually_within(Duration::from_secs(90), "kill", || !is_running(process[0])).await;
    let took = started.elapsed();
    over.store(true, Ordering::SeqCst);
    for visitor in visitors {
        visitor.abort();
    }
    eprintln!("cut after {took:?}");
    // 1 s until the loop, the `timeout` of 30 s and 5 s for the answer.
    assert!(took > Duration::from_secs(30), "{took:?}");
    assert!(took < Duration::from_secs(40), "{took:?}");
    // The line goes to the log after the kill.
    eventually("line of the kill", || kills(&volume) >= 1).await;
}

/// What an operator does to an app that waits because it was in a loop, and
/// whether its next process comes at once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_that_was_changed_or_turned_on_again_does_not_wait() {
    let cases: [(&str, &[&str], bool); 5] = [
        ("new files", &["files?version=1.0.0"], true),
        ("a recycle", &["recycle?version=1.0.0"], true),
        (
            "disable and enable",
            &["disable?version=1.0.0", "enable?version=1.0.0"],
            true,
        ),
        ("an enable", &["enable?version=1.0.0"], true),
        // It is not the version that has the data and that was in a loop.
        (
            "a recycle and an enable of another version",
            &["recycle?version=2.0.0", "enable?version=2.0.0"],
            false,
        ),
    ];
    let mut tests = tokio::task::JoinSet::new();
    for (what, calls, at_once) in cases {
        tests.spawn(async move {
            let (volume, edger) = two_versions("", &stores()).await;
            edger.text("/w/wake?v=100&does=loop").await;
            eventually_within(Duration::from_secs(60), "kill", || kills(&volume) == 1).await;
            eventually("end", || owners(&volume, "w").is_empty()).await;
            // The Keeper saw it too: it waits 10 s.
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(owners(&volume, "w").is_empty(), "{what}");
            for call in calls {
                let path = format!("/workers/w/{call}");
                let request = if call.starts_with("files") {
                    let fixed = code("1.0.0").replace("for (;;) {}", "");
                    edger.zipped(&path, &[("dist/worker.js", fixed)])
                } else {
                    edger.admin(Method::POST, &path)
                };
                edger.admin_ok(request).await;
            }
            let changed = Instant::now();
            let limit = Duration::from_secs(if at_once { 1 } else { 5 });
            while owners(&volume, "w").is_empty() && changed.elapsed() < limit {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let back = !owners(&volume, "w").is_empty();
            let took = changed.elapsed();
            eprintln!("{what}: a process: {back}, after {took:?}");
            (what, back == at_once)
        });
    }
    let wrong: Vec<_> = tests
        .join_all()
        .await
        .into_iter()
        .filter_map(|(what, right)| (!right).then_some(what))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// An app with data that was visited does not make the exit of EdgeR longer: its
/// slot is still in the pool, and its process is gone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn edger_ends_as_soon_with_a_visited_app_that_has_data() {
    for (what, config) in [
        ("no data", wrangler()),
        ("D1", database()),
        ("a Durable Object", stores()),
    ] {
        let volume = Volume::new();
        add_version(&volume, "w", "1.0.0", "", &config);
        let mut edger = Edger::start(&volume).await;
        assert_eq!(edger.text("/w/version").await, "1.0.0");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        edger.signal("-TERM");
        eventually("exit", || edger.child.try_wait().unwrap().is_some()).await;
        let took = started.elapsed();
        eprintln!("exit with {what}: {took:?}");
        assert!(took < Duration::from_secs(4), "{what}: {took:?}");
        assert!(owners(&volume, "w").is_empty());
        let log = fs::read_to_string(volume.path("edger.log")).unwrap();
        for false_alarm in ["drain deadline", "still has the data"] {
            assert!(!log.contains(false_alarm), "{what}: {log}");
        }
    }
}

/// The pool gives up the version that was visited longest ago when too many are
/// in use. That is not a failure of the app.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_that_the_pool_gives_up_again_and_again_has_a_process_at_once() {
    let volume = Volume::new();
    add_version(&volume, "w", "1.0.0", "", &stores());
    // One more than the pool keeps.
    let others: Vec<_> = (0..33).map(|n| format!("other{n}")).collect();
    for name in &others {
        add_version(&volume, name, "1.0.0", "", &wrangler());
    }
    let edger = Edger::start(&volume).await;
    let mut slowest = Duration::ZERO;
    for round in 0..5 {
        edger.text("/w/version").await;
        let old = owners(&volume, "w");
        assert_eq!(old.len(), 1);
        for name in &others {
            edger.text(&format!("/{name}/version")).await;
        }
        eventually("eviction", || owners(&volume, "w") != old).await;
        let gone = Instant::now();
        eventually("process", || owners(&volume, "w").len() == 1).await;
        slowest = slowest.max(gone.elapsed());
        assert!(
            slowest < Duration::from_millis(1500),
            "{round}: {slowest:?}"
        );
    }
    eprintln!("longest time without a process: {slowest:?}");
}
