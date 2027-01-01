//! The migrations of the D1 databases of an app (EDG-163).
//!
//! A workerd of its own applies them, with a module of EdgeR
//! (`d1_migrations.js`) and nothing of the app: how workerd names and writes the
//! files of a database stays its business. It has the lock of the data, as the
//! process of the app would, and it ends before that one starts. EdgeR keeps a
//! copy of the lock meanwhile, so that nobody comes in between the last file and
//! the note of what was applied.
//!
//! The note ([`LockedFolder::write_note`]) makes a start with nothing to apply
//! cost only the read of a small file. It never says more than the database: it
//! is written after what was applied is on the disk.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use edger_core::{IsolationError, WorkerConfig};
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderValue, HOST};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use super::config::invalid;
use super::process::{DataHeld, ProcessData, ProcessIdentity, WorkerdProcess};
use super::{DataAccess, WorkerdRuntime};
use crate::multiproc::ConsoleLogContext;
use crate::quoted::shortened;

/// A migration of the version failed, so the version does not start.
pub const WORKERD_MIGRATION_FAILED: &str = "WORKERD_MIGRATION_FAILED";

/// The table that Cloudflare uses when `migrations_table` names no other.
pub(super) const DEFAULT_TABLE: &str = "d1_migrations";
const MODULE: &str = include_str!("d1_migrations.js");
/// Any date that every supported workerd knows: the module uses only D1.
const COMPATIBILITY_DATE: &str = "2025-01-01";

/// workerd passes a file to the database in one message of at most 32 MiB, in
/// which a character may take two bytes.
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// SQLite refuses a longer text in workerd (100,000 bytes, as on Cloudflare).
const MAX_TEXT_BYTES: usize = 100_000;
/// Each statement has a result of about 225 bytes, also without rows, and workerd
/// passes all of them in one message of at most 32 MiB.
const MAX_RESULTS: usize = 50_000;

/// All the files of one start together.
const TIME_LIMIT: Duration = Duration::from_secs(10 * 60);
const START_LIMIT: Duration = Duration::from_secs(30);
const STOP_LIMIT: Duration = Duration::from_secs(5);
/// How often it is asked whether the version may still have the data.
const OWNER_LOOK: Duration = Duration::from_millis(100);
/// The wait after a failure, doubled on each one in a row. One that takes long
/// may do so again: then it waits longer, to have less than 5% of one core.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
const REST: u32 = 20;

/// The migrations of one database, checked, in the order in which they run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Migrations {
    pub binding: String,
    pub database_id: String,
    pub table: String,
    pub files: Vec<MigrationFile>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MigrationFile {
    pub name: String,
    pub(super) path: PathBuf,
}

/// The names in the control tables, by the id of the database and by table.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct Applied(BTreeMap<String, BTreeMap<String, BTreeSet<String>>>);

impl Applied {
    /// One that cannot be read knows nothing, and the databases are asked.
    pub(super) fn parse(note: &[u8]) -> Self {
        serde_json::from_slice(note).map_or_else(|_| Self::default(), Self)
    }

    fn render(&self) -> Vec<u8> {
        json!(self.0).to_string().into_bytes()
    }

    /// Whether every file of `all` was applied.
    pub(super) fn has(&self, all: &[Migrations]) -> bool {
        all.iter().all(|of| self.missing(of).is_empty())
    }

    /// The files of `of` that were not applied, in the order in which they run.
    pub(super) fn missing(&self, of: &Migrations) -> Vec<String> {
        let names = self.0.get(&of.database_id).and_then(|db| db.get(&of.table));
        of.files
            .iter()
            .map(|file| &file.name)
            .filter(|name| !names.is_some_and(|names| names.contains(*name)))
            .cloned()
            .collect()
    }

    fn add(&mut self, of: &Migrations, names: impl IntoIterator<Item = String>) {
        let database = self.0.entry(of.database_id.clone()).or_default();
        database.entry(of.table.clone()).or_default().extend(names);
    }
}

