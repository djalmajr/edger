//! (EDG-221) Deployment history per app: who, how and when each publish,
//! default switch and removal happened.
//!
//! One SQLite file at `<first worker root>/.edger/deployments.db`, made at the
//! FIRST recorded change, not at boot: an instance that only serves traffic
//! never creates it. The file follows the rules of the vault and of the
//! registry ([`crate::state_file`]): one connection, every operation compares
//! `dev`/`ino` of the path with the file of the connection before it starts,
//! under the lock, outside any transaction; a replaced or unreadable file is
//! an error, never a silent restart, and nothing is ever created over a path
//! that already holds another file. Nothing of it runs on a thread of the
//! runtime: every operation goes through one blocking turn that carries the
//! leadership change permit, as [`crate::sqlite_store`] does.
//!
//! A row is written ONLY for a change that succeeded, from inside the handler
//! (the leader permit of the route covers it). A failure here never fails or
//! undoes the change: the caller logs one `warn` and moves on — the history is
//! a record, not part of the transaction that moved the app.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use edger_core::ApiKeyPrincipal;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::state_file::{check_alone, FileId, ReplaceLog};

/// Rows kept per app; the oldest are deleted in the same transaction that
/// inserts (the cap is per app, never shared between apps).
pub(crate) const RETAINED_ROWS_PER_APP: i64 = 500;

/// Longest install note the store accepts, after trimming (EDG-221).
pub(crate) const MAX_NOTE_CHARS: usize = 200;

/// (EDG-221 F1) The ONE rule for what breaks the "one line" promise: the
/// Unicode controls (`Cc`), the invisible direction and format characters
/// and the line and paragraph separators (`Zl`/`Zp`). U+200C and U+200D
/// stay allowed: they join emoji and letters of some languages. The note
/// validator refuses these characters and `edger admin` prints cells
/// through the same rule, so a stored note and a printed row of a table
/// never disagree about what one line is.
pub(crate) fn breaks_one_line(ch: char) -> bool {
    match ch {
        // The joiners are letters and emoji parts, not invisible breaks.
        '\u{200C}' | '\u{200D}' => false,
        '\u{00AD}'
        | '\u{061C}'
        | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{2028}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0000}'..='\u{E007F}' => true,
        control => control.is_control(),
    }
}

/// Longest a store turn waits for the file lock of SQLite before answering
/// unavailable.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Why a row of history is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeployAction {
    /// A version was published by an install.
    Published,
    /// The default of the app moved to another version.
    Switched,
    /// A version was removed from the installation.
    Removed,
}

impl DeployAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Switched => "switched",
            Self::Removed => "removed",
        }
    }
}

/// Who made the change, at the moment it happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActorKind {
    /// A person: a console session of a user, or an OIDC identity.
    User,
    /// An API key.
    Key,
    /// The root: the token or the root account of the console.
    Root,
}

impl ActorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Key => "key",
            Self::Root => "root",
        }
    }
}

/// One change to record. Owned strings: one row per operation, never a hot
/// path worth borrowing over.
#[derive(Clone, Debug)]
pub(crate) struct DeploymentRecord {
    pub(crate) app: String,
    pub(crate) version: Option<String>,
    pub(crate) previous_default: Option<String>,
    pub(crate) default: Option<String>,
    pub(crate) action: DeployAction,
    pub(crate) actor_kind: ActorKind,
    pub(crate) actor_name: String,
    /// The number of the key that made the change, for a `key` actor: the
    /// name alone does not identify a key (`api_keys.rs:95` has no UNIQUE on
    /// `name`), and a renamed key would lose its own history.
    pub(crate) actor_key_id: Option<i64>,
    /// `console` (a console session), `mcp` (the MCP self-dispatch) or `api`.
    pub(crate) via: String,
    pub(crate) note: Option<String>,
}

/// One row as read back. `at` is RFC 3339 UTC; `installed` is decided by the
/// route against the index, not stored.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordedDeployment {
    pub(crate) id: i64,
    pub(crate) version: Option<String>,
    #[serde(rename = "previousDefault")]
    pub(crate) previous_default: Option<String>,
    #[serde(rename = "default")]
    pub(crate) default: Option<String>,
    pub(crate) action: String,
    pub(crate) at: String,
    pub(crate) actor: RecordedActor,
    pub(crate) via: String,
    pub(crate) note: Option<String>,
    /// Whether this version is still in the installation. Decided by the
    /// route against the index, never stored: a removed version answers
    /// `false` while its row stays.
    pub(crate) installed: bool,
    /// The key number of a `key` actor, for [`hide_names_from_keys`]; never
    /// leaves the process.
    #[serde(skip)]
    pub(crate) key_id: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct RecordedActor {
    pub(crate) kind: String,
    pub(crate) name: Option<String>,
}

