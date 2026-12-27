//! EDG-164: an app on workerd with data, through the ends of the instance that
//! has its folder. Real workerd (`EDGER_WORKERD_BIN`), `--ignored`.
#![cfg(target_os = "linux")]

#[path = "spare_lab/mod.rs"]
mod spare_lab;

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use spare_lab::*;

const APP: &str = r#"
const line = async (env, what) => {
  await env.DB.exec("CREATE TABLE IF NOT EXISTS lines (what TEXT)");
  await env.DB.prepare("INSERT INTO lines VALUES (?)").bind(what).run();
};
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/all") {
      const all = await env.DB.prepare("SELECT what FROM lines").all();
      return Response.json(all.results.map((row) => row.what));
    }
    const what = url.searchParams.get("v");
    await line(env, what);
    return new Response("kept " + what);
  },
  async queue(batch, env) { for (const m of batch.messages) await line(env, "queue " + m.body); },
};
"#;

/// The processes whose folder is the one with the data of the app.
fn owners(volume: &Volume) -> usize {
    let folder = volume.path("apps/.edger/workerd-data/w");
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|entry| fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd == folder))
        .count()
}

/// W4: one owner at a time, and nothing that was confirmed is lost.
#[test]
#[ignore = "needs workerd"]
fn the_data_of_an_app_have_one_owner_through_every_end() {
    let binary = std::env::var("EDGER_WORKERD_BIN").expect("EDGER_WORKERD_BIN");
    let volume = Volume::new();
    let wrangler = r#"{ "name": "w", "main": "dist/worker.js", "compatibility_date": "2026-12-01",
        "no_bundle": true,
        "d1_databases": [{ "binding": "DB", "database_name": "main", "database_id": "one" }],
        "queues": { "producers": [{ "binding": "JOBS", "queue": "jobs" }], "consumers": [{ "queue": "jobs" }] } }"#;
    volume.app(
        "w",
        "timeout: 30s\nminProcesses: 1\nttl: 5m\n",
        &[("wrangler.json", wrangler), ("dist/worker.js", APP)],
    );
    let edger = Edger::start(
        &volume,
        &[
            ("EDGER_JS_RUNTIME", "workerd"),
            ("EDGER_WORKERD_BIN", &binary),
        ],
    );
    let swaps = std::env::var("EDGER_SPARE_SWAPS").map_or(4, |swaps| swaps.parse().unwrap());
    let (stop, most, kept) = (
        AtomicBool::new(false),
        AtomicUsize::new(0),
        Mutex::new(vec![]),
    );
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                most.fetch_max(owners(&volume), Ordering::Relaxed);
            }
        });
        for writer in 0..4 {
            let (edger, stop, kept) = (&edger, &stop, &kept);
            scope.spawn(move || {
                for number in 0.. {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let what = format!("{writer}-{number}");
                    let path = format!("/w/add?v={what}");
                    let reply = edger.call_as(ROOT_KEY, "GET", &path, b"");
                    if reply.is_some_and(|reply| reply.body == format!("kept {what}")) {
                        kept.lock().unwrap().push(what);
                    }
                }
            });
        }
        let _stop = StopOnDrop(&stop);
        for _ in 0..swaps {
            edger.wait_spare();
            let before = kept.lock().unwrap().len();
            wait_until(
                "writes",
                || kept.lock().unwrap().len() > before + 20,
                || edger.log(),
            );
            assert_eq!(owners(&volume), 1);
            edger.kill_active();
        }
        let before = kept.lock().unwrap().len();
        wait_until(
            "writes",
            || kept.lock().unwrap().len() > before + 20,
            || edger.log(),
        );
        std::thread::sleep(Duration::from_millis(200));
    });
    let kept = kept.into_inner().unwrap();
    let all = edger.ok("GET", "/w/all", b"").json();
    let all: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let lost: Vec<_> = kept
        .iter()
        .filter(|what| !all.contains(&what.as_str()))
        .collect();
    println!(
        "{swaps} ends, {} writes confirmed, {} lost, at most {} owners",
        kept.len(),
        lost.len(),
        most.load(Ordering::Relaxed)
    );
    assert!(lost.is_empty(), "{lost:?}");
    assert_eq!(most.load(Ordering::Relaxed), 1);
}
