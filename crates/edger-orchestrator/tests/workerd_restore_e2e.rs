//! EDG-212: the data of an app on workerd are restored from the outside,
//! through the real `edger` binary and a real workerd (`EDGER_WORKERD_BIN`).
//!
//! A copy is taken with `POST .../data/backup` (EDG-163). A restore makes and
//! checks a whole copy of the wanted one in `.swap-*`, closes the process that
//! has the data, and exchanges the two folders in ONE step, so the app serves
//! exactly one whole set at any moment. What left becomes `before-<date>`,
//! restorable in the same way.
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Method;
use serde_json::{json, Value};
use workerd_lab::*;

const APP: &str = r#"
import { DurableObject } from "cloudflare:workers";
export class Room extends DurableObject {
  add(value) { this.ctx.storage.kv.put(value, 1); }
  has(value) { return this.ctx.storage.kv.get(value) === 1; }
}
const large = (value) => value + ":" + "x".repeat(60000);
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const value = url.searchParams.get("v");
    const room = (value) => env.ROOM.getByName(value.split("-")[0]);
    switch (url.pathname) {
      case "/slow":
        await new Promise((done) => setTimeout(done, +value));
        return new Response("ok");
      case "/fill": {
        const file = new Uint8Array(1 << 20);
        for (let at = 0; at < file.length; at += 65536) crypto.getRandomValues(file.subarray(at, at + 65536));
        for (let one = 0; one < +value; one++) await env.FILES.put("fill-" + one, file);
        // Large enough to be a file, and not a row of the index.
        await env.KV.put("fill", file);
        return new Response("ok");
      }
      case "/version": return new Response("@VERSION@");
      case "/sql": {
        try {
          const db = env[url.searchParams.get("db") ?? "DB"];
          return Response.json((await db.prepare(await request.text()).raw()));
        } catch (error) { return new Response(error.message, { status: 500 }); }
      }
      case "/put": {
        // A new key in every store, and one that is written again and again.
        const hot = "hot" + value.split("-")[0];
        await env.DB.prepare("INSERT INTO lines VALUES (?)").bind(value).run();
        await env.KV.put(value, large(value));
        await env.KV.put(hot, large(value));
        await env.FILES.put(value, large(value));
        await env.FILES.put(hot, large(value));
        await room(value).add(value);
        return new Response(value);
      }
      case "/missing": {
        const missing = [];
        for (const value of await request.json()) {
          const rows = await env.DB.prepare("SELECT count(*) AS n FROM lines WHERE what = ?").bind(value).all();
          const found = [
            rows.results[0].n >= 1,
            (await env.KV.get(value)) === large(value),
            (await (await env.FILES.get(value))?.text()) === large(value),
            await room(value).has(value),
          ];
          const hot = "hot" + value.split("-")[0];
          found.push((await env.KV.get(hot))?.length > 60000);
          found.push((await (await env.FILES.get(hot))?.text())?.length > 60000);
          if (found.includes(false)) missing.push([value, found]);
        }
        return Response.json(missing);
      }
    }
    return new Response("the app answers " + url.pathname);
  },
};
"#;

fn database(migrations: Option<&str>) -> Value {
    let mut config = wrangler();
    config["d1_databases"] = json!([{ "binding": "DB", "database_id": "one" }]);
    if let Some(directory) = migrations {
        config["d1_databases"][0]["migrations_dir"] = json!(directory);
    }
    config
}

/// Every store, and `lines` made by a migration.
fn stores() -> Value {
    let mut config = database(Some("migrations"));
    config["kv_namespaces"] = json!([{ "binding": "KV", "id": "one" }]);
    config["r2_buckets"] = json!([{ "binding": "FILES", "bucket_name": "one" }]);
    config["durable_objects"] = json!({ "bindings": [{ "name": "ROOM", "class_name": "Room" }] });
    config["migrations"] = json!([{ "tag": "v1", "new_sqlite_classes": ["Room"] }]);
    config
}

const LINES: (&str, &str) = ("migrations/0001.sql", "CREATE TABLE lines (what TEXT)");

/// A second migration for the version that has one more table.
const EXTRA: (&str, &str) = (
    "migrations/0002.sql",
    "CREATE TABLE extra (what TEXT); INSERT INTO extra VALUES ('migrated');",
);