/// The row that put the version of an app that answers now in its place.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct LiveDeployment {
    pub(crate) app: String,
    #[serde(flatten)]
    pub(crate) row: RecordedDeployment,
}

/// The store could not be used: the caller answers `DEPLOYMENTS_UNAVAILABLE`
/// (read) or logs one `warn` (write). The reason is one fixed word for the
/// log; a path or a cause never travels into an answer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoreFailure {
    pub(crate) reason: &'static str,
}

impl StoreFailure {
    fn busy() -> Self {
        Self { reason: "busy" }
    }
    fn io() -> Self {
        Self { reason: "io" }
    }
    fn replaced() -> Self {
        Self { reason: "replaced" }
    }
}

/// What the connection of this process has open. `Never` means nothing was
/// written yet: a read there looks at the path once and answers the empty
/// history without holding anything open.
enum Opened {
    Never,
    Open { conn: Connection, id: FileId },
}

/// The file, followed at its path like the vault
/// ([`crate::app_secrets_file`]): the check runs before each operation, with
/// the state locked, never inside a transaction. Unlike the vault, this store
/// creates its file, once, at the first write.
struct Followed {
    path: PathBuf,
    log: ReplaceLog,
    opened: Opened,
}

impl Followed {
    fn file_of(path: &Path) -> Option<FileId> {
        FileId::of(&std::fs::symlink_metadata(path).ok()?)
    }

    /// The connection to work with, having checked (or made) the file.
    /// `Ok(None)` is the no-file answer of a read: this installation has no
    /// history at all. An error leaves the previous connection as it was;
    /// the next operation tries again.
    fn connect(&mut self, create: bool) -> Result<Option<&mut Connection>, StoreFailure> {
        enum Step {
            InPlace,
            Open,
            Create,
            NoFile,
        }
        let step = match &self.opened {
            Opened::Open { id, .. } => {
                if Self::file_of(&self.path) == Some(*id) {
                    Step::InPlace
                } else {
                    Step::Open
                }
            }
            Opened::Never => match Self::file_of(&self.path) {
                Some(_) => Step::Open,
                None if create => Step::Create,
                None => Step::NoFile,
            },
        };
        match step {
            Step::InPlace => self.log.in_place(),
            Step::Open => match self.open_existing() {
                Ok((conn, id)) => {
                    self.opened = Opened::Open { conn, id };
                    self.log.replaced();
                }
                Err(reason) => {
                    self.log.refused(Self::file_of(&self.path), &reason);
                    return Err(StoreFailure::replaced());
                }
            },
            Step::Create => match create_file(&self.path) {
                Ok((conn, id)) => self.opened = Opened::Open { conn, id },
                Err(_) => return Err(StoreFailure::io()),
            },
            Step::NoFile => return Ok(None),
        }
        match &mut self.opened {
            Opened::Open { conn, .. } => Ok(Some(conn)),
            Opened::Never => Err(StoreFailure::io()),
        }
    }

    /// Reopen after a replacement: the file must pass every check of the
    /// vault (a regular file alone, the table of the store, mode 0600).
    fn open_existing(&self) -> Result<(Connection, FileId), String> {
        let metadata = std::fs::symlink_metadata(&self.path).map_err(text)?;
        if !metadata.is_file() {
            return Err("the path is not a regular file".into());
        }
        let id = FileId::of(&metadata).ok_or("the file has no identity")?;
        check_alone(&self.path)?;
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(text)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(text)?;
        check_table(&conn)?;
        make_private(&self.path)?;
        if Self::file_of(&self.path) != Some(id) {
            return Err("the file was replaced again".into());
        }
        Ok((conn, id))
    }
}

/// The store. Cheap to share through an `Arc`; attached once at boot.
pub struct DeploymentStore {
    followed: Mutex<Followed>,
}