/// The `*.sql` right inside `directory`, by name. `root` is the version and both
/// are canonical.
pub(super) fn migration_files(
    root: &Path,
    directory: &Path,
) -> Result<Vec<MigrationFile>, IsolationError> {
    const FIELD: &str = "d1_databases.migrations_dir";
    let unreadable = |err: std::io::Error| invalid(format!("{FIELD} cannot be read: {err}"));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name();
        let shown = shortened(&name.to_string_lossy()).to_string();
        let hidden = shown.starts_with('.');
        if hidden || !name.as_encoded_bytes().ends_with(b".sql") {
            continue;
        }
        let refused = |what: &str| invalid(format!("{FIELD}: {shown:?} {what}"));
        let name = name
            .into_string()
            .ok()
            .filter(|name| !name.contains(char::is_control))
            .ok_or_else(|| refused("has a name that is not UTF-8 or has control characters"))?;
        let path = entry
            .path()
            .canonicalize()
            .ok()
            .filter(|path| path.starts_with(root))
            .ok_or_else(|| refused("is not inside the version"))?;
        if path.is_dir() {
            continue;
        }
        read_sql(&path).map_err(|what| refused(&what))?;
        files.push(MigrationFile { name, path });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    // Cloudflare goes by the number. Where the two orders differ, one of them
    // would be a surprise.
    if let Some(pair) = files
        .windows(2)
        .find(|pair| by_number(&pair[0].name, &pair[1].name).is_gt())
    {
        return Err(invalid(format!(
            "{FIELD}: {:?} comes before {:?} by its name and after it by its number; write the numbers with the same length, such as 0002 and 0010",
            shortened(&pair[0].name),
            shortened(&pair[1].name)
        )));
    }
    Ok(files)
}

/// The order of `wrangler d1 migrations apply`: by the number that the name
/// starts with, then the ones without a number, then by name.
fn by_number(a: &str, b: &str) -> std::cmp::Ordering {
    // Without the zeros, the longer one is the larger one.
    let number = |name: &str| {
        let end = name
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(name.len());
        let digits = name[..end].trim_start_matches('0');
        (end == 0, digits.len(), digits.to_owned())
    };
    number(a).cmp(&number(b)).then_with(|| a.cmp(b))
}