fn add(volume: &Volume, name: &str, version: &str, config: &Value, files: &[(&str, &str)]) {
    // A rescan reads it.
    fs::create_dir_all(volume.path("overlay")).unwrap();
    let dir = volume.path("apps").join(format!("{name}@{version}"));
    write_app(&dir, name, version, "", config);
    fs::write(
        dir.join("dist/worker.js"),
        APP.replace("@VERSION@", version),
    )
    .unwrap();
    for (path, text) in files {
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        fs::write(dir.join(path), text).unwrap();
    }
}

async fn sql(edger: &Edger, path: &str, query: &str) -> (u16, Value) {
    let request = edger.request(Method::POST, path).body(query.to_owned());
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&body).unwrap_or(Value::from(body)),
    )
}

/// The rows of a query, once the app answers.
async fn rows(edger: &Edger, path: &str, query: &str) -> Value {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (status, body) = sql(edger, path, query).await;
        if status == 200 {
            return body;
        }
        assert!(
            status == 503 && Instant::now() < deadline,
            "{status}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the app is missing of each key: empty when every store kept every value.
async fn missing(edger: &Edger, keys: &[&str]) -> Vec<Value> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let request = edger.request(Method::POST, "/w/missing").json(&json!(keys));
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        if status == 200 {
            return response.json::<Vec<Value>>().await.unwrap();
        }
        // The app may be starting after a recycle or an exchange.
        assert!(status == 503 && Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn data_folder(volume: &Volume, key: &str) -> PathBuf {
    volume.path("apps/.edger/workerd-data").join(key)
}

fn backups_place(volume: &Volume, key: &str) -> PathBuf {
    volume.path("apps/.edger/workerd-backups").join(key)
}

/// Every folder in the copies place, the dot ones included.
fn copies(volume: &Volume, key: &str) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(backups_place(volume, key))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

/// The app has every value of `there`, whole, and nothing of `gone`. Each value has
/// its own part before the `-`, so that no store has a key of two of them.
async fn has_exactly(edger: &Edger, there: &[String], gone: &[String]) {
    let keys: Vec<_> = there.iter().chain(gone).map(String::as_str).collect();
    let missing = missing(edger, &keys).await;
    let found: Vec<_> = missing.iter().map(|one| one[0].as_str().unwrap()).collect();
    assert_eq!(found, gone, "{missing:?}");
    for one in &missing {
        assert_eq!(
            one[1],
            json!(vec![false; 6]),
            "a part of it is there: {one}"
        );
    }
}

/// The workerd processes of `edger`: none may hold a folder of the copies place.
fn holders_of_copies(edger: &Edger, volume: &Volume) -> Vec<u32> {
    let place = backups_place(volume, "w");
    edger
        .workerds()
        .into_iter()
        .filter(|pid| {
            fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(&place))
        })
        .collect()
}

/// `POST .../data/backup`, answering the name of the copy.
async fn backup(edger: &Edger, name: &str) -> String {
    let body = edger
        .admin_ok(
            edger
                .admin(Method::POST, &format!("/workers/{name}/data/backup"))
                .timeout(Duration::from_secs(120)),
        )
        .await;
    body["backup"]["name"].as_str().unwrap().to_owned()
}

/// `POST .../data/restore`, answering status and body.
async fn restore(edger: &Edger, name: &str, wanted: &Value) -> (u16, Value) {
    let request = edger
        .admin(Method::POST, &format!("/workers/{name}/data/restore"))
        .timeout(Duration::from_secs(120))
        .json(wanted);
    restore_of(request).await
}

async fn restore_of(request: reqwest::RequestBuilder) -> (u16, Value) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (
        status,
        response.json::<Value>().await.unwrap_or(Value::Null),
    )
}

/// What the response of a restore promises, and what the exchange must have
/// left in the copies place: the place, after the exchange, holds exactly the
/// names the test says, with no dot leftovers.
fn settled(copy: &str, body: &Value, kept: &[String], expected: &[&str]) {
    assert_eq!(body["restored"], copy, "{body}");
    assert!(body["bytes"].as_u64().unwrap() > 100_000, "{body}");
    assert!(body["stoppedMs"].as_u64().unwrap() < 60_000, "{body}");
    assert!(body["durationMs"].as_u64().unwrap() < 120_000, "{body}");
    assert!(!body.to_string().contains('/'), "{body}");
    let keys: BTreeSet<String> = body.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["restored", "bytes", "durationMs", "stoppedMs", "replaced"]
            .map(String::from)
            .into_iter()
            .collect(),
        "{body}"
    );
    let replaced = body["replaced"].as_str().unwrap();
    assert!(replaced.starts_with("before-"), "{body}");
    let of: BTreeSet<&str> = expected.iter().copied().collect();
    let mut wanted = of;
    wanted.insert(replaced);
    let got: BTreeSet<&str> = kept.iter().map(String::as_str).collect();
    assert_eq!(got, wanted, "{kept:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_restore_brings_back_every_store_while_another_app_goes_on() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    add(&volume, "x", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    edger.text("/w/put?v=a-1").await;
    edger.text("/x/put?v=a-0").await;

    let copy = backup(&edger, "w").await;
    edger.text("/w/put?v=b-0").await;

    // The neighbor, watched without a pause while the exchange runs. The
    // watch counts probes, so it needs a moment of them before the exchange,
    // which is fast for an app this small.
    let watching = Neighbor::watch(&edger, "/x/version");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (status, body) = restore(&edger, "w", &json!({ "backup": copy })).await;
    assert_eq!(status, 200, "{body}");
    watching.never_noticed().await;

    // Every store is back, through the app's own routes.
    assert!(missing(&edger, &["a-0", "a-1"]).await.is_empty());
    let gone = missing(&edger, &["b-0"]).await;
    assert_eq!(gone[0][0], "b-0", "{gone:?}");
    // Gone from EVERY store: the restore brought back the whole first set.
    let flags = gone[0][1].as_array().unwrap();
    assert_eq!(flags.len(), 6, "{gone:?}");
    assert!(flags.iter().all(|found| found == &json!(false)), "{gone:?}");

    // The route lists what can be restored: the copy and what the exchange
    // replaced, and nothing else is in the place.
    let listed = edger
        .admin_ok(edger.admin(Method::GET, "/workers/w/data/backups"))
        .await;
    let entries: Vec<(&str, bool)> = listed["backups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| {
            (
                one["name"].as_str().unwrap(),
                one["replaced"].as_bool().unwrap(),
            )
        })
        .collect();
    let replaced = body["replaced"].as_str().unwrap();
    assert!(entries.contains(&(copy.as_str(), false)), "{listed}");
    assert!(entries.contains(&(replaced, true)), "{listed}");
    settled(&copy, &body, &copies(&volume, "w"), &[copy.as_str()]);
    assert!(holders_of_copies(&edger, &volume).is_empty());

    // What the app had comes back in the same way.
    let (status, body) = restore(&edger, "w", &json!({ "backup": replaced })).await;
    assert_eq!(status, 200, "{body}");
    assert!(missing(&edger, &["a-0", "a-1", "b-0"]).await.is_empty());

    // The other app kept everything it had.
    assert_eq!(
        rows(&edger, "/x/sql", "SELECT what FROM lines").await,
        json!([["a-0"]])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_visit_in_progress_ends_before_the_data_leave() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = backup(&edger, "w").await;
    edger.text("/w/put?v=b-0").await;

    // A visit that is running when the restore is asked for.
    let slow = edger.later("/w/slow?v=3000");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!slow.is_finished());
    // One that arrives meanwhile waits too, until the app has the copy.
    let arrived = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let query = edger.request(Method::POST, "/w/sql");
        let query = query.body("SELECT what FROM lines").send().await.unwrap();
        (query.status().as_u16(), query.text().await.unwrap())
    };
    let wanted = json!({ "backup": copy });
    let ((status, body), arrived) = tokio::join!(restore(&edger, "w", &wanted), arrived);
    assert_eq!(arrived, (200, "[[\"a-0\"]]".to_owned()));
    // It waited for the visit, and did not cut it.
    assert_eq!(status, 200, "{body}");
    assert!(body["stoppedMs"].as_u64().unwrap() > 2_000, "{body}");
    assert_eq!(slow.await.unwrap(), (200, "ok".to_owned()));

    // The restored state serves, on a process that was started after it.
    assert!(missing(&edger, &["a-0"]).await.is_empty());
    assert!(!missing(&edger, &["b-0"]).await.is_empty());
    settled(&copy, &body, &copies(&volume, "w"), &[copy.as_str()]);
    // No process stayed with the folder that left: none of them runs in the
    // copies place.
    assert!(holders_of_copies(&edger, &volume).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_damaged_copy_is_refused_and_the_app_does_not_notice() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let good = backup(&edger, "w").await;
    edger.text("/w/put?v=b-0").await;
    edger.text("/w/fill?v=1").await;
    let broken = backup(&edger, "w").await;

    // Each time another file of the copy, which is put back after it.
    let copy = backups_place(&volume, "w").join(&broken);
    let pids = edger.workerds();
    let first = |store: &str, is_it: fn(&str) -> bool| -> PathBuf {
        let (mut files, mut pending) = (Vec::new(), vec![copy.join(store)]);
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if is_it(path.file_name().unwrap().to_str().unwrap()) {
                    files.push(path);
                }
            }
        }
        files.sort();
        assert!(!files.is_empty(), "{store}");
        files.remove(0)
    };
    let database = |name: &str| name.ends_with(".sqlite") && name != "metadata.sqlite";
    type Damage = fn(&mut Vec<u8>);
    let damages: [(PathBuf, Damage); 4] = [
        (first("d1", database), |file| {
            let from = file.len().saturating_sub(4096);
            file[from..].fill(0xff);
        }),
        (first("d1", database), |file| file.truncate(file.len() / 2)),
        (first("r2/blobs", |_| true), |file| file[100] ^= 1),
        (first("kv/blobs", |_| true), |file| file.clear()),
    ];
    for (path, damage) in damages {
        let good = fs::read(&path).unwrap();
        let mut bad = good.clone();
        damage(&mut bad);
        if bad.is_empty() {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, bad).unwrap();
        }
        let (status, body) = restore(&edger, "w", &json!({ "backup": broken })).await;
        assert_eq!(status, 409, "{}: {body}", path.display());
        assert_eq!(body["code"], "WORKERD_BACKUP_DAMAGED", "{body}");
        fs::write(&path, good).unwrap();
    }
    assert_eq!(edger.workerds(), pids);

    // The app did not notice: the same state serves, and it keeps working.
    assert!(missing(&edger, &["b-0"]).await.is_empty());
    edger.text("/w/put?v=c-0").await;
    assert!(missing(&edger, &["b-0", "c-0"]).await.is_empty());

    // The refusal leaves nothing: the `.swap-*` of the copy that failed the
    // check is cleaned before the answer. Only a kill can leave one behind.
    let left = copies(&volume, "w");
    assert!(left.iter().all(|name| !name.starts_with('.')), "{left:?}");

    // The good copy still restores.
    let (status, body) = restore(&edger, "w", &json!({ "backup": good })).await;
    assert_eq!(status, 200, "{body}");
    assert!(missing(&edger, &["a-0"]).await.is_empty());
    assert!(!missing(&edger, &["b-0", "c-0"]).await.is_empty());
    settled(
        &good,
        &body,
        &copies(&volume, "w"),
        &[good.as_str(), broken.as_str()],
    );

    // And a fresh copy after the failure is clean and leaves nothing behind.
    backup(&edger, "w").await;
    assert!(
        copies(&volume, "w")
            .iter()
            .all(|name| !name.starts_with('.')),
        "{:?}",
        copies(&volume, "w")
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_restore_refuses_what_it_should() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = backup(&edger, "w").await;
    let kept = copies(&volume, "w");

    // Names that are not a copy of this app: none, `..`, `../w`, a temporary,
    // and the empty one. Nothing reaches out of the folder.
    for name in ["nope", "..", "../w", ".new-x", ""] {
        let (status, body) = restore(&edger, "w", &json!({ "backup": name })).await;
        assert_eq!(
            (status, &body["code"]),
            (404, &json!("NOT_FOUND")),
            "{name}"
        );
    }
    // An app nobody installed.
    let (status, body) = restore(&edger, "nobody", &json!({ "backup": copy })).await;
    assert_eq!(
        (status, &body["code"]),
        (404, &json!("NOT_FOUND")),
        "{body}"
    );

    // Bodies that are not one object with the one name.
    for body in [
        "",
        "[]",
        "{}",
        "{\"backup\":1}",
        "{\"backup\":\"x\",\"extra\":1}",
        "{\"backup\":null}",
    ] {
        let request = edger
            .admin(Method::POST, "/workers/w/data/restore")
            .header("content-type", "application/json")
            .body(body.to_owned());
        let (status, body) = restore_of(request).await;
        assert_eq!(
            (status, &body["code"]),
            (400, &json!("VALIDATION_ERROR")),
            "{body}"
        );
    }

    // The route is root's: no credential, and one broad key that is not root.
    let request = edger
        .request(Method::POST, "/api/admin/workers/w/data/restore")
        .json(&json!({ "backup": copy }));
    assert_eq!(restore_of(request).await.0, 401);
    let minted = edger
        .admin_ok(edger.admin(Method::POST, "/keys").json(&json!({
            "name": "broad-but-rootless",
            "permissions": [
                "workers:read",
                "workers:install",
                "workers:delete",
                "workers:toggle",
                "workers:promote",
            ],
            "namespaces": ["*"],
            "workers": ["*"],
        })))
        .await;
    let key = minted["rawKey"].as_str().unwrap().to_owned();
    let request = edger
        .request(Method::POST, "/api/admin/workers/w/data/restore")
        .bearer_auth(&key)
        .json(&json!({ "backup": copy }));
    let (status, body) = restore_of(request).await;
    assert_eq!(
        (status, &body["code"]),
        (403, &json!("FORBIDDEN")),
        "{body}"
    );

    // Nothing moved: the state and the copies are what they were.
    assert!(missing(&edger, &["a-0"]).await.is_empty());
    assert_eq!(copies(&volume, "w"), kept);

    // One at a time.
    edger.text("/w/fill?v=60").await;
    let large = json!({ "backup": backup(&edger, "w").await });
    let two = tokio::join!(restore(&edger, "w", &large), restore(&edger, "w", &large));
    let mut answers = [&two.0, &two.1].map(|(status, body)| (*status, body["code"].clone()));
    answers.sort_by_key(|(status, _)| *status);
    let in_progress = json!("WORKERD_DATA_OPERATION_IN_PROGRESS");
    assert_eq!(answers, [(200, Value::Null), (409, in_progress)]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_of_an_app_come_back_before_the_app_is_installed() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = backup(&edger, "w").await;

    // The app goes away: the version first, for the data refuse while any
    // version of the app is installed.
    edger
        .admin_ok(edger.admin(Method::DELETE, "/workers/w?version=1.0.0"))
        .await;
    // The data wait for the recycled process to give them back: 503 is busy,
    // not a refusal.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let response = edger
            .admin(Method::DELETE, "/workers/w/data?confirm=w")
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        if status == 503 {
            assert!(Instant::now() < deadline, "the data stay busy");
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        assert_eq!(status, 200, "{}", response.text().await.unwrap());
        break;
    }
    assert!(!data_folder(&volume, "w").exists());
    edger
        .admin_ok(
            edger
                .admin(Method::POST, "/workers/rescan")
                .json(&json!({ "dryRun": false })),
        )
        .await;
    let installed = edger.admin_ok(edger.admin(Method::GET, "/workers")).await;
    assert!(
        installed["workers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|one| one["name"] != "w"),
        "{installed}"
    );

    // The restore of the copy does not need the app: the data come first.
    let (status, body) = restore(&edger, "w", &json!({ "backup": copy })).await;
    assert_eq!(status, 200, "{body}");
    assert!(data_folder(&volume, "w").join("d1").is_dir());

    // The app installed again serves the restored state, and the migration of
    // the copy does not run again on data that already have it: the note is
    // there and the table keeps its rows.
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    edger
        .admin_ok(
            edger
                .admin(Method::POST, "/workers/rescan")
                .json(&json!({ "dryRun": false })),
        )
        .await;
    assert!(missing(&edger, &["a-0"]).await.is_empty());
    let note = data_folder(&volume, "w").join(".edger-migrations");
    assert!(note.exists());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_copy_of_an_older_version_gets_the_migrations_that_it_lacks() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy_v1 = backup(&edger, "w").await;

    // The version with one more migration becomes the default: its migration
    // runs on the live data then, not at a restore.
    add(&volume, "w", "2.0.0", &stores(), &[LINES, EXTRA]);
    edger
        .admin_ok(
            edger
                .admin(Method::POST, "/workers/rescan")
                .json(&json!({ "dryRun": false })),
        )
        .await;
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/promote?version=2.0.0"))
        .await;
    assert_eq!(edger.text("/w/version").await, "2.0.0");
    edger.text("/w/put?v=b-0").await;
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT what FROM extra").await,
        json!([["migrated"]])
    );

    // The copy of the older version goes back under the newer app.
    let (status, body) = restore(&edger, "w", &json!({ "backup": copy_v1 })).await;
    assert_eq!(status, 200, "{body}");

    // The migration the copy lacks runs on it, once: the table is there with
    // its one row again.
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT what FROM extra").await,
        json!([["migrated"]])
    );
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT count(*) FROM extra").await,
        json!([[1]])
    );
    // And it did not touch what the copy brought back.
    assert!(missing(&edger, &["a-0"]).await.is_empty());
    assert!(!missing(&edger, &["b-0"]).await.is_empty());
}