impl DeploymentStore {
    /// No IO: the file is opened, and made, by the first operation that needs
    /// it. `path` is where the file of this installation lives.
    pub fn new_at(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            followed: Mutex::new(Followed {
                path,
                log: ReplaceLog::new("deployments store"),
                opened: Opened::Never,
            }),
        })
    }

    pub fn path(&self) -> PathBuf {
        lock(&self.followed).path.clone()
    }

    /// Where the refusal of a replaced file stands, for the tests.
    #[cfg(test)]
    pub(crate) fn refusal(&self) -> String {
        lock(&self.followed).log.reason().to_string()
    }

    /// Record one change. The insert and the per-app prune run in ONE
    /// transaction: a row is visible with the cap already applied, or not at
    /// all.
    pub(crate) async fn record(
        self: &Arc<Self>,
        record: DeploymentRecord,
    ) -> Result<(), StoreFailure> {
        self.turn(true, move |conn| {
            let transaction = conn.transaction().map_err(|_| StoreFailure::busy())?;
            transaction
                .execute(
                    "INSERT INTO deployments (app, version, previous_default, default_version, \
                     action, actor_kind, actor_name, actor_key_id, via, note, at_seconds) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        record.app,
                        record.version,
                        record.previous_default,
                        record.default,
                        record.action.as_str(),
                        record.actor_kind.as_str(),
                        record.actor_name,
                        record.actor_key_id,
                        record.via,
                        record.note,
                        now_seconds(),
                    ],
                )
                .map_err(|_| StoreFailure::busy())?;
            // The cap is per app: what another app holds does not count here.
            transaction
                .execute(
                    "DELETE FROM deployments WHERE app = ?1 AND id NOT IN \
                     (SELECT id FROM deployments WHERE app = ?1 ORDER BY id DESC LIMIT ?2)",
                    params![record.app, RETAINED_ROWS_PER_APP],
                )
                .map_err(|_| StoreFailure::busy())?;
            transaction.commit().map_err(|_| StoreFailure::busy())
        })
        .await
        .map(|_| ())
    }

    /// One page of the history of one app, newest first, strictly older than
    /// `before` when it is given. `Ok(None)` is the no-file answer: the store
    /// of this installation has no history at all. The route asks for one row
    /// more than it shows, so `next` names a cursor only when an older row
    /// really exists.
    pub(crate) async fn page(
        self: &Arc<Self>,
        app: &str,
        limit: u32,
        before: Option<i64>,
    ) -> Result<Option<Vec<RecordedDeployment>>, StoreFailure> {
        let app = app.to_string();
        self.turn(false, move |conn| {
            let mut statement = conn
                .prepare(
                    "SELECT id, version, previous_default, default_version, action, \
                     actor_kind, actor_name, via, note, at_seconds, actor_key_id \
                     FROM deployments WHERE app = ?1 AND (?3 IS NULL OR id < ?3) \
                     ORDER BY id DESC LIMIT ?2",
                )
                .map_err(|_| StoreFailure::busy())?;
            let rows = statement
                .query_map(params![app, limit as i64, before], row_of)
                .map_err(|_| StoreFailure::busy())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| StoreFailure::busy())?;
            Ok(rows)
        })
        .await
    }

    /// For each `(app, version that answers now)`, the newest row that made
    /// that version the default. An app whose default is from before the
    /// history has none and is left out. One turn for all the apps.
    pub(crate) async fn live(
        self: &Arc<Self>,
        defaults: Vec<(String, String)>,
    ) -> Result<Vec<LiveDeployment>, StoreFailure> {
        let found = self
            .turn(false, move |conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT id, version, previous_default, default_version, action, \
                         actor_kind, actor_name, via, note, at_seconds, actor_key_id \
                         FROM deployments WHERE app = ?1 AND default_version = ?2 \
                         AND previous_default IS NOT ?2 ORDER BY id DESC LIMIT 1",
                    )
                    .map_err(|_| StoreFailure::busy())?;
                let mut live = Vec::new();
                for (app, version) in defaults {
                    let row = statement
                        .query_row(params![app, version], row_of)
                        .optional()
                        .map_err(|_| StoreFailure::busy())?;
                    live.extend(row.map(|row| LiveDeployment { app, row }));
                }
                Ok(live)
            })
            .await?;
        Ok(found.unwrap_or_default())
    }

    /// Versions of the app that have ANY row, from the WHOLE file, not from
    /// the page: what the route shows as recorded does not depend on where
    /// the cursor is, and a version touched by a switch or a removal is as
    /// recorded as one with a publish.
    pub(crate) async fn recorded_versions(
        self: &Arc<Self>,
        app: &str,
    ) -> Result<Vec<String>, StoreFailure> {
        let app = app.to_string();
        let found = self
            .turn(false, move |conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT DISTINCT version FROM deployments \
                     WHERE app = ?1 AND version IS NOT NULL",
                    )
                    .map_err(|_| StoreFailure::busy())?;
                let versions = statement
                    .query_map(params![app], |row| row.get::<_, String>(0))
                    .map_err(|_| StoreFailure::busy())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| StoreFailure::busy())?;
                Ok(versions)
            })
            .await?;
        Ok(found.unwrap_or_default())
    }

    /// Whether the app has ANY row: what tells a removed app with a history
    /// (the route answers it) from an unknown one (404).
    pub(crate) async fn has_rows(self: &Arc<Self>, app: &str) -> Result<bool, StoreFailure> {
        let app = app.to_string();
        let found = self
            .turn(false, move |conn| {
                let found: bool = conn
                    .query_row(
                        "SELECT EXISTS (SELECT 1 FROM deployments WHERE app = ?1)",
                        params![app],
                        |row| row.get(0),
                    )
                    .map_err(|_| StoreFailure::busy())?;
                Ok(found)
            })
            .await?;
        Ok(found.unwrap_or(false))
    }

    /// One blocking turn over the connection, with the state locked for its
    /// whole length: two writers never share the connection, and the busy
    /// timeout is the only waiting. The same rule as `sqlite_store`
    /// (EDG-156): nothing of this runs on a thread of the runtime, and the
    /// permit of the change that started the write travels into the blocking
    /// task, so the leader lock cannot leave while the disk still changes.
    async fn turn<T: Send + 'static>(
        self: &Arc<Self>,
        create: bool,
        work: impl FnOnce(&mut Connection) -> Result<T, StoreFailure> + Send + 'static,
    ) -> Result<Option<T>, StoreFailure> {
        let store = Arc::clone(self);
        // The permit is taken HERE, in the request's task: the task-local does
        // not cross into the blocking thread by itself, so it travels by
        // value — the same move `sqlite_store` makes (EDG-156/EDG-160).
        let change = crate::leadership::current_change();
        tokio::task::spawn_blocking(move || {
            let _change = change;
            let mut state = store
                .followed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match state.connect(create)? {
                Some(conn) => work(conn).map(Some),
                None => Ok(None),
            }
        })
        .await
        .map_err(|_| StoreFailure::io())?
    }
}