fn read_sql(path: &Path) -> Result<String, String> {
    use std::io::Read;

    // A FIFO would block the open.
    if !path.is_file() {
        return Err("is not a file".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|err| format!("cannot be read: {err}"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("is larger than 10 MiB".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "is not UTF-8")?;
    // SQLite would stop there, and the rest would be lost without an error.
    if text.contains('\0') {
        return Err("has a NUL character".into());
    }
    Ok(text)
}

/// `sql` in the texts of a batch: one for each statement, because workerd does not
/// take, in a longer text, one that gives rows and is not the last. SQLite says so
/// itself when one is too long.
///
/// A file with too many of them has the ones that give no rows joined. The number
/// makes each of these texts another one: workerd does not run the same text of
/// many statements twice in a batch.
fn pieces(sql: &str) -> Vec<String> {
    let all = statements(sql.trim_start_matches('\u{feff}'));
    if all.len() <= MAX_RESULTS {
        return all.into_iter().map(str::to_owned).collect();
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut joining = false;
    for statement in all {
        let joins = gives_no_rows(statement);
        match pieces.last_mut() {
            Some(last) if joining && joins && last.len() + statement.len() <= MAX_TEXT_BYTES => {
                last.push_str(statement);
            }
            _ if joins && statement.len() + 32 <= MAX_TEXT_BYTES => {
                pieces.push(format!("/* {} */ {statement}", pieces.len()));
            }
            _ => pieces.push(statement.to_owned()),
        }
        joining = joins;
    }
    pieces
}

/// Only what is sure: a comment or a text with the word counts as well.
fn gives_no_rows(statement: &str) -> bool {
    let statement = statement.trim_start().to_ascii_lowercase();
    ["insert", "replace", "update", "delete"]
        .iter()
        .any(|word| statement.starts_with(word))
        && !statement.contains("returning")
}

/// Each statement with its `;` and what comes before it, by the rules of
/// `sqlite3_complete`, for which the body of a trigger ends only at `; END ;`.
/// Comments and `;` alone are no statement, and what follows the last `;` is one
/// that may not be complete: SQLite says so.
fn statements(sql: &str) -> Vec<&str> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Start,
        Normal,
        Explain,
        Create,
        Trigger,
        Semicolon,
        End,
    }
    use State::*;

    let bytes = sql.as_bytes();
    let after = |from: usize, what: &str| {
        sql.as_bytes()[from..]
            .windows(what.len())
            .position(|found| found == what.as_bytes())
            .map_or(bytes.len(), |at| from + at + what.len())
    };
    let in_word = |byte: u8| byte.is_ascii_alphanumeric() || b"_$".contains(&byte) || byte >= 0x80;
    let mut found = Vec::new();
    let mut start = 0;
    let mut state = Start;
    let mut at = 0;
    while at < bytes.len() {
        let next = bytes.get(at + 1);
        let from = at;
        match bytes[at] {
            b';' => {
                at += 1;
                state = match state {
                    Trigger | Semicolon => Semicolon,
                    Start => {
                        start = at;
                        Start
                    }
                    _ => {
                        found.push(&sql[std::mem::replace(&mut start, at)..at]);
                        Start
                    }
                };
                continue;
            }
            byte if byte.is_ascii_whitespace() => {
                at += 1;
                continue;
            }
            b'/' if next == Some(&b'*') => {
                at = after(at + 2, "*/");
                continue;
            }
            b'-' if next == Some(&b'-') => {
                at = after(at, "\n");
                continue;
            }
            b'[' => at = after(at, "]"),
            // A doubled quote is the end of one and the start of another.
            quote @ (b'\'' | b'"' | b'`') => {
                at = after(at + 1, std::str::from_utf8(&[quote]).expect("ASCII"));
            }
            byte if in_word(byte) => {
                while at < bytes.len() && in_word(bytes[at]) {
                    at += 1;
                }
            }
            _ => at += 1,
        }
        let word = sql.get(from..at).unwrap_or_default();
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        state = match state {
            Start | Explain if is("create") => Create,
            Start if is("explain") => Explain,
            // `EXPLAIN QUERY PLAN`.
            Explain if !is("temp") && !is("temporary") && !is("trigger") && !is("end") => Explain,
            Create if is("temp") || is("temporary") => Create,
            Create if is("trigger") => Trigger,
            Semicolon if is("end") => End,
            Trigger | Semicolon | End => Trigger,
            _ => Normal,
        };
    }
    if state != Start {
        found.push(&sql[start..]);
    }
    found
}

/// What the runtime knows about the migrations of one version.
#[derive(Default)]
pub(super) struct MigrationState {
    /// It ends when the migration does.
    pub(super) running: Option<tokio::sync::watch::Receiver<()>>,
    failures: u32,
    retry_at: Option<Instant>,
    /// What the databases had after the last run that succeeded.
    applied: Applied,
    /// Changes when somebody repaired the version: a failure of before says
    /// nothing about it.
    renewed: u64,
}

impl MigrationState {
    pub(super) fn renew(&mut self) {
        self.failures = 0;
        self.retry_at = None;
        self.renewed += 1;
    }

    pub(super) fn renewals(&self) -> u64 {
        self.renewed
    }

    /// Whether the last run left nothing to apply, for who waited for it: the
    /// note may not have been written.
    pub(super) fn has(&self, all: &[Migrations]) -> bool {
        self.applied.has(all)
    }

    /// The error of a version that failed not long ago.
    pub(super) fn refused(&self) -> Result<(), IsolationError> {
        match self.retry_at {
            Some(at) if Instant::now() < at => Err(failed()),
            _ => Ok(()),
        }
    }

    fn fail(&mut self, took: Duration) -> Duration {
        let wait = RETRY_MIN * 2u32.saturating_pow(self.failures.min(16));
        let wait = wait.min(RETRY_MAX.max(took * REST));
        self.failures += 1;
        self.retry_at = Some(Instant::now() + wait);
        wait
    }
}

/// Nothing about the file: this is what a visitor reads.
fn failed() -> IsolationError {
    IsolationError::new(
        WORKERD_MIGRATION_FAILED,
        "a migration of the database of this app failed; the log of EdgeR says which one",
    )
}

/// How the migrations of one start went, for who keeps the events.
#[derive(Clone, Debug)]
pub struct MigrationReport {
    pub worker: String,
    pub version: String,
    pub outcome: MigrationOutcome,
    /// Files applied now.
    pub applied: usize,
    pub duration: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationOutcome {
    Applied,
    Failed,
    /// The version may not have the data any more. The file in progress was
    /// undone.
    Cancelled,
}

enum Stop {
    Cancelled,
    Failed {
        file: Option<String>,
        reason: String,
    },
}

/// Apply what is missing. `data` has the lock. The state of the version is
/// settled before `_running` goes away, which is how the visits know.
pub(super) async fn apply(
    runtime: Arc<WorkerdRuntime>,
    worker: ConsoleLogContext,
    config: WorkerConfig,
    all: Vec<Migrations>,
    data: ProcessData,
    renewed: u64,
    _running: tokio::sync::watch::Sender<()>,
) {
    let started = Instant::now();
    let mut applied = Applied::default();
    let mut count = 0;
    let result = async {
        let lock = data.folder.try_clone().map_err(|err| Stop::Failed {
            file: None,
            reason: format!("the lock of the data: {err}"),
        })?;
        let _held = DataHeld::new(&runtime.data_held);
        let result = apply_locked(
            &runtime,
            &worker,
            &config,
            &all,
            data,
            &mut applied,
            &mut count,
        )
        .await;
        // What was applied is not applied again, even when the next one failed. A
        // run that was stopped before that must not wait for the disk.
        if result.is_ok() || count > 0 {
            let note = applied.render();
            let written = tokio::task::spawn_blocking(move || lock.write_note(&note)).await;
            if let Err(error) = written.unwrap_or_else(|err| Err(std::io::Error::other(err))) {
                // The next start asks the databases again.
                tracing::warn!(worker = %worker.worker, %error, "what was applied to the databases was not noted");
            }
        }
        result
    }
    .await;

    let duration = started.elapsed();
    let ms = duration.as_millis() as u64;
    let outcome = match result {
        Ok(()) => {
            tracing::info!(
                worker = %worker.worker, version = %worker.version, applied = count,
                duration_ms = ms, "the migrations of the databases of the app are applied"
            );
            runtime.migration_state(&worker, |state| {
                state.renew();
                state.applied = applied;
            });
            MigrationOutcome::Applied
        }
        Err(Stop::Cancelled) => {
            tracing::info!(
                worker = %worker.worker, version = %worker.version, applied = count,
                duration_ms = ms, "the migrations of the app stopped: this version may not have the data any more"
            );
            MigrationOutcome::Cancelled
        }
        Err(Stop::Failed { file, reason }) => {
            let retry = runtime.migration_state(&worker, |state| {
                (state.renewed == renewed).then(|| state.fail(duration))
            });
            tracing::warn!(
                worker = %worker.worker, version = %worker.version, file = ?file,
                error = ?reason, applied = count, duration_ms = ms,
                retry_ms = retry.unwrap_or_default().as_millis() as u64,
                "a migration of a database of the app failed; the version does not start"
            );
            MigrationOutcome::Failed
        }
    };
    if let Some(data) = &runtime.data {
        data.owner.migrated(&MigrationReport {
            worker: worker.worker.clone(),
            version: worker.version.clone(),
            outcome,
            applied: count,
            duration,
        });
    }
}

async fn apply_locked(
    runtime: &WorkerdRuntime,
    worker: &ConsoleLogContext,
    config: &WorkerConfig,
    all: &[Migrations],
    data: ProcessData,
    applied: &mut Applied,
    count: &mut usize,
) -> Result<(), Stop> {
    let deadline = Instant::now() + TIME_LIMIT;
    let general = |reason: String| Stop::Failed { file: None, reason };
    let place = tempfile::Builder::new()
        .prefix("edger-workerd-")
        .tempdir()
        .map_err(|err| general(format!("no working directory: {err}")))?;
    let module = place.path().join("migrations.js");
    std::fs::write(&module, MODULE)
        .map_err(|err| general(format!("the module was not written: {err}")))?;
    let bindings: Vec<_> = all
        .iter()
        .enumerate()
        .map(|(at, of)| json!({ "binding": format!("D{at}"), "database_id": of.database_id }))
        .collect();
    let configuration = json!({
        "name": "app",
        "main": module,
        "no_bundle": true,
        "compatibility_date": COMPATIBILITY_DATE,
        "d1_databases": bindings,
    });
    // The memory of the app, but not its time.
    let config = WorkerConfig {
        cpu_soft_ms: None,
        cpu_hard_ms: None,
        ..config.clone()
    };
    let process = WorkerdProcess::start(
        &runtime.binary,
        configuration.to_string(),
        Vec::new(),
        &config,
        ProcessIdentity {
            worker: worker.clone(),
            console: None,
            memory_guard: runtime.memory_guard.clone(),
            // A module of EdgeR, which calls nobody.
            network: None,
        },
        Some(data),
        Instant::now() + START_LIMIT,
    );
    let lost = async {
        while runtime.access(&worker.worker, &worker.version) == DataAccess::Open {
            tokio::time::sleep(OWNER_LOOK).await;
        }
    };
    tokio::pin!(lost);
    let process = tokio::select! {
        biased;
        () = &mut lost => return Err(Stop::Cancelled),
        started = process => started.map_err(|err| general(err.message))?,
    };
    let result = tokio::select! {
        biased;
        () = &mut lost => Err(Stop::Cancelled),
        result = apply_files(&process, all, deadline, applied, count) => result,
    };
    let grace = if result.is_ok() {
        STOP_LIMIT
    } else {
        Duration::ZERO
    };
    process.end(grace).await;
    result
}

async fn apply_files(
    process: &WorkerdProcess,
    all: &[Migrations],
    deadline: Instant,
    applied: &mut Applied,
    count: &mut usize,
) -> Result<(), Stop> {
    for (at, of) in all.iter().enumerate() {
        let db = format!("D{at}");
        let known = ask(process, json!({ "db": db, "table": of.table }), deadline)
            .await
            .map_err(|reason| Stop::Failed { file: None, reason })?;
        applied.add(of, known.iter().cloned());
        for file in of.files.iter().filter(|file| !known.contains(&file.name)) {
            let failed = |reason: String| Stop::Failed {
                file: Some(file.name.clone()),
                reason,
            };
            let path = file.path.clone();
            let sql = tokio::task::spawn_blocking(move || read_sql(&path).map(|sql| pieces(&sql)))
                .await
                .map_err(|err| failed(err.to_string()))?
                .map_err(failed)?;
            let work = json!({ "db": db, "table": of.table, "name": file.name, "sql": sql });
            let names = ask(process, work, deadline).await.map_err(failed)?;
            applied.add(of, names);
            *count += 1;
        }
    }
    Ok(())
}

/// One request to the module: the names it answers with.
async fn ask(
    process: &WorkerdProcess,
    work: serde_json::Value,
    deadline: Instant,
) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        names: Vec<String>,
        error: Option<String>,
    }
    let exchange = async {
        let stream = process
            .connect()
            .await
            .map_err(|err| process.not_connected(&err).message)?;
        let failed = |err: hyper::Error| process.failure(&err.to_string()).message;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(failed)?;
        let _connection = AbortOnDrop(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let mut request = Request::new(Full::new(Bytes::from(work.to_string())));
        *request.method_mut() = Method::POST;
        request
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("edger.local"));
        let response = sender.send_request(request).await.map_err(failed)?;
        let status = response.status();
        let body = response.into_body().collect().await.map_err(failed)?;
        let answer: Answer = serde_json::from_slice(&body.to_bytes())
            .map_err(|_| format!("workerd answered {status}"))?;
        match answer.error {
            Some(error) => Err(error),
            None => Ok(answer.names),
        }
    };
    tokio::time::timeout_at(deadline, exchange)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "it did not end within {} minutes",
                TIME_LIMIT.as_secs() / 60
            ))
        })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trimmed(sql: &str) -> Vec<&str> {
        statements(sql).into_iter().map(str::trim).collect()
    }

    #[test]
    fn a_statement_ends_where_sqlite_says() {
        let trigger = "CREATE TEMP TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET x = CASE WHEN 1 THEN 2 END; DELETE FROM c; END;";
        let whole = [
            "SELECT 1;",
            "INSERT INTO a VALUES ('a;b', \"c;d\", `e;f`, [g;h], 'it''s;');",
            "SELECT /* ; */ 1 -- ;\n + 1;",
            trigger,
            "EXPLAIN QUERY PLAN SELECT 1;",
            "CREATE TABLE trigger_like (x);",
            "SELECT 'é;', ação FROM ç;",
        ];
        assert_eq!(trimmed(&whole.join("\n")), whole);
        // What has no end is one, and SQLite has its say.
        for open in [
            "SELECT 2 -- no end",
            "SELECT 'a;",
            "CREATE TRIGGER t BEGIN SELECT 1;",
        ] {
            assert_eq!(trimmed(&format!("SELECT 1; {open}")), ["SELECT 1;", open]);
        }
        // Nothing to run, wherever it is.
        for nothing in ["", " \n", "/* ;", "-- ;", ";;", "/* a */;", "-- a\n ; -- b"] {
            assert_eq!(trimmed(nothing), [""; 0], "{nothing}");
            let around = format!("SELECT 1;{nothing}");
            assert_eq!(trimmed(&around), ["SELECT 1;"], "{nothing}");
        }
        assert_eq!(trimmed(";-- a\n;SELECT 1"), ["SELECT 1"]);
    }

    #[test]
    fn each_statement_goes_alone_and_only_too_many_are_joined() {
        assert_eq!(pieces("\u{feff}-- nothing"), [""; 0]);
        let sql = "INSERT INTO a VALUES (1);\nINSERT INTO a VALUES (1) RETURNING x;\nSELECT 1";
        assert_eq!(pieces(sql).concat(), sql);
        assert_eq!(pieces(sql).len(), 3);

        let line = "INSERT INTO a VALUES ('one; two');\n";
        assert_eq!(pieces(&line.repeat(MAX_RESULTS)).len(), MAX_RESULTS);
        // The ones with rows stay alone, in their place.
        let rows = "/* a */ SELECT 1;\nDELETE FROM a RETURNING x;\n";
        let half = line.repeat(MAX_RESULTS);
        let sql = format!("{half}{rows}{half}");
        let cut = pieces(&sql);
        assert!(cut.len() < 100, "{}", cut.len());
        assert!(cut.iter().all(|piece| piece.len() <= MAX_TEXT_BYTES));
        assert!(cut.contains(&"\n/* a */ SELECT 1;".to_owned()));
        assert!(cut.contains(&"\nDELETE FROM a RETURNING x;".to_owned()));
        let different: BTreeSet<_> = cut.iter().collect();
        assert_eq!(different.len(), cut.len());
        // Without the numbers, nothing is lost and nothing moves.
        let text = |piece: &String| match piece.strip_prefix("/* ") {
            Some(rest) => rest.split_once(" */ ").unwrap().1.to_owned(),
            None => piece.clone(),
        };
        assert_eq!(cut.iter().map(text).collect::<String>(), sql.trim_end());
    }

    #[test]
    fn the_wait_after_a_failure_grows_and_a_repair_ends_it() {
        let mut state = MigrationState::default();
        let short = Duration::from_millis(10);
        let waits: Vec<_> = (0..8).map(|_| state.fail(short).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(state.fail(Duration::from_secs(9)).as_secs(), 180);
        assert_eq!(state.refused().unwrap_err().code, WORKERD_MIGRATION_FAILED);
        state.renew();
        assert!(state.refused().is_ok());
        assert_eq!(state.fail(short), RETRY_MIN);
    }

    #[test]
    fn a_note_knows_only_its_database_and_its_table() {
        let of = |id: &str, table: &str, names: &[&str]| Migrations {
            binding: "DB".into(),
            database_id: id.into(),
            table: table.into(),
            files: names
                .iter()
                .map(|name| MigrationFile {
                    name: name.to_string(),
                    path: PathBuf::new(),
                })
                .collect(),
        };
        let mut applied = Applied::default();
        applied.add(&of("a", "t", &[]), ["1.sql".into(), "2.sql".into()]);
        let applied = Applied::parse(&applied.render());
        assert!(applied.has(&[of("a", "t", &["1.sql"]), of("b", "t", &[])]));
        for missing in [
            of("a", "t", &["1.sql", "3.sql"]),
            of("a", "u", &["1.sql"]),
            of("b", "t", &["1.sql"]),
        ] {
            assert!(!applied.has(&[missing]));
        }
        let some = of("a", "t", &["0.sql", "1.sql", "2.sql", "3.sql"]);
        assert_eq!(applied.missing(&some), ["0.sql", "3.sql"]);
        assert_eq!(Applied::parse(b"{\"a\":"), Applied::default());
    }
}
