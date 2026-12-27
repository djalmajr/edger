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
}
const large = (value) => value + ":" + "x".repeat(60000);
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const value = url.searchParams.get("v");
    const room = (value) => env.ROOM.getByName(value.split("-")[0]);
    switch (url.pathname) {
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
    eventually("end", || owners(&volume, &edger, "w").is_empty()).await;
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
    assert!(undone > APPS / 2, "{undone}");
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