fn lock<T>(cell: &Mutex<T>) -> MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Make the file of the store: the `.edger` directory, the file 0600, one
/// table. The directory is 0700 only when THIS code makes it (as
/// `leadership` does): one that already exists keeps its mode, because its
/// group may be the one of the volume.
fn create_file(path: &Path) -> Result<(Connection, FileId), String> {
    let directory = path
        .parent()
        .ok_or_else(|| "the path has no directory".to_string())?;
    make_dir(directory)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(text)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(text)?;
    create_table(&conn).map_err(text)?;
    make_private(path)?;
    let id = Followed::file_of(path).ok_or("the file has no identity")?;
    Ok((conn, id))
}

#[cfg(unix)]
fn make_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(text)
}

#[cfg(not(unix))]
fn make_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(text)
}

fn create_table(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS deployments (
             id INTEGER PRIMARY KEY,
             app TEXT NOT NULL,
             version TEXT,
             previous_default TEXT,
             default_version TEXT,
             action TEXT NOT NULL,
             actor_kind TEXT NOT NULL,
             actor_name TEXT NOT NULL,
             actor_key_id INTEGER,
             via TEXT NOT NULL,
             note TEXT,
             at_seconds INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS deployments_app_idx ON deployments (app, id);",
    )
    .map_err(text)
}

/// Every column of the table, as `pragma_table_info` names them, the rowid
/// `id` included; a file that does not have them complete is not the history
/// of an EdgeR.
const COLUMNS: [&str; 12] = [
    "id",
    "app",
    "version",
    "previous_default",
    "default_version",
    "action",
    "actor_kind",
    "actor_name",
    "actor_key_id",
    "via",
    "note",
    "at_seconds",
];

