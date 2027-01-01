//! EDG-163: the migrations of D1, the copies of the data and their deletion,
//! through the real `edger` binary and a real workerd (`EDGER_WORKERD_BIN`).
#![cfg(target_os = "linux")]

#[path = "workerd_lab/mod.rs"]
mod workerd_lab;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use workerd_lab::*;

const APP: &str = r#"
import { DurableObject } from "cloudflare:workers";
export class Room extends DurableObject {
  add(value) { this.ctx.storage.kv.put(value, 1); }
  has(value) { return this.ctx.storage.kv.get(value) === 1; }
  note(key, at) { this.ctx.storage.kv.put(key, at); }
  noted(key) { return this.ctx.storage.kv.get(key); }
  async wake(at) { await this.ctx.storage.setAlarm(at); }
  async alarm() { this.ctx.storage.kv.put("rang", 1); }
  async rang() { return [await this.ctx.storage.getAlarm(), this.ctx.storage.kv.get("rang") ?? 0]; }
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
      case "/version": return new Response("@VERSION@");
      case "/sql": {
        try {
          const db = env[url.searchParams.get("db") ?? "DB"];
          return Response.json((await db.prepare(await request.text()).raw()));
        } catch (error) { return new Response(error.message, { status: 500 }); }
      }
      case "/fill": {
        const file = new Uint8Array(1 << 20);
        for (let at = 0; at < file.length; at += 65536) crypto.getRandomValues(file.subarray(at, at + 65536));
        await env.FILES.put("fill-" + value, file);
        await env.DB.exec("CREATE TABLE IF NOT EXISTS fill (what BLOB)");
        await env.DB.prepare("INSERT INTO fill VALUES (randomblob(1000000))").run();
        return new Response("ok");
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
      case "/churn": {
        // One more change of a key, in every store.
        const { key, at, size, remove, parts } = await request.json();
        const bytes = new Uint8Array(size).fill(at % 251);
        const about = { at: String(at), size: String(size) };
        if (remove) {
          await env.FILES.delete(key);
          await env.KV.delete(key);
        } else if (parts) {
          const upload = await env.FILES.createMultipartUpload(key, { customMetadata: about });
          const first = await upload.uploadPart(1, new Uint8Array(5 << 20).fill(at % 251));
          await upload.uploadPart(2, new Uint8Array(1000));
          const second = await upload.uploadPart(2, bytes);
          await upload.complete([first, second]);
        } else {
          await env.FILES.put(key, bytes, { customMetadata: about });
        }
        if (!remove) await env.KV.put(key, bytes, { metadata: about });
        await env.DB.prepare("INSERT OR REPLACE INTO latest VALUES (?, ?)").bind(key, at).run();
        await room(key).note(key, at);
        return new Response("ok");
      }
      case "/many": {
        for (let one = 0; one < +value; one++) await env.FILES.put("many-" + one, "x".repeat(341));
        return new Response("ok");
      }
      case "/wake": {
        // Without `at`, only make the objects.
        const [from, to, at] = ["from", "to", "at"].map((name) => +url.searchParams.get(name));
        for (let one = from; one < to; one++) {
          const object = env.ROOM.getByName("sleeper" + one);
          await (at ? object.wake(at) : object.note("made", 1));
        }
        return new Response("ok");
      }
      case "/rang": {
        const all = [];
        for (let one = 0; one < +url.searchParams.get("to"); one++) all.push(env.ROOM.getByName("sleeper" + one).rang());
        return Response.json(await Promise.all(all));
      }
      case "/latest": {
        // What each store has of each key: the number of the change, `null` for
        // nothing, and -1 for a value that is not the one of that change.
        const whole = (at, size, bytes) =>
          bytes.length === size && bytes.every((byte) => byte === at % 251) ? at : -1;
        const found = {};
        for (const key of await request.json()) {
          const file = await env.FILES.get(key);
          const value = await env.KV.getWithMetadata(key, "arrayBuffer");
          const row = await env.DB.prepare("SELECT at FROM latest WHERE key = ?").bind(key).first();
          const read = async () => {
            const bytes = new Uint8Array(await file.arrayBuffer());
            const { at, size } = file.customMetadata;
            return whole(+at, +size + (file.size >= (5 << 20) ? 5 << 20 : 0), bytes);
          };
          found[key] = {
            r2: file && (await read()),
            kv: value.value && whole(+value.metadata.at, +value.metadata.size, new Uint8Array(value.value)),
            d1: row && row.at,
            room: (await room(key).noted(key)) ?? null,
          };
        }
        return Response.json(found);
      }
      case "/missing": {
        const missing = [];
        for (const value of await request.json()) {
          const rows = await env.DB.prepare("SELECT count(*) AS n FROM lines WHERE what = ?").bind(value).all();
          const found = [
            rows.results[0].n === 1,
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

fn add(volume: &Volume, name: &str, version: &str, config: &Value, files: &[(&str, &str)]) {
    // A rescan reads it.
    fs::create_dir_all(volume.path("overlay")).unwrap();
    let folder = name.replace('/', "+");
    let dir = volume.path("apps").join(format!("{folder}@{version}"));
    write_app(&dir, &format!("{name:?}"), version, "", config);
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

async fn promote(edger: &Edger, version: &str) {
    let path = format!("/workers/w/promote?version={version}");
    edger.admin_ok(edger.admin(Method::POST, &path)).await;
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

fn data_folder(volume: &Volume, key: &str) -> PathBuf {
    volume.path("apps/.edger/workerd-data").join(key)
}

fn log(volume: &Volume) -> String {
    fs::read_to_string(volume.path("edger.log")).unwrap()
}

/// The first line with `part`. The log is written by a thread of its own, so an
/// answer can arrive before the line about it.
async fn logged_line(volume: &Volume, part: &str) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        // The last line may still be on its way.
        let text = log(volume);
        let mut lines = text
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'));
        if let Some(line) = lines.find(|line| line.contains(part)) {
            return line.to_owned();
        }
        assert!(Instant::now() < deadline, "no line with {part:?}: {text}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn failures(volume: &Volume) -> usize {
    log(volume)
        .matches("a migration of a database of the app failed")
        .count()
}

/// The workerd processes of `edger` that run in the folder of an app.
fn owners(volume: &Volume, edger: &Edger, key: &str) -> Vec<u32> {
    let folder = data_folder(volume, key);
    let mut pids = edger.workerds();
    pids.retain(|pid| fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == folder));
    pids
}

fn kill(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    // It may have ended by itself.
    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
}

fn databases(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|kind| kind == "sqlite") {
                found.push(path);
            }
        }
    }
    found
}

fn open(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn each_migration_runs_once_whatever_happens_to_the_app() {
    let volume = Volume::new();
    let mut config = database(Some("migrations/main"));
    config["d1_databases"].as_array_mut().unwrap().push(json!({
        "binding": "OTHER", "database_id": "two",
        "migrations_dir": "migrations/other", "migrations_table": "my \"table\"",
    }));
    // Each one says that it ran: a second time would show.
    let trigger = "CREATE TRIGGER seen AFTER INSERT ON a BEGIN INSERT INTO ran VALUES ('a;b'); DELETE FROM a WHERE 0; END;";
    let second =
        format!("\u{feff}CREATE TABLE a (x);\n{trigger}\nINSERT INTO a VALUES (1); /* no end");
    // More than one text of SQLite, which has to be cut between two statements.
    let line = "INSERT INTO long VALUES ('one; two');\n";
    let long = format!(
        "CREATE TABLE long (x);\n{trigger2}{}",
        line.repeat(6000),
        trigger2 = "CREATE TRIGGER t2 AFTER DELETE ON long BEGIN DELETE FROM a; END;\n"
    );
    let files = [
        (
            "migrations/main/0001_first.sql",
            "CREATE TABLE ran (name TEXT); INSERT INTO ran VALUES ('1');",
        ),
        ("migrations/main/0002_second.sql", second.as_str()),
        ("migrations/main/0003_third.sql", long.as_str()),
        ("migrations/main/0004_nothing.sql", "-- later"),
        ("migrations/main/0005_empty.sql", ""),
        ("migrations/main/readme.md", "not SQL"),
        (
            "migrations/other/0001_first.sql",
            "CREATE TABLE ran (name TEXT); INSERT INTO ran VALUES ('other') -- end",
        ),
    ];
    let more = [
        files.as_slice(),
        &[(
            "migrations/main/0006_more.sql",
            "INSERT INTO ran VALUES ('6')",
        )],
    ]
    .concat();
    add(&volume, "w", "1.0.0", &config, &files);
    add(&volume, "w", "2.0.0", &config, &more);
    let mut edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;

    let names = |last: usize| {
        let names = [
            "0001_first",
            "0002_second",
            "0003_third",
            "0004_nothing",
            "0005_empty",
            "0006_more",
        ];
        let row = |at: usize| json!([at + 1, format!("{}.sql", names[at])]);
        Value::from((0..last).map(row).collect::<Vec<_>>())
    };
    let check = async |edger: &Edger, last: usize, what: &str| {
        let control = "SELECT id, name FROM d1_migrations WHERE applied_at IS NOT NULL ORDER BY id";
        assert_eq!(rows(edger, "/w/sql", control).await, names(last), "{what}");
        let mut ran = vec![json!(["1"]), json!(["a;b"])];
        ran.extend((last == 6).then(|| json!(["6"])));
        assert_eq!(
            rows(edger, "/w/sql", "SELECT name FROM ran ORDER BY rowid").await,
            json!(ran),
            "{what}"
        );
        assert_eq!(
            rows(edger, "/w/sql", "SELECT count(*) FROM long").await,
            json!([[6000]]),
            "{what}"
        );
        let other = "/w/sql?db=OTHER";
        assert_eq!(
            rows(edger, other, "SELECT id, name FROM \"my \"\"table\"\"\"").await,
            json!([[1, "0001_first.sql"]]),
            "{what}"
        );
        assert_eq!(
            rows(edger, other, "SELECT name FROM ran").await,
            json!([["other"]]),
            "{what}"
        );
    };
    // The first visit of all already sees the tables.
    let (status, first) = sql(&edger, "/w/sql", "SELECT count(*) FROM ran").await;
    assert_eq!((status, first), (200, json!([[2]])));
    check(&edger, 5, "the first start").await;
    // Not the default one: nothing of it runs.
    assert_eq!(edger.get("/w@2.0.0/version").await.0, 409);
    check(&edger, 5, "a visit to the other version").await;
    promote(&edger, "2.0.0").await;
    check(&edger, 6, "a promote").await;
    promote(&edger, "1.0.0").await;
    check(&edger, 6, "a rollback").await;
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0"))
        .await;
    check(&edger, 6, "a recycle").await;
    kill(owners(&volume, &edger, "w")[0]);
    // A process that is ending may still take a connection, and that visit is lost.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (status, body) = edger.get("/w/version").await;
        if status == 200 {
            break;
        }
        let lost = status == 503 || body.contains("WORKERD_IO");
        assert!(lost && Instant::now() < deadline, "{status}: {body}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    check(&edger, 6, "a kill of workerd").await;
    edger.signal("-KILL");
    edger.child.wait().unwrap();
    edger = Edger::start(&volume).await;
    check(&edger, 6, "a kill of EdgeR").await;
    // Without the note, the databases say what they have.
    let note = data_folder(&volume, "w").join(".edger-migrations");
    let mode = fs::metadata(&note).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    fs::remove_file(&note).unwrap();
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/recycle?version=1.0.0"))
        .await;
    check(&edger, 6, "a note that is gone").await;
    let next = Edger::start(&volume).await;
    edger.signal("-TERM");
    check(&next, 6, "a new leader").await;
    edger.child.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_migration_that_fails_undoes_itself_and_the_app_waits_for_a_repair() {
    let volume = Volume::new();
    let config = database(Some("migrations"));
    let bad = "CREATE TABLE half (x); INSERT INTO half VALUES (1); INSERT INTO secret_table VALUES ('secret-value');";
    let first = ("migrations/0001.sql", "CREATE TABLE one (x)");
    let third = ("migrations/0003.sql", "CREATE TABLE three (x)");
    add(&volume, "w", "1.0.0", &config, &[first]);
    add(
        &volume,
        "w",
        "2.0.0",
        &config,
        &[first, ("migrations/0002.sql", bad), third],
    );
    let edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;
    assert_eq!(edger.text("/w/version").await, "1.0.0");
    promote(&edger, "2.0.0").await;

    let until = Instant::now() + Duration::from_secs(4);
    let mut visits = 0;
    while Instant::now() < until {
        let (status, body) = edger.get("/w/version").await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("WORKERD_MIGRATION_FAILED"), "{body}");
        for private in ["0002.sql", "secret", "no such table"] {
            assert!(!body.contains(private), "{body}");
        }
        visits += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let failed = failures(&volume);
    assert!(
        visits > 60 && (2..=3).contains(&failed),
        "{failed} in {visits} visits"
    );
    let text = log(&volume);
    let line = text
        .lines()
        .find(|line| line.contains("a migration of a database"))
        .unwrap();
    for part in [
        "0002.sql",
        "no such table: secret_table",
        "applied=0",
        "WARN",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
    // The next one waits for its time, and nothing of the file is there.
    eventually("end", || owners(&volume, &edger, "w").is_empty()).await;
    let tables = |volume: &Volume| {
        let all = databases(&data_folder(volume, "w").join("d1"));
        let path = all
            .iter()
            .find(|path| !path.ends_with("metadata.sqlite"))
            .unwrap();
        let database = open(path);
        let mut query = database
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite%' ORDER BY name")
            .unwrap();
        let names = query.query_map([], |row| row.get::<_, String>(0)).unwrap();
        names.map(Result::unwrap).collect::<Vec<_>>()
    };
    assert_eq!(tables(&volume), ["d1_migrations", "one"]);

    promote(&edger, "1.0.0").await;
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT count(*) FROM one").await,
        json!([[0]])
    );
    promote(&edger, "2.0.0").await;
    let fixed = [("migrations/0002.sql", "CREATE TABLE two (x)".to_owned())];
    edger
        .admin_ok(edger.zipped("/workers/w/files?version=2.0.0", &fixed))
        .await;
    // At once: the wait is over.
    let (status, names) = sql(
        &edger,
        "/w/sql",
        "SELECT name FROM d1_migrations ORDER BY id",
    )
    .await;
    assert_eq!(
        (status, names),
        (200, json!([["0001.sql"], ["0002.sql"], ["0003.sql"]]))
    );

    let events = edger.admin(Method::GET, "/observability/events?limit=500");
    let events = edger.admin_ok(events).await.to_string();
    assert!(events.contains("workerd.migrations"), "{events}");
    for private in ["secret_table", "0002.sql", "CREATE TABLE"] {
        let of_the_event = events.split("workerd.migrations").skip(1);
        assert!(of_the_event.into_iter().all(|text| !text
            .split('}')
            .next()
            .unwrap()
            .contains(private)));
    }
}

/// The file goes well and the line about it does not: it is undone too.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_migration_and_the_line_about_it_are_one_step() {
    let volume = Volume::new();
    let config = database(Some("migrations"));
    let alone = "CREATE TABLE alone (x); DROP TABLE d1_migrations;";
    add(
        &volume,
        "w",
        "1.0.0",
        &config,
        &[("migrations/0001.sql", alone)],
    );
    let edger = Edger::start(&volume).await;
    let (status, body) = edger.get("/w/version").await;
    assert_eq!(status, 503, "{body}");
    add(&volume, "w", "2.0.0", &database(None), &[]);
    let rescan = edger
        .admin(Method::POST, "/workers/rescan")
        .json(&json!({ "dryRun": false }));
    edger.admin_ok(rescan).await;
    promote(&edger, "2.0.0").await;
    let names = "SELECT name FROM sqlite_schema WHERE name IN ('alone', 'd1_migrations')";
    assert_eq!(
        rows(&edger, "/w/sql", names).await,
        json!([["d1_migrations"]])
    );
}

/// About `rows` steps of SQLite, which writes at the end of each part.
fn long_migration(rows: u64) -> String {
    let count = |n: u64| {
        format!("WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {n}) ")
    };
    format!(
        "CREATE TABLE big (n); INSERT INTO big {}SELECT n FROM c; CREATE TABLE after (n); INSERT INTO after {}SELECT count(*) FROM c;",
        count(rows / 2), count(rows / 2)
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_kill_in_the_middle_never_leaves_a_half() {
    const APPS: usize = 50;
    let volume = Volume::new();
    let config = database(Some("migrations"));
    let sql_text = long_migration(400_000);
    let names: Vec<_> = (0..APPS).map(|at| format!("m{at}")).collect();
    for name in &names {
        add(
            &volume,
            name,
            "1.0.0",
            &config,
            &[("migrations/0001.sql", &sql_text)],
        );
    }
    let mut edger = Edger::start(&volume).await;
    // How long one takes, start included.
    add(
        &volume,
        "sample",
        "1.0.0",
        &config,
        &[("migrations/0001.sql", &sql_text)],
    );
    edger
        .admin_ok(
            edger
                .admin(Method::POST, "/workers/rescan")
                .json(&json!({ "dryRun": false })),
        )
        .await;
    let since = Instant::now();
    edger.text("/sample/version").await;
    let whole = since.elapsed();
    let mut undone = 0;
    for (at, name) in names.iter().enumerate() {
        let visit = edger.request(Method::GET, &format!("/{name}/version"));
        let visit = tokio::spawn(visit.send());
        eventually("migration", || !owners(&volume, &edger, name).is_empty()).await;
        tokio::time::sleep(whole.mul_f64(0.8 * at as f64 / APPS as f64)).await;
        // Every fifth time the whole EdgeR goes.
        if at % 5 == 4 {
            edger.signal("-KILL");
            edger.child.wait().unwrap();
            let folder = data_folder(&volume, name);
            eventually("end of workerd", || {
                Command::new("flock")
                    .args(["-n", folder.join(".edger-lock").to_str().unwrap(), "true"])
                    .status()
                    .unwrap()
                    .success()
            })
            .await;
        } else {
            owners(&volume, &edger, name).into_iter().for_each(kill);
        }
        let _ = visit.await.unwrap();
        let root = data_folder(&volume, name).join("d1");
        let all = if root.is_dir() {
            databases(&root)
        } else {
            Vec::new()
        };
        if let Some(path) = all.iter().find(|path| !path.ends_with("metadata.sqlite")) {
            let database = open(path);
            let count = |query: &str| database.query_row(query, [], |row| row.get::<_, i64>(0));
            let exists = "SELECT count(*) FROM sqlite_schema WHERE name IN ('big', 'after')";
            let tables = count(exists).unwrap();
            let noted = count("SELECT count(*) FROM d1_migrations").unwrap_or(0);
            assert_eq!(tables, 2 * noted, "{name}");
            if noted == 1 {
                assert_eq!(count("SELECT count(*) FROM big").unwrap(), 200_000);
                assert_eq!(count("SELECT n FROM after").unwrap(), 200_000);
            }
            undone += usize::from(noted == 0);
        } else {
            undone += 1;
        }
        if at % 5 == 4 {
            edger = Edger::start(&volume).await;
        }
    }
    eprintln!("a migration of {whole:?}, killed {APPS} times: {undone} were undone");
    // How many depends on the disk. None would say that every kill came too late.
    assert!(undone > 0);
    // All of them end well, one time each.
    for name in &names {
        let path = format!("/{name}/sql");
        let query = "SELECT (SELECT count(*) FROM big), (SELECT n FROM after), (SELECT count(*) FROM d1_migrations)";
        assert_eq!(
            rows(&edger, &path, query).await,
            json!([[200_000, 200_000, 1]]),
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_long_migration_outlives_the_visits_and_not_the_version() {
    let volume = Volume::new();
    let config = database(Some("migrations"));
    let long = |rows| [("migrations/0001.sql", long_migration(rows))];
    let steps = 60_000_000;
    let files = long(steps);
    let files: Vec<_> = files
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect();
    add(&volume, "w", "1.0.0", &database(None), &[]);
    add(&volume, "w", "2.0.0", &config, &files);
    // Its visits may take 1 s, and its CPU too.
    fs::write(
        volume.path("apps/w@2.0.0/manifest.yaml"),
        "name: w\nversion: 2.0.0\ntimeout: 1s\ncpuHardMs: 1000\n",
    )
    .unwrap();
    add(&volume, "plain", "1.0.0", &wrangler(), &[]);
    let mut edger = Edger::start(&volume).await;
    promote(&edger, "2.0.0").await;
    let neighbor = Neighbor::watch(&edger, "/plain/version");
    let since = Instant::now();
    let refused = edger.open("/w/version").await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "5");
    assert!(refused.text().await.unwrap().contains("WORKERD_DATA_BUSY"));
    assert!(
        since.elapsed() < Duration::from_secs(3),
        "{:?}",
        since.elapsed()
    );
    let runs = owners(&volume, &edger, "w");
    assert_eq!(runs.len(), 1);

    // The version that does not need it serves at once, and it is undone.
    promote(&edger, "1.0.0").await;
    let since = Instant::now();
    let tables = "SELECT count(*) FROM sqlite_schema WHERE name = 'big'";
    assert_eq!(rows(&edger, "/w/sql", tables).await, json!([[0]]));
    assert!(
        since.elapsed() < Duration::from_secs(3),
        "{:?}",
        since.elapsed()
    );
    assert!(!is_running(runs[0]));
    assert_eq!(failures(&volume), 0);

    // The end of EdgeR does not wait for it.
    promote(&edger, "2.0.0").await;
    assert_eq!(edger.get("/w/version").await.0, 503);
    neighbor.never_noticed().await;
    let since = Instant::now();
    edger.signal("-TERM");
    edger.child.wait().unwrap();
    assert!(
        since.elapsed() < Duration::from_secs(5),
        "{:?}",
        since.elapsed()
    );

    // Left alone it ends, long after the `timeout` of the app.
    let edger = Edger::start(&volume).await;
    let since = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(120);
    while edger.get("/w/version").await.0 != 200 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("the long migration took {:?}", since.elapsed());
    assert!(since.elapsed() > Duration::from_secs(4));
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT n FROM after").await,
        json!([[steps / 2]])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_migration_takes_what_d1_takes_one_statement_at_a_time() {
    let volume = Volume::new();
    let config = database(Some("migrations"));
    let line = "INSERT INTO a VALUES (1);\n";
    let rows = "INSERT INTO a VALUES (2) RETURNING x;\nSELECT x FROM a LIMIT 2;\n";
    let table = "CREATE TABLE a (x);\n";
    let trigger = "CREATE TRIGGER t AFTER INSERT ON a WHEN new.x = 2 BEGIN UPDATE a SET x = 3 WHERE x = 2; END;\n";
    let small = format!("{table}{trigger}{rows}{line}{line};; -- the end");
    // The same line until the file has more than 100 KB, and 10 MB of them.
    let equal = format!("{table}{}{rows}{line}", line.repeat(20_000));
    let large = format!("{table}{}{rows}{line}", line.repeat(395_000));
    let wrong = format!("{table}{rows}INSERT INTO nothing VALUES (1);\n{line}");
    let apps = [
        ("small", small, 3),
        ("equal", equal, 20_002),
        ("large", large, 395_002),
    ];
    for (name, sql, _) in &apps {
        add(
            &volume,
            name,
            "1.0.0",
            &config,
            &[("migrations/0001.sql", sql)],
        );
    }
    add(
        &volume,
        "wrong",
        "1.0.0",
        &config,
        &[("migrations/0001.sql", &wrong)],
    );
    let edger = Edger::start(&volume).await;
    for (name, _, count) in &apps {
        let query = "SELECT (SELECT count(*) FROM a), (SELECT count(*) FROM d1_migrations)";
        let found = rows_of(&edger, name, query).await;
        assert_eq!(found, json!([[count, 1]]), "{name}");
    }
    let query = "SELECT x FROM a ORDER BY rowid";
    assert_eq!(
        rows_of(&edger, "small", query).await,
        json!([[3], [1], [1]])
    );
    // All of the file or nothing, and its line with it.
    assert_eq!(edger.get("/wrong/version").await.0, 503);
    let databases = databases(&data_folder(&volume, "wrong").join("d1"));
    let database = databases
        .iter()
        .find(|path| !path.ends_with("metadata.sqlite"));
    let database = open(database.unwrap());
    let count = |query: &str| database.query_row(query, [], |row| row.get::<_, i64>(0));
    assert_eq!(count("SELECT count(*) FROM d1_migrations"), Ok(0));
    let table = "SELECT count(*) FROM sqlite_schema WHERE name = 'a'";
    assert_eq!(count(table), Ok(0));
}

async fn rows_of(edger: &Edger, name: &str, query: &str) -> Value {
    rows(edger, &format!("/{name}/sql"), query).await
}

/// The visit has 5 s for the migration, and not for the version before to end.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_slow_visit_of_the_version_before_is_not_time_of_the_migration() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &database(None), &[]);
    add(
        &volume,
        "w",
        "2.0.0",
        &database(Some("migrations")),
        &[LINES],
    );
    let edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;
    edger.text("/w/version").await;
    let slow = edger.later("/w/slow?v=7000");
    let since = Instant::now();
    tokio::time::sleep(Duration::from_millis(500)).await;
    promote(&edger, "2.0.0").await;
    let (status, body) = edger.get("/w/version").await;
    assert_eq!((status, body.as_str()), (200, "2.0.0"));
    // It did wait for the other one.
    assert!(
        since.elapsed() > Duration::from_secs(6),
        "{:?}",
        since.elapsed()
    );
    assert_eq!(slow.await.unwrap().0, 200);
}

/// Eight visitors that write in every store.
struct Writers {
    stop: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<Vec<(String, Instant, Duration)>>>,
}

impl Writers {
    fn start(edger: &Edger) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let write = |writer: usize| {
            let (stop, client, port) = (Arc::clone(&stop), edger.client.clone(), edger.port);
            tokio::spawn(async move {
                let mut confirmed = Vec::new();
                for at in 0.. {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let value = format!("{writer}-{at}");
                    let url = format!("http://127.0.0.1:{port}/w/put?v={value}");
                    let since = Instant::now();
                    let response = client.get(url).send().await.unwrap();
                    let status = response.status();
                    assert_eq!(status, 200, "{}", response.text().await.unwrap());
                    confirmed.push((value, Instant::now(), since.elapsed()));
                    // A fast disk would have more new data at each copy than a
                    // build without optimization can check meanwhile.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                confirmed
            })
        };
        let tasks = (0..8).map(write).collect();
        Self { stop, tasks }
    }

    async fn stop(self) -> Vec<(String, Instant, Duration)> {
        self.stop.store(true, Ordering::SeqCst);
        let mut all = Vec::new();
        for task in self.tasks {
            all.extend(task.await.unwrap());
        }
        all
    }
}

fn copies(volume: &Volume, key: &str) -> Vec<PathBuf> {
    let folder = volume.path("apps/.edger/workerd-backups").join(key);
    let mut found: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect();
    found.sort();
    found
}

/// Complete by itself: sound databases, and a file for each thing in an index.
fn sound(copy: &Path) -> usize {
    for path in databases(copy) {
        let state: String = open(&path)
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(state, "ok", "{}", path.display());
    }
    let mut files = 0;
    for path in databases(&copy.join("kv/KVNamespace")) {
        if path.ends_with("metadata.sqlite") {
            continue;
        }
        let index = open(&path);
        let mut query = index
            .prepare("SELECT blob FROM entries WHERE blob IS NOT NULL")
            .unwrap();
        for blob in query.query_map([], |row| row.get::<_, String>(0)).unwrap() {
            let blob = copy.join("kv/blobs").join(blob.unwrap());
            assert!(blob.is_file(), "{}", blob.display());
            files += 1;
        }
    }
    for object in fs::read_dir(copy.join("r2/objects")).unwrap() {
        let object = fs::read(object.unwrap().path()).unwrap();
        let object: Value = serde_json::from_slice(&object).unwrap();
        for blob in object["blobs"].as_array().unwrap() {
            let path = copy.join("r2/blobs").join(blob[0].as_str().unwrap());
            let size = fs::metadata(&path).map(|found| found.len());
            assert_eq!(size.ok(), blob[1].as_u64(), "{}", path.display());
            files += 1;
        }
    }
    files
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_copy_made_with_the_app_writing_is_complete_and_can_be_restored() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let mut edger = Edger::start(&volume).await;
    edger.text("/w/put?v=first-0").await;
    // Of a copy that was interrupted.
    fs::create_dir_all(volume.path("apps/.edger/workerd-backups/w/.new-old/copy")).unwrap();
    let writers = Writers::start(&edger);
    let mut begun = BTreeMap::new();
    for round in 0..6 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let since = Instant::now();
        let request = edger.admin(Method::POST, "/workers/w/data/backup");
        let request = request.timeout(Duration::from_secs(120));
        let response = request.send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, 200, "round {round}: {body}");
        let copy = &body["backup"];
        assert!(copy["bytes"].as_u64().unwrap() > 100_000, "{body}");
        assert!(copy["durationMs"].is_u64(), "{body}");
        assert!(!body.to_string().contains('/'), "{body}");
        begun.insert(copy["name"].as_str().unwrap().to_owned(), since);
    }
    let written = writers.stop().await;
    let slowest = written.iter().map(|(_, _, took)| *took).max().unwrap();
    eprintln!("{} writes, the slowest one in {slowest:?}", written.len());
    assert!(written.len() > 100, "{}", written.len());

    let kept = copies(&volume, "w");
    let names: Vec<_> = kept
        .iter()
        .map(|path| path.file_name().unwrap().to_str().unwrap())
        .collect();
    let last: Vec<_> = begun.keys().skip(3).map(String::as_str).collect();
    assert_eq!(names, last);
    for copy in &kept {
        assert_eq!(
            fs::metadata(copy).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let database = &databases(copy)[0];
        assert_eq!(
            fs::metadata(database).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(sound(copy) > 20);
    }
    // As the guide says: with EdgeR stopped, the copy takes the place of the data.
    edger.signal("-TERM");
    edger.child.wait().unwrap();
    let data = data_folder(&volume, "w");
    for copy in &kept {
        let done = Command::new("sh")
            .args([
                "-eu",
                "-c",
                "rm -rf -- \"$1\"; cp -a -- \"$2\" \"$1\"",
                "sh",
            ])
            .args([&data, copy])
            .status()
            .unwrap();
        assert!(done.success());
        let restored = Edger::start(&volume).await;
        let since = begun[copy.file_name().unwrap().to_str().unwrap()];
        let mut before: Vec<_> = written
            .iter()
            .filter(|(_, at, _)| *at < since)
            .map(|(value, _, _)| value.as_str())
            .collect();
        before.push("first-0");
        assert!(before.len() > 20, "{}", before.len());
        for some in before.chunks(100) {
            let request = restored.request(Method::POST, "/w/missing").json(some);
            let missing: Value = request.send().await.unwrap().json().await.unwrap();
            assert_eq!(missing, json!([]));
        }
    }
}

/// One change of a key: its number, whether it deletes, when it was asked for
/// and when it was confirmed.
struct Change {
    at: u64,
    remove: bool,
    asked: Instant,
    confirmed: Instant,
}

/// `EDGER_COPIES=200` for a long run, with `TMPDIR` in the file system to try.
/// One that gives the number of a deleted file to the next one (ext4) shows more.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn each_copy_in_a_row_has_what_was_confirmed_before_it() {
    const WRITERS: u64 = 6;
    const KEYS: u64 = 8;
    let wanted = std::env::var("EDGER_COPIES").map_or(8, |count| count.parse::<usize>().unwrap());
    let sizes = [1, 0, 341, 60_005, 65_536, 65_537, 300_000, 5_000_000];
    let latest = (
        "migrations/0001.sql",
        "CREATE TABLE latest (key TEXT PRIMARY KEY, at INTEGER)",
    );
    let (volume, other) = (Volume::new(), Volume::new());
    for volume in [&volume, &other] {
        add(volume, "w", "1.0.0", &stores(), &[latest]);
    }
    let edger = Edger::start(&volume).await;
    // Nobody changes these: with them, a walk of the files takes long enough for
    // the app to change others meanwhile.
    edger.text("/w/many?v=1500").await;
    let stop = Arc::new(AtomicBool::new(false));
    let changes = Arc::new(std::sync::Mutex::new(BTreeMap::<String, Vec<Change>>::new()));
    let write = |writer: u64| {
        let (stop, changes) = (Arc::clone(&stop), Arc::clone(&changes));
        let (client, port) = (edger.client.clone(), edger.port);
        tokio::spawn(async move {
            for at in 1.. {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                // The same in every run, and not the same for two writers.
                let some = ((at * 7 + writer) * 2_654_435_761) >> 7;
                let key = format!("{writer}-{}", some % KEYS);
                let size = sizes[(some / KEYS) as usize % sizes.len()];
                let (remove, parts) = (some % 5 == 4, some.is_multiple_of(23));
                let asked = Instant::now();
                let change = json!({
                    "key": key, "at": at, "size": size, "remove": remove, "parts": parts,
                });
                let mut noted = Change {
                    at,
                    remove,
                    asked,
                    confirmed: asked + Duration::from_secs(86_400),
                };
                changes
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_default()
                    .push(noted);
                let url = format!("http://127.0.0.1:{port}/w/churn");
                let response = client.post(url).json(&change).send().await.unwrap();
                let status = response.status();
                assert_eq!(status, 200, "{change}: {}", response.text().await.unwrap());
                noted = changes
                    .lock()
                    .unwrap()
                    .get_mut(&key)
                    .unwrap()
                    .pop()
                    .unwrap();
                noted.confirmed = Instant::now();
                changes.lock().unwrap().get_mut(&key).unwrap().push(noted);
            }
        })
    };
    let writers: Vec<_> = (0..WRITERS).map(write).collect();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let data = data_folder(&other, "w");
    let started = Instant::now();
    let mut files = 0;
    for copy in 0..wanted {
        let since = Instant::now();
        let request = edger.admin(Method::POST, "/workers/w/data/backup");
        let body = edger.admin_ok(request).await;
        let until = Instant::now();
        let name = body["backup"]["name"].as_str().unwrap();
        let made = volume.path("apps/.edger/workerd-backups/w").join(name);
        files += sound(&made);
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(data.parent().unwrap()).unwrap();
        let done = Command::new("cp").arg("-a").args([&made, &data]).status();
        assert!(done.unwrap().success());
        let mut restored = Edger::start(&other).await;
        let keys: Vec<_> = changes.lock().unwrap().keys().cloned().collect();
        let request = restored.request(Method::POST, "/w/latest").json(&keys);
        let found = restored.admin_ok(request).await;
        restored.signal("-TERM");
        restored.child.wait().unwrap();
        if copy % 20 == 19 {
            eprintln!("{} copies in {:?}", copy + 1, started.elapsed());
        }
        for (key, changes) in changes.lock().unwrap().iter() {
            // The last one before the copy, or one that ran during it.
            let before = changes.iter().rposition(|change| change.confirmed < since);
            let may: Vec<_> = changes[before.unwrap_or(0)..]
                .iter()
                .filter(|change| change.asked < until)
                .collect();
            for store in ["r2", "kv", "d1", "room"] {
                let has = &found[key][store];
                let object = ["r2", "kv"].contains(&store);
                let possible = may.iter().any(|change| {
                    if object && change.remove {
                        has.is_null()
                    } else {
                        *has == json!(change.at)
                    }
                });
                let first = before.is_none() && has.is_null();
                assert!(
                    possible || first,
                    "copy {copy}, {key} in {store}: {has}, and not one of {:?}",
                    may.iter().map(|change| change.at).collect::<Vec<_>>()
                );
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    for writer in writers {
        writer.await.unwrap();
    }
    let changes = changes.lock().unwrap();
    let count: usize = changes.values().map(Vec::len).sum();
    eprintln!("{wanted} copies, {count} changes, {files} files of an index");
    assert!(count > wanted && files > wanted, "{count}, {files}");
}

/// Each object is copied after the list of the alarms of its class.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_alarm_set_during_a_copy_rings_after_it_is_restored() {
    const OBJECTS: usize = 400;
    let (volume, other) = (Volume::new(), Volume::new());
    for volume in [&volume, &other] {
        add(volume, "w", "1.0.0", &stores(), &[LINES]);
    }
    let edger = Edger::start(&volume).await;
    // In parts: on a slow disk all of them take longer than one visit may.
    for from in (0..OBJECTS).step_by(50) {
        edger
            .text(&format!("/w/wake?from={from}&to={}", from + 50))
            .await;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let at = now.unwrap().as_millis() + 20_000;
    let copy = tokio::spawn(edger.admin(Method::POST, "/workers/w/data/backup").send());
    // The lists of alarms are of an instant that passed: the copy has begun.
    let has_begun = || {
        copies(&volume, "w").iter().any(|copy| {
            fs::read_dir(copy.join("copy")).is_ok_and(|mut entries| entries.next().is_some())
        })
    };
    while !has_begun() {
        assert!(!copy.is_finished());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Eight visits, each with its part of the objects.
    let part = OBJECTS / 8;
    let visits: Vec<_> = (0..8)
        .map(|visit| {
            let (from, to) = (visit * part, (visit + 1) * part);
            let visit = edger.request(Method::GET, &format!("/w/wake?from={from}&to={to}&at={at}"));
            // Each alarm waits for the disk, which the copy uses too.
            tokio::spawn(visit.timeout(Duration::from_secs(60)).send())
        })
        .collect();
    let copy = copy.await.unwrap().unwrap();
    assert_eq!(copy.status(), 200);
    let copy: Value = copy.json().await.unwrap();
    for visit in visits {
        assert_eq!(visit.await.unwrap().unwrap().status(), 200);
    }
    let name = copy["backup"]["name"].as_str().unwrap();
    let made = volume.path("apps/.edger/workerd-backups/w").join(name);
    let data = data_folder(&other, "w");
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    let done = Command::new("cp").arg("-a").args([&made, &data]).status();
    assert!(done.unwrap().success());
    drop(edger);
    // How many have an alarm says what the copy caught.
    let set = databases(
        &data.join(
            fs::read_dir(&data)
                .unwrap()
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().starts_with("app-"))
                .unwrap()
                .file_name(),
        ),
    );
    let set = set
        .iter()
        .filter(|path| !path.ends_with("metadata.sqlite"))
        .filter(|path| {
            let time = "SELECT count(*) FROM _cf_METADATA WHERE key = 1 AND value IS NOT NULL";
            open(path)
                .query_row(time, [], |row| row.get::<_, i64>(0))
                .unwrap_or(0)
                == 1
        });
    let set = set.count();
    eprintln!("{set} of {OBJECTS} objects had an alarm in the copy");
    assert!(set > 0);

    // workerd also looks at the alarm of an object that a visit opens, so nobody
    // visits them before their time.
    let restored = Edger::start(&other).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let left = (at + 4_000).saturating_sub(now.unwrap().as_millis());
    tokio::time::sleep(Duration::from_millis(left.try_into().unwrap())).await;
    let all = restored.text(&format!("/w/rang?to={OBJECTS}")).await;
    let all: Vec<(Option<u64>, u64)> = serde_json::from_str(&all).unwrap();
    let rang = all.iter().filter(|(_, rang)| *rang == 1).count();
    let waiting = all.iter().filter(|(alarm, _)| alarm.is_some()).count();
    assert_eq!((rang, waiting), (set, 0));
}

/// `EDGER_COPY_MB=1024` measures a large one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_app_goes_on_during_a_large_copy() {
    let megabytes = std::env::var("EDGER_COPY_MB").map_or(64, |mb| mb.parse::<u64>().unwrap());
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    for at in 0..megabytes / 2 {
        edger.text(&format!("/w/fill?v={at}")).await;
    }
    let writers = Writers::start(&edger);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let since = Instant::now();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!(
        "http://127.0.0.1:{}/api/admin/workers/w/data/backup",
        edger.port
    );
    let copy = client.post(url).bearer_auth(ROOT_KEY).send().await.unwrap();
    let (status, copy) = (copy.status(), copy.text().await.unwrap());
    let ended = Instant::now();
    assert_eq!(status, 200, "{copy}");
    let written = writers.stop().await;
    let slowest = |during: bool| {
        let of = written
            .iter()
            .filter(|(_, at, _)| (since < *at && *at < ended) == during);
        let mut took: Vec<_> = of.map(|(_, _, took)| *took).collect();
        took.sort();
        (
            took.len(),
            took.get(took.len() / 2).copied(),
            took.last().copied(),
        )
    };
    let events = edger
        .admin_ok(edger.admin(Method::GET, "/observability/events?limit=500"))
        .await;
    let stopped = events.to_string();
    let stopped = stopped
        .split("app stopped for ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_owned();
    eprintln!(
        "{copy} in {:?}, app stopped for {stopped} ms",
        ended - since
    );
    eprintln!(
        "writes (how many, median, slowest) during: {:?}; before: {:?}",
        slowest(true),
        slowest(false)
    );
    assert!(slowest(true).2.unwrap() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_of_an_app_are_shown_to_root_only() {
    let volume = Volume::new();
    add(&volume, "@a/w", "1.0.0", &stores(), &[LINES]);
    let mut other = wrangler();
    other["queues"] = json!({ "producers": [{ "binding": "JOBS", "queue": "jobs" }] });
    add(&volume, "@a/w", "0.9.0", &other, &[]);
    add(&volume, "plain", "1.0.0", &wrangler(), &[]);
    let edger = Edger::start(&volume).await;
    let show = async |app: &str, key: &str| {
        let path = format!("/api/admin/workers/{app}/data");
        let request = edger.request(Method::GET, &path).bearer_auth(key);
        let response = request.send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store", "{app}");
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let app = "%40a%2Fw";
    let (status, body) = show(app, ROOT_KEY).await;
    let all = json!([
        { "kind": "d1", "name": "DB" },
        { "kind": "r2", "name": "FILES" },
        { "kind": "kv", "name": "KV" },
        { "kind": "durable_object", "name": "ROOM" },
    ]);
    assert_eq!((status, &body["stores"]), (200, &all), "{body}");
    assert_eq!(body["version"], "1.0.0");
    assert_eq!(
        (&body["bytes"], &body["lastCopyAt"]),
        (&json!(0), &Value::Null)
    );

    edger.text("/@a/w/put?v=a-0").await;
    let before = jiff::Timestamp::now().as_millisecond();
    let copy = format!("/workers/{app}/data/backup");
    edger.admin_ok(edger.admin(Method::POST, &copy)).await;
    let (_, body) = show(app, ROOT_KEY).await;
    assert!(body["bytes"].as_u64().unwrap() > 100_000, "{body}");
    let at = body["lastCopyAt"].as_i64().unwrap();
    assert!(
        (before..=jiff::Timestamp::now().as_millisecond()).contains(&at),
        "{body}"
    );

    // What the version that answers declares, and the same folder.
    let promote = format!("/workers/{app}/promote?version=0.9.0");
    edger.admin_ok(edger.admin(Method::POST, &promote)).await;
    let (_, body) = show(app, ROOT_KEY).await;
    assert_eq!(body["version"], "0.9.0", "{body}");
    assert_eq!(body["stores"], json!([{ "kind": "queue", "name": "JOBS" }]));
    assert!(body["bytes"].as_u64().unwrap() > 100_000, "{body}");

    let (status, body) = show("plain", ROOT_KEY).await;
    assert_eq!((status, &body["stores"]), (200, &json!([])), "{body}");
    assert_eq!(body["bytes"], 0);
    assert_eq!(show("nobody", ROOT_KEY).await.0, 404);
    let all = json!({ "name": "all", "permissions": ["workers:read", "workers:install"], "namespaces": ["*"], "workers": ["*"] });
    let key = edger
        .admin_ok(edger.admin(Method::POST, "/keys").json(&all))
        .await;
    assert_eq!(show(app, key["rawKey"].as_str().unwrap()).await.0, 403);
    assert_eq!(show(app, "").await.0, 401);
}

/// A package with the files that [`add`] writes.
fn package(name: &str, version: &str, config: &Value, files: &[(&str, &str)]) -> Vec<u8> {
    let volume = Volume::new();
    add(&volume, name, version, config, files);
    let root = volume.path("apps").join(format!("{name}@{version}"));
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let place = path.strip_prefix(&root).unwrap().to_str().unwrap();
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file(place, options).unwrap();
            std::io::Write::write_all(&mut writer, &fs::read(&path).unwrap()).unwrap();
        }
    }
    writer.finish().unwrap().into_inner()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_inspection_says_what_a_version_changes_in_the_databases() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    let more = ("migrations/0002.sql", "CREATE TABLE more (what TEXT)");
    let changes = async |name: &str, config: &Value, files: &[(&str, &str)]| {
        let request = edger.admin(Method::POST, "/workers/inspect");
        let body = request.body(package(name, "2.0.0", config, files));
        edger.admin_ok(body).await["databaseChanges"].clone()
    };
    let of_db = |files: &[&str]| json!([{ "database": "DB", "files": files }]);

    // Nothing was applied yet, and an inspection applies nothing.
    for _ in 0..2 {
        assert_eq!(
            changes("w", &stores(), &[more, LINES]).await,
            of_db(&["0001.sql", "0002.sql"])
        );
    }
    edger.text("/w/put?v=a-0").await;
    assert_eq!(
        changes("w", &stores(), &[LINES, more]).await,
        of_db(&["0002.sql"])
    );
    assert_eq!(changes("w", &stores(), &[LINES]).await, Value::Null);
    assert_eq!(changes("w", &wrangler(), &[]).await, Value::Null);
    // Another app has its own databases.
    assert_eq!(
        changes("x", &stores(), &[LINES]).await,
        of_db(&["0001.sql"])
    );
    // Another table knows nothing of what the first one has.
    let mut other = stores();
    other["d1_databases"][0]["migrations_table"] = json!("another");
    assert_eq!(changes("w", &other, &[LINES]).await, of_db(&["0001.sql"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_leave_with_the_app_only_for_root() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    add(&volume, "x", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    for app in ["w", "x"] {
        edger.text(&format!("/{app}/put?v=a-0")).await;
    }
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/data/backup"))
        .await;
    let all = json!({
        "name": "all", "namespaces": ["*"], "workers": ["*"],
        "permissions": ["workers:read", "workers:delete", "secrets:write"],
    });
    let key = edger
        .admin_ok(edger.admin(Method::POST, "/keys").json(&all))
        .await;
    let missing = async |app: &str| {
        let request = edger.request(Method::POST, &format!("/{app}/missing"));
        let response = request.json(&json!(["a-0"])).send().await.unwrap();
        response.json::<Value>().await.unwrap()
    };
    let delete = async |key: &str| {
        let request = edger.request(Method::DELETE, "/api/admin/workers/w?purge=true");
        let response = request.bearer_auth(key).send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let (status, body) = delete(key["rawKey"].as_str().unwrap()).await;
    assert_eq!(status, 403, "{body}");
    // Refused before anything left: the app answers with its data.
    assert_eq!(missing("w").await, json!([]));

    let (status, body) = delete(ROOT_KEY).await;
    assert_eq!((status, &body["data"]), (200, &json!("deleted")), "{body}");
    assert_eq!(body["versions"], json!(["1.0.0"]));
    assert_eq!(body["backups"], 1, "{body}");
    assert!(body.get("failures").is_none(), "{body}");
    let show = edger.admin(Method::GET, "/workers/w/data");
    assert_eq!(show.send().await.unwrap().status(), 404);
    assert_eq!(missing("x").await, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_are_deleted_only_when_nothing_uses_them() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    add(&volume, "x", "1.0.0", &stores(), &[LINES]);
    let edger = Edger::start(&volume).await;
    edger.text("/w/put?v=a-0").await;
    edger.text("/x/put?v=a-0").await;
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/data/backup"))
        .await;
    let delete = async |path: &str, key: &str| {
        let request = edger.request(Method::DELETE, &format!("/api/admin/workers{path}"));
        let response = request.bearer_auth(key).send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store", "{path}");
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let all = json!({ "name": "all", "permissions": ["workers:read", "workers:install", "workers:delete", "workers:toggle", "workers:promote"], "namespaces": ["*"], "workers": ["*"] });
    let key = edger
        .admin_ok(edger.admin(Method::POST, "/keys").json(&all))
        .await;
    let key = key["rawKey"].as_str().unwrap();
    for (path, key, expected) in [
        ("/w/data?confirm=w", "", 401),
        ("/w/data?confirm=w", key, 403),
        ("/w/data", ROOT_KEY, 400),
        ("/w/data?confirm=x", ROOT_KEY, 400),
        ("/w/data?confirm=w&force=1", ROOT_KEY, 400),
        ("/w/data?confirm=w", ROOT_KEY, 409),
        ("/nobody/data?confirm=nobody", ROOT_KEY, 404),
    ] {
        let (status, body) = delete(path, key).await;
        assert_eq!(status, expected, "{path}: {body}");
    }
    let backup = edger
        .request(Method::POST, "/api/admin/workers/w/data/backup")
        .bearer_auth(key);
    assert_eq!(backup.send().await.unwrap().status(), 403);
    edger
        .admin_ok(edger.admin(Method::POST, "/workers/w/disable?version=1.0.0"))
        .await;
    let (status, body) = delete("/w/data?confirm=w", ROOT_KEY).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("WORKERD_DATA_IN_USE")),
        "{body}"
    );

    edger
        .admin_ok(edger.admin(Method::DELETE, "/workers/w?version=1.0.0"))
        .await;
    // One that did not load is installed as well.
    fs::create_dir(volume.path("apps/w@9.0.0")).unwrap();
    assert_eq!(delete("/w/data?confirm=w", ROOT_KEY).await.0, 409);
    fs::remove_dir(volume.path("apps/w@9.0.0")).unwrap();
    // Somebody else has the lock: nothing is deleted without it.
    let lock = fs::File::open(data_folder(&volume, "w").join(".edger-lock")).unwrap();
    lock.lock().unwrap();
    let (status, body) = delete("/w/data?confirm=w", ROOT_KEY).await;
    assert_eq!(
        (status, &body["code"]),
        (503, &json!("WORKERD_DATA_BUSY")),
        "{body}"
    );
    assert!(data_folder(&volume, "w").join("d1").is_dir());
    drop(lock);
    let (status, body) = delete("/w/data?confirm=w", ROOT_KEY).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["freedBytes"].as_u64().unwrap() > 100_000, "{body}");
    assert_eq!(body["backups"], 1, "{body}");
    assert!(!data_folder(&volume, "w").exists());
    assert!(fs::read_dir(volume.path("apps/.edger/workerd-removed"))
        .unwrap()
        .next()
        .is_none());
    assert_eq!(copies(&volume, "w").len(), 1);
    // The neighbor keeps what it had.
    assert_eq!(
        rows(&edger, "/x/sql", "SELECT what FROM lines").await,
        json!([["a-0"]])
    );

    // The same name starts with nothing, migrations included.
    add(&volume, "w", "2.0.0", &stores(), &[LINES]);
    let rescan = edger
        .admin(Method::POST, "/workers/rescan")
        .json(&json!({ "dryRun": false }));
    edger.admin_ok(rescan).await;
    assert_eq!(
        rows(&edger, "/w/sql", "SELECT what FROM lines").await,
        json!([])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_of_an_app_that_did_not_load_are_not_deleted() {
    let volume = Volume::new();
    // One in a folder with another name, and one that is a root by itself.
    let root = volume.path("alone");
    let places = [("odd", volume.path("apps/some-folder")), ("alone", root)];
    for (name, place) in &places {
        add(&volume, name, "1.0.0", &stores(), &[LINES]);
        fs::rename(volume.path("apps").join(format!("{name}@1.0.0")), place).unwrap();
    }
    let roots = [volume.path("apps"), volume.path("alone")];
    let roots = roots
        .map(|root| root.to_str().unwrap().to_owned())
        .join(":");
    let env = [("RUNTIME_WORKER_DIRS", roots)];
    let stop = |mut edger: Edger| {
        edger.signal("-TERM");
        edger.child.wait().unwrap();
    };
    let edger = Edger::start_with(&volume, &env).await;
    for (name, _) in &places {
        edger.text(&format!("/{name}/put?v=a-0")).await;
    }
    stop(edger);
    let good = stores().to_string();
    for (_, place) in &places {
        fs::write(place.join("wrangler.json"), "{ \"main\": 1 }").unwrap();
    }
    let edger = Edger::start_with(&volume, &env).await;
    let delete = async |name: &str| {
        let path = format!("/workers/{name}/data?confirm={name}");
        let response = edger.admin(Method::DELETE, &path).send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    };
    for (name, _) in &places {
        assert_eq!(edger.get(&format!("/{name}/version")).await.0, 404);
        let (status, body) = delete(name).await;
        assert_eq!(status, 409, "{name}: {body}");
        assert!(body.contains("WORKERD_DATA_IN_USE"), "{body}");
    }
    // An app that is gone waits for a folder that may be of it.
    fs::rename(data_folder(&volume, "odd"), data_folder(&volume, "gone")).unwrap();
    let closed = volume.path("apps/closed");
    fs::create_dir(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let (status, body) = delete("gone").await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body.contains("WORKERD_DATA_IN_USE") && !body.contains("closed"),
        "{body}"
    );
    let line = logged_line(&volume, "are not deleted").await;
    assert!(line.contains("apps/closed"), "{line}");
    assert!(data_folder(&volume, "gone").join("d1").is_dir());
    fs::rename(data_folder(&volume, "gone"), data_folder(&volume, "odd")).unwrap();
    fs::remove_dir(&closed).unwrap();
    stop(edger);

    for (_, place) in &places {
        fs::write(place.join("wrangler.json"), &good).unwrap();
    }
    let edger = Edger::start_with(&volume, &env).await;
    for (name, _) in &places {
        let lines = rows_of(&edger, name, "SELECT what FROM lines").await;
        assert_eq!(lines, json!([["a-0"]]), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn an_unfinished_copy_goes_away_with_the_next_leader() {
    let volume = Volume::new();
    add(&volume, "w", "1.0.0", &stores(), &[LINES]);
    let left = volume.path("apps/.edger/workerd-backups/w/.new-cut");
    let gone = async || {
        let deadline = Instant::now() + PATIENCE;
        while left.exists() {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    fs::create_dir_all(left.join("copy/r2")).unwrap();
    let mut first = Edger::start(&volume).await;
    gone().await;
    fs::create_dir_all(left.join("copy/r2")).unwrap();
    let next = Edger::start(&volume).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(left.exists());
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    gone().await;
    drop(next);
}

/// Whatever comes first, an app has all of its data or none of them.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn a_deletion_next_to_an_install_a_visit_and_a_copy_takes_all_or_nothing() {
    let volume = Volume::new();
    let edger = Edger::start(&volume).await;
    let mut package = vec![("migrations/0001.sql", LINES.1.to_owned())];
    package.push(("manifest.yaml", "name: w\nversion: 1.0.0\n".into()));
    package.push(("wrangler.json", stores().to_string()));
    package.push(("dist/worker.js", APP.replace("@VERSION@", "1.0.0")));
    let mut deleted = 0;
    for round in 0..12 {
        edger
            .admin_ok(edger.zipped("/workers/install", &package))
            .await;
        edger.text(&format!("/w/put?v=a-{round}")).await;
        edger
            .admin_ok(edger.admin(Method::DELETE, "/workers/w?version=1.0.0"))
            .await;
        let deletion = tokio::spawn(
            edger
                .admin(Method::DELETE, "/workers/w/data?confirm=w")
                .send(),
        );
        let copy = tokio::spawn(edger.admin(Method::POST, "/workers/w/data/backup").send());
        tokio::time::sleep(Duration::from_millis(round * 3)).await;
        edger
            .admin_ok(edger.zipped("/workers/install", &package))
            .await;
        let found = rows(&edger, "/w/sql", "SELECT what FROM lines ORDER BY rowid").await;
        let status = deletion.await.unwrap().unwrap().status().as_u16();
        let copied = copy.await.unwrap().unwrap().status().as_u16();
        assert!([200, 409].contains(&status), "{status}");
        assert!([200, 404, 409, 503].contains(&copied), "{copied}");
        if status == 200 {
            deleted += 1;
            assert_eq!(found, json!([]), "round {round}");
        } else {
            let last = found.as_array().unwrap().last().cloned();
            assert_eq!(last, Some(json!([format!("a-{round}")])), "round {round}");
        }
        for copy in copies(&volume, "w") {
            sound(&copy);
        }
        edger
            .admin_ok(edger.admin(Method::DELETE, "/workers/w?version=1.0.0"))
            .await;
    }
    eprintln!("{deleted} of 12 deletions came first");
    assert!(deleted > 0);
}

/// (EDG-165) The server of a build: files that import each other, and what the
/// app has from each binding.
const BUILT: [(&str, &str); 6] = [
    (
        "dist/server/index.js",
        r#"
import { answer } from "./assets/api-1a2b.js";
export default {
  async scheduled(event, env) { await env.DB.prepare("INSERT INTO lines VALUES ('cron')").run(); },
  async fetch(request, env) { return answer(request, env); },
};"#,
    ),
    (
        "dist/server/assets/api-1a2b.js",
        r#"
export async function answer(request, env) {
  const { pathname } = new URL(request.url);
  if (pathname === "/lazy") return new Response((await import("./lazy-3c4d.mjs")).default);
  if (pathname === "/lines") return Response.json((await env.DB.prepare("SELECT what FROM lines").raw()).flat());
  if (pathname === "/stage") return new Response(env.STAGE);
  if (pathname === "/file") {
    await env.FILES.put("one", "kept in R2");
    return new Response((await env.FILES.get("one")).body);
  }
  return new Response("the server answers " + pathname, { status: 404 });
}"#,
    ),
    (
        "dist/server/assets/lazy-3c4d.mjs",
        r#"export default "a module that came later";"#,
    ),
    ("dist/client/assets/app-5e6f.css", "body { color: red }"),
    (
        "migrations/0001_lines.sql",
        "CREATE TABLE lines (what TEXT)",
    ),
    ("migrations/0001_lines.test.ts", "not a migration"),
];

/// With every field that the build of a large app writes, and no id for D1.
fn built_config() -> Value {
    let mut config = json!({
        "configPath": "/build/of/someone/wrangler.jsonc",
        "userConfigPath": "/build/of/someone/wrangler.jsonc",
        "topLevelName": "shop",
        "definedEnvironments": ["staging", "production"],
        "account_id": "0123456789abcdef",
        "compatibility_date": "2026-12-01",
        "compatibility_flags": ["nodejs_compat"],
        "jsx_factory": "React.createElement",
        "jsx_fragment": "React.Fragment",
        "rules": [{ "type": "ESModule", "globs": ["**/*.js", "**/*.mjs"] }],
        "name": "shop",
        "main": "index.js",
        "triggers": { "crons": ["* * * * *"] },
        "assets": { "directory": "../client" },
        "vars": { "STAGE": "test" },
        "durable_objects": { "bindings": [] },
        "workflows": [],
        "migrations": [],
        "exports": {},
        "kv_namespaces": [],
        "cloudchamber": {},
        "send_email": [],
        "queues": { "producers": [], "consumers": [] },
        "r2_buckets": [{ "binding": "FILES", "bucket_name": "shop" }],
        "d1_databases": [{
            "binding": "DB", "database_name": "shop", "migrations_dir": "../../migrations",
        }],
        "services": [],
        "secrets": { "required": ["TOKEN"] },
        "logfwdr": { "bindings": [] },
        "observability": { "enabled": true },
        "python_modules": { "exclude": ["**/*.pyc"] },
        "dev": { "ip": "localhost", "enable_containers": true, "generate_types": false },
        "no_bundle": true,
    });
    for empty in [
        "vectorize",
        "ai_search_namespaces",
        "ai_search",
        "agent_memory",
        "hyperdrive",
        "analytics_engine_datasets",
        "dispatch_namespaces",
        "mtls_certificates",
        "pipelines",
        "secrets_store_secrets",
        "artifacts",
        "unsafe_hello_world",
        "flagship",
        "worker_loaders",
        "ratelimits",
        "vpc_services",
        "vpc_networks",
    ] {
        config[empty] = json!([]);
    }
    config
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_package_of_a_build_runs_as_the_build_left_it() {
    const PLACE: &str = "dist/server/wrangler.json";
    let volume = Volume::new();
    let edger = Edger::start(&volume).await;
    let mut files: Vec<(&str, String)> = BUILT.map(|(path, text)| (path, text.into())).to_vec();
    files.push((
        "manifest.yaml",
        format!("name: shop\nversion: 1.0.0\nwranglerConfig: {PLACE}\n"),
    ));
    files.push((PLACE, built_config().to_string()));
    let install = edger.zipped("/workers/install", &files);
    edger.admin_ok(install).await;

    let text = |path: &str| edger.text(&format!("/shop{path}"));
    assert_eq!(text("/lazy").await, "a module that came later");
    assert_eq!(text("/file").await, "kept in R2");
    assert_eq!(text("/assets/app-5e6f.css").await, "body { color: red }");
    // Only the folder of the client is public.
    for private in ["wrangler.json", "index.js", "server/wrangler.json"] {
        let (status, body) = edger.get(&format!("/shop/{private}")).await;
        assert_eq!(status, 404, "{private}: {body}");
        assert!(body.starts_with("the server answers"), "{private}: {body}");
    }
    // The migration made the table, and the cron writes to it.
    let lines = || async { serde_json::from_str::<Vec<String>>(&text("/lines").await).unwrap() };
    let deadline = Instant::now() + Duration::from_secs(75);
    while lines().await.is_empty() {
        assert!(Instant::now() < deadline, "no cron");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(lines().await.iter().all(|line| line == "cron"));
    let written = log(&volume);
    assert!(!written.contains("/build/of/someone"), "{written}");
    assert!(!written.contains("0123456789abcdef"), "{written}");

    // The check is made again before each process.
    let place = volume.path("apps/shop@1.0.0").join(PLACE);
    let place = if place.exists() {
        place
    } else {
        volume.path("apps/shop").join(PLACE)
    };
    let mut outside = built_config();
    outside["main"] = json!("../../../../core/index.js");
    fs::write(&place, outside.to_string()).unwrap();
    let recycle = edger.admin(Method::POST, "/workers/shop/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    let (status, body) = edger.get("/shop/lazy").await;
    assert!(
        status >= 500 && body.contains("WORKERD_CONFIG_INVALID"),
        "{status}: {body}"
    );
    fs::write(&place, built_config().to_string()).unwrap();
    let recycle = edger.admin(Method::POST, "/workers/shop/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    assert_eq!(text("/lazy").await, "a module that came later");

    // An upload of the manifest alone names another file, for the next process.
    assert_eq!(text("/stage").await, "test");
    let mut other = built_config();
    other["vars"]["STAGE"] = json!("moved");
    fs::write(place.with_file_name("wrangler.jsonc"), other.to_string()).unwrap();
    let manifest = "name: shop\nversion: 1.0.0\nwranglerConfig: dist/server/wrangler.jsonc\n";
    let upload = edger.zipped(
        "/workers/shop/files?version=1.0.0",
        &[("manifest.yaml", manifest.to_owned())],
    );
    edger.admin_ok(upload).await;
    fs::remove_file(&place).unwrap();
    let recycle = edger.admin(Method::POST, "/workers/shop/recycle?version=1.0.0");
    edger.admin_ok(recycle).await;
    assert_eq!(text("/stage").await, "moved");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs workerd"]
async fn the_data_of_a_store_without_an_id_stay_where_the_name_of_its_binding_says() {
    const IDS: [(&str, &str); 3] = [
        ("d1_databases", "database_id"),
        ("kv_namespaces", "id"),
        ("r2_buckets", "bucket_name"),
    ];
    let with_ids = |ids: Option<[&str; 3]>| {
        let mut config = stores();
        for (at, (field, id)) in IDS.into_iter().enumerate() {
            let item = config[field][0].as_object_mut().unwrap();
            item.remove(id);
            if let Some(ids) = ids {
                item.insert(id.into(), json!(ids[at]));
            }
        }
        config
    };
    let unnamed = with_ids(None);
    let volume = Volume::new();
    for (version, config) in [
        ("1.0.0", &unnamed),
        ("2.0.0", &unnamed),
        ("3.0.0", &with_ids(Some(["DB", "KV", "FILES"]))),
        ("4.0.0", &with_ids(Some(["shop"; 3]))),
    ] {
        add(&volume, "w", version, config, &[LINES]);
    }
    let missing = async |edger: &Edger| {
        // The first visit after a promote may still wait for the data.
        rows(edger, "/w/sql", "SELECT what FROM lines").await;
        let request = edger.request(Method::POST, "/w/missing");
        let response = request.json(&["a-0"]).send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()
    };
    let mut edger = Edger::start(&volume).await;
    promote(&edger, "1.0.0").await;
    rows(&edger, "/w/sql", "SELECT what FROM lines").await;
    edger.text("/w/put?v=a-0").await;
    promote(&edger, "2.0.0").await;
    assert_eq!(missing(&edger).await, json!([]));
    assert_eq!(edger.text("/w/version").await, "2.0.0");
    edger.signal("-TERM");
    edger.child.wait().unwrap();
    let edger = Edger::start(&volume).await;
    assert_eq!(missing(&edger).await, json!([]));
    assert_eq!(edger.text("/w/version").await, "2.0.0");
    let applied = "SELECT name FROM d1_migrations";
    assert_eq!(rows(&edger, "/w/sql", applied).await, json!([["0001.sql"]]));

    // The name of the binding, declared, is the same store.
    promote(&edger, "3.0.0").await;
    assert_eq!(missing(&edger).await, json!([]));
    // Another id is an empty one, and what was there stays. An object has no id.
    promote(&edger, "4.0.0").await;
    let empty = json!([["a-0", [false, false, false, true, false, false]]]);
    assert_eq!(missing(&edger).await, empty);
    promote(&edger, "2.0.0").await;
    assert_eq!(missing(&edger).await, json!([]));

    let copy = edger.admin(Method::POST, "/workers/w/data/backup");
    edger.admin_ok(copy).await;
    let copy = copies(&volume, "w").pop().unwrap();
    let files = sound(&copy);
    assert!(files >= 2, "{files}");
    edger
        .admin_ok(edger.admin(Method::DELETE, "/workers/w"))
        .await;
    let delete = edger.admin(Method::DELETE, "/workers/w/data?confirm=w");
    edger.admin_ok(delete).await;
    assert!(!data_folder(&volume, "w").exists());

    // Installed again it has nothing, and the copy brings all of it back.
    let rescan = || {
        edger
            .admin(Method::POST, "/workers/rescan")
            .json(&json!({ "dryRun": false }))
    };
    add(&volume, "w", "5.0.0", &unnamed, &[LINES]);
    edger.admin_ok(rescan()).await;
    let lines = rows(&edger, "/w/sql", "SELECT what FROM lines").await;
    assert_eq!(lines, json!([]));
    drop(edger);
    let data = data_folder(&volume, "w");
    fs::remove_dir_all(&data).unwrap();
    let done = Command::new("cp").arg("-a").args([&copy, &data]).status();
    assert!(done.unwrap().success());
    let restored = Edger::start(&volume).await;
    assert_eq!(missing(&restored).await, json!([]));
}