/// The migration stops, and is applied again to what came back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_restore_does_not_wait_for_a_migration_in_progress() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = json!({ "backup": backup(&edger, "w").await });
    edger.text("/w/put?v=b-0").await;
    let long = "CREATE TABLE extra (n);
        WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 20000000)
        INSERT INTO extra SELECT count(*) FROM c;";
    let files = [LINES, ("migrations/0002.sql", long)];
    add(&volume, "w", "2.0.0", &stores(), &files);
    let rescan = edger.admin(Method::POST, "/workers/rescan");
    edger
        .admin_ok(rescan.json(&json!({ "dryRun": false })))
        .await;
    let promote = edger.admin(Method::POST, "/workers/w/promote?version=2.0.0");
    edger.admin_ok(promote).await;
    let since = Instant::now();
    let visit = edger.later("/w/version");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!visit.is_finished());

    let (status, body) = restore(&edger, "w", &copy).await;
    assert_eq!(status, 200, "{body}");
    let restored = since.elapsed();
    let extra = "SELECT n FROM extra";
    assert_eq!(rows(&edger, "/w/sql", extra).await, json!([[20_000_000]]));
    let migrated = since.elapsed() - restored;
    eprintln!("restored in {restored:?}, and then migrated in {migrated:?}");
    // It did not wait for the first run, which takes as long as the second.
    assert!(restored < Duration::from_millis(800) + migrated);
    has_exactly(&edger, &["a-0".to_owned()], &["b-0".to_owned()]).await;
}