fn check_table(conn: &Connection) -> Result<(), String> {
    let mut statement = conn
        .prepare("SELECT name FROM pragma_table_info('deployments')")
        .map_err(text)?;
    let found = statement
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<Result<Vec<String>, _>>)
        .map_err(text)?;
    let complete = found.len() == COLUMNS.len()
        && COLUMNS
            .iter()
            .all(|name| found.iter().any(|there| there == name));
    if complete {
        Ok(())
    } else {
        Err("it does not have the table of the deployments store".into())
    }
}

fn row_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecordedDeployment> {
    let seconds = row.get::<_, i64>(9)?;
    Ok(RecordedDeployment {
        id: row.get(0)?,
        version: row.get(1)?,
        previous_default: row.get(2)?,
        default: row.get(3)?,
        action: row.get(4)?,
        at: rfc3339(seconds),
        actor: RecordedActor {
            kind: row.get(5)?,
            name: Some(row.get(6)?),
        },
        via: row.get(7)?,
        note: row.get(8)?,
        installed: false,
        key_id: row.get(10)?,
    })
}

/// RFC 3339 UTC of an epoch second; a value the calendar cannot name is
/// answered as the epoch itself, never as a panic.
fn rfc3339(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds)
        .unwrap_or_else(|_| jiff::Timestamp::from_second(0).expect("the epoch always represents"))
        .to_string()
}

fn now_seconds() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(unix)]
fn make_private(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode =
        || std::fs::symlink_metadata(path).map(|metadata| metadata.permissions().mode() & 0o7777);
    if mode().map_err(text)? != 0o600 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(text)?;
        if mode().map_err(text)? != 0o600 {
            return Err("its mode is not 0600".into());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// The `key_prefix` of an OIDC principal (`oidc.rs:255`); change the two
/// together.
const OIDC_KEY_PREFIX: &str = "oidc";

/// The MCP self-dispatch (`mcp_http`) puts this marker on the request before
/// the oneshot. An outside request cannot carry it: extensions only exist
/// inside the process, so the channel is the truth and no header can forge
/// it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct McpDispatch;

/// Extractor carrying only the presence of the marker. Who the caller is
/// (session, key, root) comes from the authenticated principal; the marker
/// only tells the two channels of a non-session caller apart: `mcp` and
/// `api`.
pub(crate) struct ViaMarker(pub bool);

impl<S: Send + Sync> FromRequestParts<S> for ViaMarker {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(parts.extensions.get::<McpDispatch>().is_some()))
    }
}

/// Who made the change. `session` says the credential of the request was a
/// console session (its token starts with `SESSION_PREFIX` — the route
/// settled it from the header, because the principal alone cannot say it:
/// the root of the console carries the synthetic principal of the root, the
/// same the root token has). A session of root stays `root` with the account
/// name; a session of a user and an OIDC identity are `user` — people;
/// anything else that authenticated is a key.
pub(crate) fn actor_of(principal: &ApiKeyPrincipal, session: bool) -> ActorKind {
    if session || principal.key_prefix == OIDC_KEY_PREFIX {
        if principal.is_root {
            ActorKind::Root
        } else {
            ActorKind::User
        }
    } else if principal.is_root {
        ActorKind::Root
    } else {
        ActorKind::Key
    }
}

/// The channel of a write: the mark of the MCP self-dispatch first, then a
/// session (the console), then the plain API. The session is known by its
/// credential, not by the principal: a root session and the root token share
/// the principal, and the account that publishes the most must not be
/// recorded as `api`.
pub(crate) fn via_of(session: bool, mcp: bool) -> &'static str {
    if mcp {
        "mcp"
    } else if session {
        "console"
    } else {
        "api"
    }
}

/// The history is for the people operating the console: a session (of any
/// account, root included), an OIDC identity and the root credential see
/// every actor name. An API-key reader only sees its OWN key (by its number:
/// `name` is not unique in `api_keys` — `api_keys.rs:95`, the UNIQUE is the
/// hash — and a renamed key keeps its rows), as the vault never shows a
/// value to a route.
pub(crate) fn hide_names_from_keys<'a>(
    reader: &ApiKeyPrincipal,
    reader_is_session: bool,
    rows: impl IntoIterator<Item = &'a mut RecordedDeployment>,
) {
    if reader.is_root || reader_is_session || reader.key_prefix == OIDC_KEY_PREFIX {
        return;
    }
    for row in rows {
        let own = row.actor.kind == "key" && row.key_id == Some(reader.id as i64);
        if !own {
            row.actor.name = None;
        }
    }
}