/// An app that cannot start waits longer after each failure. With other data, what
/// it waited for is over.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_restore_brings_back_at_once_an_app_that_could_not_start() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = backup(&edger, "w").await;
    // The next migration cannot be applied to this row.
    edger.text("/w/put?v=a-0").await;
    let unique = "CREATE UNIQUE INDEX one ON lines (what)";
    let files = [LINES, ("migrations/0002.sql", unique)];
    add(&volume, "w", "2.0.0", &stores(), &files);
    let rescan = edger.admin(Method::POST, "/workers/rescan");
    edger
        .admin_ok(rescan.json(&json!({ "dryRun": false })))
        .await;
    let promote = edger.admin(Method::POST, "/workers/w/promote?version=2.0.0");
    edger.admin_ok(promote).await;
    // 1 s, 2 s, 4 s: the next try is 8 s away.
    let failures = || {
        let log = fs::read_to_string(volume.path("edger.log")).unwrap();
        log.matches("0002.sql").count()
    };
    let deadline = Instant::now() + PATIENCE;
    while failures() < 4 {
        assert!(Instant::now() < deadline, "{} failures", failures());
        assert_eq!(edger.get("/w/version").await.0, 503);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (status, body) = restore(&edger, "w", &json!({ "backup": copy })).await;
    assert_eq!(status, 200, "{body}");
    let since = Instant::now();
    while edger.get("/w/version").await != (200, "2.0.0".to_owned()) {
        assert!(since.elapsed() < Duration::from_secs(4), "it still waits");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(missing(&edger, &["a-0"]).await.is_empty());
}

/// The visits that arrive in the exchange wait, and none of them starts a process
/// that takes the data back in the middle.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_restore_never_loses_its_turn_to_the_visits() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    let copy = json!({ "backup": backup(&edger, "w").await });
    let ended = Arc::new(AtomicBool::new(false));
    let visitors: Vec<_> = (0..16)
        .map(|_| {
            let (ended, client) = (Arc::clone(&ended), edger.client.clone());
            let url = format!("http://127.0.0.1:{}/w/version", edger.port);
            tokio::spawn(async move {
                let mut visits = 0;
                while !ended.load(Ordering::Relaxed) {
                    let answer = client.get(&url).timeout(PATIENCE).send().await.unwrap();
                    assert_eq!(answer.status(), 200);
                    visits += 1;
                }
                visits
            })
        })
        .collect();
    let mut slowest = 0;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (status, body) = restore(&edger, "w", &copy).await;
        assert_eq!(status, 200, "{body}");
        slowest = slowest.max(body["stoppedMs"].as_u64().unwrap());
    }
    ended.store(true, Ordering::Relaxed);
    let mut visits = 0;
    for visitor in visitors {
        visits += visitor.await.unwrap();
    }
    eprintln!("{visits} visits, the app without data for at most {slowest} ms");
    assert!(visits > 100, "{visits}");
    assert!(slowest < 2_000, "{slowest}");
    assert!(missing(&edger, &["a-0"]).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_kill_at_any_moment_leaves_one_set_or_the_other() {
    const ROUNDS: u32 = 16;
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let mut edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    edger.text("/w/fill?v=40").await;
    let of_the_copy = vec!["a-0".to_owned()];
    let copy = json!({ "backup": backup(&edger, "w").await });
    let mut whole = Duration::ZERO;
    for _ in 0..2 {
        let since = Instant::now();
        assert_eq!(restore(&edger, "w", &copy).await.0, 200);
        whole = since.elapsed();
    }
    let replaced = |volume: &Volume| -> Vec<String> {
        let mut names = copies(volume, "w");
        names.retain(|name| name.starts_with("before-"));
        names
    };

    // What the app has now, and every other value that it ever had.
    let (mut has, mut had) = (of_the_copy.clone(), Vec::new());
    let (mut restored, mut last) = (0, None);
    for round in 0..ROUNDS {
        let value = format!("b{round}-0");
        edger.text(&format!("/w/put?v={value}")).await;
        has.push(value);
        let kept = replaced(&volume);
        let request = edger
            .admin(Method::POST, "/workers/w/data/restore")
            .json(&copy);
        let restoring = tokio::spawn(request.send());
        // From the first moment to a little after the end of a whole one.
        tokio::time::sleep(whole * round * 5 / 4 / (ROUNDS - 1)).await;
        edger.signal("-KILL");
        edger.child.wait().unwrap();
        let _ = restoring.await.unwrap();

        edger = Edger::start(&volume).await;
        let newest = has.last().unwrap().clone();
        if missing(&edger, &[&newest]).await.is_empty() {
            has_exactly(&edger, &has, &had).await;
        } else {
            restored += 1;
            let left = std::mem::replace(&mut has, of_the_copy.clone());
            let gone = left.iter().filter(|value| !has.contains(value));
            had.extend(gone.cloned());
            has_exactly(&edger, &has, &had).await;
            // The next leader gives a name to what left, when the kill came first.
            let mut now = replaced(&volume);
            let deadline = Instant::now() + PATIENCE;
            while now.len() == kept.len() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
                now = replaced(&volume);
            }
            now.retain(|name| !kept.contains(name));
            assert_eq!(now.len(), 1, "round {round}");
            last = Some((now.remove(0), left));
        }
    }
    eprintln!("a restore takes {whole:?}; {restored} of {ROUNDS} kills came after the exchange");
    assert!(restored > 0 && restored < ROUNDS, "{restored}");
    // And what left is whole.
    let (name, left) = last.unwrap();
    let (status, body) = restore(&edger, "w", &json!({ "backup": name })).await;
    assert_eq!(status, 200, "{body}");
    has_exactly(&edger, &left, &[]).await;
    let names = copies(&volume, "w");
    assert!(names.iter().all(|name| !name.starts_with('.')), "{names:?}");
}

/// `EDGER_WORKERD_BACKUP_EVERY`, longer than any of these tests.
fn every_hour() -> [(&'static str, String); 1] {
    [("EDGER_WORKERD_BACKUP_EVERY", "1h".to_owned())]
}

/// The name of a copy that EdgeR made by itself this long ago.
fn scheduled(age: Duration) -> String {
    let time = jiff::Timestamp::now() - jiff::SignedDuration::try_from(age).unwrap();
    time.strftime("scheduled-%Y%m%dT%H%M%S%3fZ").to_string()
}

async fn eventually_copies(volume: &Volume, key: &str, number: usize) -> Vec<String> {
    eventually("the scheduled copies", || {
        let copies = copies(volume, key);
        copies.len() == number && copies.iter().all(|name| !name.starts_with('.'))
    })
    .await;
    copies(volume, key)
}

/// (EDG-211) What a server loses comes back from the copy that left it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_are_copied_by_themselves_and_come_back_on_another_server() {
    let volume = Volume::new();
    for name in ["w", "@team/x"] {
        let folder = name.replace("@team/", "");
        add(&volume, &folder, "1.0.0", &stores(), &[LINES]);
        let manifest = volume.path("apps").join(folder + "@1.0.0/manifest.yaml");
        fs::write(manifest, format!("name: \"{name}\"\nversion: 1.0.0\n")).unwrap();
    }
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    edger.text("/@team/x/put?v=a-0").await;
    // Off by default.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(copies(&volume, "w").is_empty());
    drop(edger);

    let edger = Edger::start_with(&volume, &every_hour()).await;
    let first = eventually_copies(&volume, "w", 1).await;
    assert!(first[0].starts_with("scheduled-"), "{first:?}");
    let other = "_40team._40team_2fx";
    eventually_copies(&volume, other, 1).await;
    // The hour did not pass, and a restart does not make it pass.
    drop(edger);
    let edger = Edger::start_with(&volume, &every_hour()).await;
    let line = "edger_workerd_backup_timestamp_seconds{worker=\"w\",namespace=\"\"}";
    let copied_at: i64 = edger.metric(line).await.unwrap().trim().parse().unwrap();
    let age = jiff::Timestamp::now().as_second() - copied_at;
    assert!((0..60).contains(&age), "{age}");
    edger.text("/w/put?v=b-0").await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(copies(&volume, "w"), first);

    // It passed.
    let old = scheduled(Duration::from_secs(3601));
    let place = backups_place(&volume, "w");
    fs::rename(place.join(&first[0]), place.join(&old)).unwrap();
    let two = eventually_copies(&volume, "w", 2).await;
    assert_eq!(two[0], old);
    assert_eq!(copies(&volume, other).len(), 1);

    // Another server, with nothing but the folder of the copy.
    let elsewhere = Volume::new();
    let place = backups_place(&elsewhere, "w");
    fs::create_dir_all(&place).unwrap();
    let taken = std::process::Command::new("cp")
        .arg("-R")
        .arg(backups_place(&volume, "w").join(&two[1]))
        .arg(&place)
        .status();
    assert!(taken.unwrap().success());
    drop(edger);
    drop(volume);
    let edger = Edger::start(&elsewhere).await;
    let (status, body) = restore(&edger, "w", &json!({ "backup": two[1] })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["replaced"], Value::Null);
    add(&elsewhere, "w", "1.0.0", &stores(), &[LINES]);
    let rescan = edger.admin(Method::POST, "/workers/rescan");
    edger
        .admin_ok(rescan.json(&json!({ "dryRun": false })))
        .await;
    assert!(missing(&edger, &["a-0", "b-0"]).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_scheduled_copy_that_fails_is_seen_and_does_not_stop_the_others() {
    let volume = Volume::new();
    add(&volume, "a", "1.0.0", &stores(), &[LINES]);
    add(&volume, "b", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/a/put?v=a-0").await;
    edger.text("/b/put?v=a-0").await;
    drop(edger);
    // There is no place for the copies of the first one.
    fs::create_dir_all(volume.path("apps/.edger/workerd-backups")).unwrap();
    fs::write(backups_place(&volume, "a"), "").unwrap();

    let edger = Edger::start_with(&volume, &every_hour()).await;
    eventually_copies(&volume, "b", 1).await;
    // More than one look later, and it is tried once.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let events = "/observability/events?kind=workerd.data_backup";
    let events = edger.admin_ok(edger.admin(Method::GET, events)).await;
    let mut found: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| {
            (
                one["worker"].as_str().unwrap(),
                one["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    found.sort();
    assert_eq!(found, [("a", "failed"), ("b", "ok")], "{events}");
    let line = "edger_workerd_backup_timestamp_seconds{worker=\"a\",namespace=\"\"}";
    assert_eq!(edger.metric(line).await.unwrap().trim(), "0");
    // The app did not notice.
    edger.text("/a/put?v=b-0").await;
}

/// Two instances share the volume while one takes the place of the other.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn only_the_leader_makes_the_scheduled_copies() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let leader = Edger::start(&volume).await;
    leader.text("/w/put?v=a-0").await;
    let next = Edger::start_with(&volume, &every_hour()).await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(copies(&volume, "w").is_empty());
    drop(leader);
    eventually_copies(&volume, "w", 1).await;
    assert!(missing(&next, &["a-0"]).await.is_empty());
}
