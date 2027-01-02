//! Copies of the data of one app on workerd, with the app running (EDG-163).
//!
//! `<state root>/.edger/workerd-backups/<key>/<date>/` has the same tree as the
//! data folder, so to restore is to put a copy of it in the place of that folder
//! (EDG-212). What the app had goes to `before-<date>`, next to the copies: it is
//! restored in the same way, and only a person deletes it.
//!
//! The app is stopped only while it is noted what there is at one instant: a
//! link to each file and a read transaction in each database. The copy then
//! reads those, and the app goes on. A file of R2 or KV is never written again
//! after it is in place (workerd puts another one there), so a link keeps what it
//! was; a transaction does the same for a database, whose log only grows until the
//! copy ends. A Durable Object has a database of its own and there may be
//! thousands: each one is copied at an instant of its own, after that, and its
//! alarm goes with it (`Alarms`).
//!
//! Before a copy takes its name, `check` compares it with its own index. One that
//! does not agree is thrown away, made once more, and then refused.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, DirEntryExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use edger_isolation::workerd::workerd_tree_bytes;
use rusqlite::{ffi, Connection, OpenFlags, OptionalExtension};

mod check;

const BACKUPS_DIR: &str = "workerd-backups";
/// Copies kept for each app, of each kind.
pub(crate) const KEEP: usize = 3;
/// Left free besides the size of the data.
const SPARE_BYTES: u64 = 32 * 1024 * 1024;
/// A process that gives no answer in 5 s is killed.
const STILL_LIMIT: Duration = Duration::from_secs(3);
/// Written between two waits for the disk. With all of a large copy left for the
/// end, each commit of the app would wait for the whole of it.
const FLUSH_BYTES: u64 = 16 * 1024 * 1024;
/// Pages between two looks at whether to go on.
const STEP_PAGES: i32 = 2048;
/// How many times a copy is made, when it does not agree with its own index.
const TRIES: usize = 2;
/// A copy that is not complete.
const STAGING: &str = ".new-";
/// What takes the place of the data and, right after, the data that left.
const SWAP: &str = ".swap-";
/// In the folder that is going to take the place of the data, with the name of that
/// folder. After the exchange, the one with the name `.swap-` does not have it.
const READY: &str = ".edger-ready";
/// The data that a restore replaced.
const BEFORE: &str = "before-";
/// (EDG-211) A copy that EdgeR made by itself.
const SCHEDULED: &str = "scheduled-";

/// Each kind has its own number of copies, so that the schedule never deletes a copy that
/// somebody asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopyKind {
    Asked,
    Scheduled,
}

impl CopyKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Asked => "",
            Self::Scheduled => SCHEDULED,
        }
    }
}

/// The kind and the time that the name of a copy tells; `None` for another name,
/// which somebody gave.
fn copy_of_name(name: &str) -> Option<(CopyKind, jiff::Timestamp)> {
    let (kind, time) = match name.strip_prefix(SCHEDULED) {
        Some(time) => (CopyKind::Scheduled, time),
        None => (CopyKind::Asked, name),
    };
    let time = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S%fZ", time).ok()?;
    let time = jiff::tz::TimeZone::UTC.to_timestamp(time).ok()?;
    Some((kind, time))
}

#[derive(Debug)]
pub(crate) enum CopyError {
    NoSpace,
    /// The files at one instant were not all noted in time.
    Busy,
    /// This EdgeR is ending.
    Stopped,
    /// The copy does not agree with itself: the file, and why.
    Unsound(PathBuf, &'static str),
    Io(io::Error),
    Database(rusqlite::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSpace => formatter.write_str("no room for the copy"),
            Self::Busy => formatter.write_str("the data were not still in time"),
            Self::Stopped => formatter.write_str("EdgeR is ending"),
            Self::Unsound(file, why) => {
                write!(
                    formatter,
                    "the copy is not whole: {}: {why}",
                    file.display()
                )
            }
            Self::Io(err) => err.fmt(formatter),
            Self::Database(err) => err.fmt(formatter),
        }
    }
}

impl From<io::Error> for CopyError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rusqlite::Error> for CopyError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Database(err)
    }
}

/// A complete copy.
#[derive(Debug)]
pub(crate) struct DataCopy {
    pub name: String,
    pub bytes: u64,
    /// How long the app was stopped.
    pub still: Duration,
}

/// Data that can be restored.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Kept {
    pub name: String,
    pub bytes: u64,
    /// The data that a restore replaced, and not a copy.
    pub replaced: bool,
}

/// A folder on the disk that can take the place of the data of the app. After the
/// exchange it has the data that left, so it only goes away through [`settle`],
/// whatever ends the restore.
#[derive(Debug)]
pub(crate) struct Ready {
    /// Empty when it was settled.
    folder: PathBuf,
    pub bytes: u64,
}

impl Ready {
    pub(crate) fn path(&self) -> &Path {
        &self.folder
    }

    /// The end of the restore: the name that the data that left got, or `None` when
    /// the app had nothing or the exchange was not made.
    pub(crate) fn settle(mut self) -> io::Result<Option<String>> {
        settle(&std::mem::take(&mut self.folder))
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        if !self.folder.as_os_str().is_empty() {
            if let Err(error) = settle(&self.folder) {
                tracing::warn!(%error, "what a restore left is looked at again at the next copy or start");
            }
        }
    }
}

/// The copies of one app, next to the folder of its data.
pub(crate) struct Copies {
    directory: PathBuf,
    /// (EDG-236) How many of the scheduled ones stay.
    scheduled: usize,
    /// What the volume of a directory still takes.
    free_bytes: fn(&Path) -> io::Result<u64>,
}

fn free_bytes(directory: &Path) -> io::Result<u64> {
    let space = rustix::fs::statvfs(directory)?;
    Ok(space.f_bavail.saturating_mul(space.f_frsize))
}

/// A file, by its number, which says whether it is still the same.
struct File {
    number: u64,
    /// 0 until the file is kept.
    bytes: u64,
}

/// The files of the app at one instant.
#[derive(Default)]
struct Instantaneous {
    directories: BTreeSet<PathBuf>,
    files: BTreeMap<PathBuf, File>,
    databases: BTreeSet<PathBuf>,
}

/// What is kept of that instant.
struct Noted {
    instant: Instantaneous,
    /// Of each database, but the ones of the Durable Objects.
    snapshots: Vec<(PathBuf, Snapshot)>,
    /// How long the app was stopped.
    still: Duration,
}

/// What a walk of `root` finds, all relative to it.
fn look(root: &Path) -> io::Result<Instantaneous> {
    let mut found = Instantaneous::default();
    let mut pending = vec![PathBuf::new()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(root.join(&directory)) {
            // Gone since it was listed, with the app running.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let path = directory.join(&name);
            let kind = entry.file_type()?;
            let text = name.to_string_lossy();
            if kind.is_dir() {
                pending.push(path);
            } else if !kind.is_file()
                // Of EdgeR, which writes them again.
                || (directory.as_os_str().is_empty() && text.starts_with(".edger-"))
                // Of a database: the copy of it has what they have.
                || text.ends_with(".sqlite-wal")
                || text.ends_with(".sqlite-shm")
            {
            } else if text.ends_with(".sqlite") {
                found.databases.insert(path);
            } else {
                let number = entry.ino();
                found.files.insert(path, File { number, bytes: 0 });
            }
        }
        found.directories.insert(directory);
    }
    Ok(found)
}

/// `app-<class>/<id>.sqlite`: `app` is the name that EdgeR gives to every app.
/// The alarms (`metadata.sqlite`) are of the whole class.
fn is_one_object(database: &Path) -> bool {
    database
        .parent()
        .is_some_and(|class| class.to_string_lossy().starts_with("app-"))
        && database
            .file_name()
            .is_some_and(|name| name != "metadata.sqlite")
}

/// Puts on the disk what the copy wrote so far, now and then.
struct Flush {
    volume: fs::File,
    waiting: u64,
}

impl Flush {
    fn wrote(&mut self, bytes: u64) -> io::Result<()> {
        self.waiting += bytes;
        if self.waiting < FLUSH_BYTES {
            return Ok(());
        }
        self.now()
    }

    fn now(&mut self) -> io::Result<()> {
        self.waiting = 0;
        #[cfg(target_os = "linux")]
        rustix::fs::syncfs(&self.volume)?;
        #[cfg(not(target_os = "linux"))]
        rustix::fs::sync();
        Ok(())
    }
}

/// A database as it is now, for as long as this lives. It writes nothing, so
/// workerd does not notice it.
struct Snapshot(Connection);

impl Snapshot {
    fn open(path: &Path) -> rusqlite::Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let database = Connection::open_with_flags(path, flags)?;
        database.busy_timeout(Duration::from_millis(200))?;
        database.execute_batch("BEGIN")?;
        // The first read is what fixes the instant.
        database.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
        Ok(Self(database))
    }

    /// Page by page, so nothing changes, not even the number of a row.
    fn copy_to(
        &self,
        path: &Path,
        flush: &mut Flush,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), CopyError> {
        let copy = Connection::open(path)?;
        // The whole copy goes to the disk at the end, or is thrown away.
        copy.execute_batch("PRAGMA synchronous = OFF")?;
        let page: i64 = self.0.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let step_bytes = u64::try_from(page).unwrap_or(4096) * STEP_PAGES as u64;
        let mut flushed = Ok(());
        // SAFETY: both connections outlive the backup, which is finished on every
        // way out of the loop, and only this thread uses them.
        let result = unsafe {
            let main = c"main".as_ptr();
            let backup = ffi::sqlite3_backup_init(copy.handle(), main, self.0.handle(), main);
            if backup.is_null() {
                ffi::sqlite3_errcode(copy.handle())
            } else {
                loop {
                    let step = ffi::sqlite3_backup_step(backup, STEP_PAGES);
                    if step == ffi::SQLITE_OK {
                        flushed = flush.wrote(step_bytes);
                    }
                    if step != ffi::SQLITE_OK || flushed.is_err() || stop() {
                        let _ = ffi::sqlite3_backup_finish(backup);
                        break step;
                    }
                }
            }
        };
        flushed?;
        match result {
            ffi::SQLITE_DONE => copy.close().map_err(|(_, err)| err.into()),
            ffi::SQLITE_OK => Err(CopyError::Stopped),
            code => Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into()),
        }
    }
}

/// The files of the app, kept until they are copied: a link to each one, named
/// by its number. The number is of the file that the link HAS, and not of the one
/// that a walk saw at that path: the app may put another one there in between, and
/// the number of the first is then free for a third (ext4 gives it at once). While
/// the link exists, no other file gets its number.
struct Links {
    directory: PathBuf,
    /// By its number, where each file was and its size. In memory: the app is
    /// stopped while this is asked for each file.
    kept: HashMap<u64, (PathBuf, u64)>,
}

impl Links {
    fn of(&self, number: u64) -> PathBuf {
        self.directory.join(number.to_string())
    }

    /// Keep the file that is now at `path` of `data`, and say what it is.
    fn keep(&mut self, data: &Path, path: &Path) -> io::Result<File> {
        let new = self.directory.join("new");
        fs::hard_link(data.join(path), &new)?;
        let found = fs::symlink_metadata(&new)?;
        let (number, bytes) = (found.ino(), found.len());
        let known = self.kept.insert(number, (path.to_owned(), bytes));
        // Two links to one file: a rename would leave both.
        if known.is_some() {
            fs::remove_file(new)?;
        } else {
            fs::rename(new, self.of(number))?;
        }
        Ok(File { number, bytes })
    }

    /// The size of a file that is kept already. One that was somewhere else then
    /// may have been incomplete.
    fn known(&self, path: &Path, number: u64) -> Option<u64> {
        let (place, bytes) = self.kept.get(&number)?;
        (place == path).then_some(*bytes)
    }
}

/// The alarms of the Durable Objects. workerd reads, when it starts, the list of
/// each class (`metadata.sqlite`), and the object has the time as well. The object
/// is copied after the list, so the copy could have one with an alarm that the
/// list does not have, and it would not ring until a visit opened the object. workerd takes one that rings too
/// early, or for nothing, as it does after a power cut.
struct Alarms<'a> {
    copy: &'a Path,
    of_class: BTreeMap<PathBuf, Vec<(String, i64)>>,
}

impl Alarms<'_> {
    /// Look at the copy of one object.
    fn note(&mut self, object: &Path) -> rusqlite::Result<()> {
        let (Some(class), Some(id)) = (object.parent(), object.file_stem()) else {
            return Ok(());
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let database = Connection::open_with_flags(self.copy.join(object), flags)?;
        if !database.table_exists(None, "_cf_METADATA")? {
            return Ok(());
        }
        let time = "SELECT value FROM _cf_METADATA WHERE key = 1 AND value IS NOT NULL";
        let time = database.query_row(time, [], |row| row.get(0)).optional()?;
        if let Some(time) = time {
            let alarms = self.of_class.entry(class.to_path_buf()).or_default();
            alarms.push((id.to_string_lossy().into_owned(), time));
        }
        Ok(())
    }

    /// No alarm of an object is missing in the list, or later there.
    fn write(self) -> rusqlite::Result<()> {
        for (class, alarms) in self.of_class {
            let mut list = Connection::open(self.copy.join(class).join("metadata.sqlite"))?;
            let list = list.transaction()?;
            // As workerd makes it, for a class that had no alarm yet.
            list.execute_batch(
                "
    CREATE TABLE IF NOT EXISTS _cf_ALARM (
      actor_id TEXT PRIMARY KEY,
      scheduled_time INTEGER,
      actor_name TEXT
    ) WITHOUT ROWID;
  ",
            )?;
            for (id, time) in alarms {
                list.execute(
                    "INSERT INTO _cf_ALARM (actor_id, scheduled_time) VALUES (?1, ?2)
                     ON CONFLICT DO UPDATE SET scheduled_time = min(scheduled_time, ?2)",
                    (id, time),
                )?;
            }
            list.commit()?;
        }
        Ok(())
    }
}

/// The directories in `parent`, which may not exist. A link is not one.
fn directories(parent: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(parent) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Of the copies of one app that were interrupted: only one runs at a time.
fn clear_unfinished_in(copies: &Path) -> io::Result<()> {
    for directory in directories(copies)? {
        let name = directory.file_name().unwrap_or_default();
        let name = name.to_string_lossy();
        if name.starts_with(STAGING) {
            fs::remove_dir_all(directory)?;
        } else if name.starts_with(SWAP) {
            settle(&directory)?;
        }
    }
    Ok(())
}

/// The end of a restore, or of one that was cut: the folder has what was going to
/// take the place of the data, or the data that left. Says the name that these got.
fn settle(folder: &Path) -> io::Result<Option<String>> {
    let own = folder.file_name().unwrap_or_default();
    let never_used = match fs::read(folder.join(READY)) {
        Ok(name) => name == own.as_encoded_bytes(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    let found = look(folder)?;
    if never_used || (found.files.is_empty() && found.databases.is_empty()) {
        fs::remove_dir_all(folder)?;
        return Ok(None);
    }
    let copies = folder.parent().unwrap_or(folder);
    let name = free_name(copies, BEFORE);
    fs::rename(folder, copies.join(&name))?;
    fs::File::open(copies)?.sync_all()?;
    Ok(Some(name))
}

/// The time now after `prefix`, or the first millisecond after it that no other one
/// has. Every name has the same length, so they have the order of the times.
fn free_name(copies: &Path, prefix: &str) -> String {
    let mut time = jiff::Timestamp::now();
    loop {
        let name = format!("{prefix}{}", time.strftime("%Y%m%dT%H%M%S%3fZ"));
        if !copies.join(&name).exists() {
            return name;
        }
        time += jiff::SignedDuration::from_millis(1);
    }
}

/// Open the database, which takes what is only in its log, and look at each page.
fn check_database(copy: &Path, path: &Path) -> Result<(), CopyError> {
    let damaged = || CopyError::Unsound(path.to_path_buf(), "the database is damaged");
    let looked = Connection::open_with_flags(copy.join(path), OpenFlags::SQLITE_OPEN_READ_WRITE)
        .and_then(|database| {
            let state = database.query_row("PRAGMA quick_check(1)", [], |row| row.get(0));
            database.close().map_err(|(_, err)| err)?;
            state
        });
    match looked {
        Ok(state) if state == "ok" => Ok(()),
        Ok::<String, _>(_) => Err(damaged()),
        Err(err) => match err.sqlite_error_code() {
            Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
                Err(damaged())
            }
            _ => Err(err.into()),
        },
    }
}

impl Copies {
    /// Of the app whose data are in `data`, `<state>/.edger/workerd-data/<key>`.
    pub(crate) fn of(state_root: &Path, key: &std::ffi::OsStr) -> Self {
        let edger = state_root.join(".edger");
        Self {
            directory: edger.join(BACKUPS_DIR).join(key),
            scheduled: KEEP,
            free_bytes,
        }
    }

    /// The same copies, with another number of scheduled ones.
    pub(crate) fn keeping_scheduled(self, scheduled: usize) -> Self {
        Self { scheduled, ..self }
    }

    /// Delete what the copies that were cut left, of every app, until `stop`. No
    /// copy may be in progress.
    pub(crate) fn clear_unfinished(state_root: &Path, stop: &dyn Fn() -> bool) -> io::Result<()> {
        let mut result = Ok(());
        for app in directories(&state_root.join(".edger").join(BACKUPS_DIR))? {
            if stop() {
                break;
            }
            result = result.and(clear_unfinished_in(&app));
        }
        result
    }

    /// The complete ones, the oldest first.
    pub(crate) fn list(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.directory).into_iter().flatten();
        let mut names: Vec<_> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.') && !name.starts_with(BEFORE))
            .collect();
        names.sort();
        names
    }

    /// When the newest copy was made, of any kind. One of the future does not count:
    /// the clock was wrong then, or is now.
    pub(crate) fn last(&self) -> Option<jiff::Timestamp> {
        let now = jiff::Timestamp::now();
        let names = self.list();
        let times = names.iter().filter_map(|name| copy_of_name(name));
        times
            .map(|(_, time)| time)
            .filter(|time| *time <= now)
            .max()
    }

    /// Everything that can be restored, by the name.
    pub(crate) fn kept(&self) -> io::Result<Vec<Kept>> {
        let mut kept = Vec::new();
        for directory in directories(&self.directory)? {
            let name = directory.file_name().unwrap_or_default().to_string_lossy();
            if !name.starts_with('.') {
                kept.push(Kept {
                    bytes: workerd_tree_bytes(&directory),
                    replaced: name.starts_with(BEFORE),
                    name: name.into_owned(),
                });
            }
        }
        kept.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(kept)
    }

    /// (EDG-212) A copy of `name`, one of [`Self::kept`], checked and on the disk,
    /// ready to take the place of the data. `None` when there is none with this
    /// name. Neither the app nor what is kept changes.
    pub(crate) fn ready(
        &self,
        name: &str,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Ready>, CopyError> {
        // Of what is there, so the name is never a path.
        let mut kept = directories(&self.directory)?.into_iter();
        let is_it = |path: &PathBuf| path.file_name().is_some_and(|found| found == name);
        let Some(from) = kept.find(is_it).filter(|_| !name.starts_with('.')) else {
            return Ok(None);
        };
        clear_unfinished_in(&self.directory)?;
        let needed = workerd_tree_bytes(&from).saturating_add(SPARE_BYTES);
        if (self.free_bytes)(&self.directory)? < needed {
            return Err(CopyError::NoSpace);
        }
        let folder = tempfile::Builder::new()
            .prefix(SWAP)
            .tempdir_in(&self.directory)?;
        let copy = folder.path();
        // On the disk before the first file: without it, what is here is the data
        // that left.
        let mut mark = fs::File::create(copy.join(READY))?;
        let own = copy.file_name().unwrap_or_default();
        io::Write::write_all(&mut mark, own.as_encoded_bytes())?;
        mark.sync_all()?;
        fs::File::open(copy)?.sync_all()?;

        let mut flush = Flush {
            volume: fs::File::open(copy)?,
            waiting: 0,
        };
        let mut found = look(&from)?;
        for directory in &found.directories {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(copy.join(directory))?;
        }
        let mut copy_one = |path: &Path| -> Result<u64, CopyError> {
            let bytes = fs::copy(from.join(path), copy.join(path))?;
            fs::set_permissions(copy.join(path), fs::Permissions::from_mode(0o600))?;
            flush.wrote(bytes)?;
            match stop() {
                true => Err(CopyError::Stopped),
                false => Ok(bytes),
            }
        };
        for (path, file) in &mut found.files {
            file.bytes = copy_one(path)?;
        }
        for path in &found.databases {
            copy_one(path)?;
            // Of the data that a restore replaced: nobody closed them.
            let mut log = path.clone().into_os_string();
            log.push("-wal");
            if from.join(&log).exists() {
                copy_one(Path::new(&log))?;
            }
            check_database(copy, path)?;
        }
        let check = check::Check {
            copy,
            noted: &found.files,
            stop,
        };
        check.run()?;
        flush.now()?;
        let bytes = workerd_tree_bytes(copy);
        Ok(Some(Ready {
            folder: folder.keep(),
            bytes,
        }))
    }

    /// Copy `data`. `still` stops the app until what it gives is dropped. It
    /// blocks for as long as the copy takes, and one copy runs at a time.
    pub(crate) fn make<Still>(
        &self,
        kind: CopyKind,
        data: &Path,
        still: impl Fn() -> Result<Option<Still>, CopyError>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<DataCopy>, CopyError> {
        let mut tries = 1;
        loop {
            match self.make_one(kind, data, &still, stop) {
                Err(CopyError::Unsound(file, why)) if tries < TRIES => {
                    tracing::warn!(?file, why, "a copy of data is not whole; trying again");
                    tries += 1;
                }
                made => return made,
            }
        }
    }

    fn make_one<Still>(
        &self,
        kind: CopyKind,
        data: &Path,
        still: impl Fn() -> Result<Option<Still>, CopyError>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<DataCopy>, CopyError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        clear_unfinished_in(&self.directory)?;
        let needed = workerd_tree_bytes(data).saturating_add(SPARE_BYTES);
        if (self.free_bytes)(&self.directory)? < needed {
            return Err(CopyError::NoSpace);
        }

        let staging = tempfile::Builder::new()
            .prefix(STAGING)
            .tempdir_in(&self.directory)?;
        let mut links = Links {
            directory: staging.path().join("links"),
            kept: HashMap::new(),
        };
        let copy = staging.path().join("copy");
        for directory in [&links.directory, &copy] {
            fs::DirBuilder::new().mode(0o700).create(directory)?;
        }
        // Most of the files, with the app running: the stop is then short.
        for path in look(data)?.files.keys() {
            let kept = links.keep(data, path);
            if !matches!(&kept, Err(err) if err.kind() == io::ErrorKind::NotFound) {
                kept?;
            }
            if stop() {
                return Err(CopyError::Stopped);
            }
        }
        let Some(noted) = self.at_one_instant(data, &mut links, still)? else {
            return Ok(None);
        };
        let Noted {
            instant,
            snapshots,
            still,
        } = noted;

        let mut flush = Flush {
            volume: fs::File::open(&copy)?,
            waiting: 0,
        };
        for directory in &instant.directories {
            let directory = copy.join(directory);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)?;
        }
        for (path, snapshot) in snapshots {
            snapshot.copy_to(&copy.join(path), &mut flush, stop)?;
        }
        let mut alarms = Alarms {
            copy: &copy,
            of_class: BTreeMap::new(),
        };
        for path in instant.databases.iter().filter(|path| is_one_object(path)) {
            match Snapshot::open(&data.join(path)) {
                Ok(snapshot) => {
                    snapshot.copy_to(&copy.join(path), &mut flush, stop)?;
                    alarms.note(path)?;
                }
                // The object deleted everything it had.
                Err(_) if !data.join(path).exists() => {}
                Err(err) => return Err(err.into()),
            }
        }
        alarms.write()?;
        for (path, file) in &instant.files {
            let copied = fs::copy(links.of(file.number), copy.join(path))?;
            // One that workerd only adds to may have grown.
            if copied < file.bytes {
                return Err(CopyError::Unsound(path.clone(), "it was cut"));
            }
            flush.wrote(copied)?;
            if stop() {
                return Err(CopyError::Stopped);
            }
        }
        let check = check::Check {
            copy: &copy,
            noted: &instant.files,
            stop,
        };
        check.run()?;
        let files = instant.files.keys().chain(&instant.databases);
        for path in files {
            match fs::set_permissions(copy.join(path), fs::Permissions::from_mode(0o600)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                set => set?,
            }
        }
        let bytes = workerd_tree_bytes(&copy);
        flush.now()?;
        let name = self.publish(kind, &copy)?;
        drop(staging);
        // By the name, but for this one: the clock may be behind the others.
        let same_kind = |other: &String| copy_of_name(other).is_some_and(|(of, _)| of == kind);
        let others = self.list().into_iter().filter(same_kind);
        let others = others.filter(|other| *other != name);
        let kept = match kind {
            CopyKind::Asked => KEEP,
            CopyKind::Scheduled => self.scheduled,
        };
        // The new one counts, and it is complete before an old one leaves.
        for old in others.rev().skip(kept.saturating_sub(1)) {
            fs::remove_dir_all(self.directory.join(old))?;
        }
        Ok(Some(DataCopy { name, bytes, still }))
    }

    /// Note everything there is while the app is stopped.
    fn at_one_instant<Still>(
        &self,
        data: &Path,
        links: &mut Links,
        still: impl Fn() -> Result<Option<Still>, CopyError>,
    ) -> Result<Option<Noted>, CopyError> {
        // The app may have been stopped in the middle of a commit, whose lock
        // nobody gives back meanwhile: let it go on, and try again.
        const LOOKS: usize = 5;
        for _ in 0..LOOKS {
            let Some(stopped) = still()? else {
                return Ok(None);
            };
            let since = Instant::now();
            let noted = (|| {
                let in_time = || match since.elapsed() < STILL_LIMIT {
                    true => Ok(()),
                    false => Err(CopyError::Busy),
                };
                let mut instant = look(data)?;
                for (path, file) in &mut instant.files {
                    let number = file.number;
                    *file = match links.known(path, number) {
                        Some(bytes) => File { number, bytes },
                        None => links.keep(data, path)?,
                    };
                    if file.number != number {
                        return Err(CopyError::Busy);
                    }
                    in_time()?;
                }
                let mut snapshots = Vec::new();
                for path in instant.databases.iter().filter(|path| !is_one_object(path)) {
                    snapshots.push((path.clone(), Snapshot::open(&data.join(path))?));
                    in_time()?;
                }
                Ok((instant, snapshots))
            })();
            drop(stopped);
            match noted {
                Ok((instant, snapshots)) => {
                    return Ok(Some(Noted {
                        instant,
                        snapshots,
                        still: since.elapsed(),
                    }))
                }
                Err(CopyError::Busy) => {}
                Err(CopyError::Database(err)) if is_busy(&err) => {}
                Err(err) => return Err(err),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(CopyError::Busy)
    }

    /// Put the copy, which is already on the disk, in its place.
    fn publish(&self, kind: CopyKind, copy: &Path) -> io::Result<String> {
        let name = free_name(&self.directory, kind.prefix());
        fs::rename(copy, self.directory.join(&name))?;
        fs::File::open(&self.directory)?.sync_all()?;
        Ok(name)
    }
}

fn is_busy(err: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked, FileLockingProtocolFailed};
    err.sqlite_error_code().is_some_and(|code| {
        [DatabaseBusy, DatabaseLocked, FileLockingProtocolFailed].contains(&code)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct App(tempfile::TempDir);

    impl App {
        /// A database with a row that is only in its log, and a file.
        fn new() -> (Self, Connection) {
            let app = Self(tempfile::tempdir().unwrap());
            fs::create_dir_all(app.data().join("d1/D1Database")).unwrap();
            fs::create_dir_all(app.data().join("r2/tmp")).unwrap();
            fs::write(app.data().join(".edger-lock"), "").unwrap();
            fs::write(app.data().join("r2/one"), "one").unwrap();
            let database = Connection::open(app.data().join("d1/D1Database/a.sqlite")).unwrap();
            let setup = "PRAGMA journal_mode = WAL; CREATE TABLE a (x); INSERT INTO a VALUES (1);";
            database.execute_batch(setup).unwrap();
            (app, database)
        }

        fn data(&self) -> PathBuf {
            self.0.path().join(".edger/workerd-data/a")
        }

        fn copies(&self) -> Copies {
            Copies::of(self.0.path(), "a".as_ref())
        }

        fn everything(&self) -> Vec<String> {
            let mut names = Vec::new();
            for entry in fs::read_dir(&self.copies().directory).into_iter().flatten() {
                names.push(entry.unwrap().file_name().into_string().unwrap());
            }
            names
        }
    }

    /// A plain copy of the file would lose the first row and could have the second.
    #[test]
    fn a_snapshot_is_of_its_instant_and_has_what_is_only_in_the_log() {
        let (app, database) = App::new();
        let snapshot = Snapshot::open(&app.data().join("d1/D1Database/a.sqlite")).unwrap();
        database.execute_batch("INSERT INTO a VALUES (2)").unwrap();
        let copy = app.0.path().join("copy.sqlite");
        let mut flush = Flush {
            volume: fs::File::open(app.0.path()).unwrap(),
            waiting: 0,
        };
        snapshot.copy_to(&copy, &mut flush, &|| false).unwrap();
        let rows = |path: &Path| -> i64 {
            let database = Connection::open(path).unwrap();
            database
                .query_row("SELECT count(*) FROM a", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(rows(&copy), 1);
        assert_eq!(rows(&app.data().join("d1/D1Database/a.sqlite")), 2);
        let stopped = snapshot.copy_to(&app.0.path().join("other.sqlite"), &mut flush, &|| true);
        assert!(matches!(stopped, Ok(()) | Err(CopyError::Stopped)));
    }

    /// What [`Connection::open`] finds in the database of `root`.
    fn rows_in(root: &Path) -> i64 {
        Connection::open(root.join("d1/D1Database/a.sqlite"))
            .unwrap()
            .query_row("SELECT count(*) FROM a", [], |row| row.get(0))
            .unwrap()
    }

    /// As `replace_data` does, without a process.
    fn exchange(app: &App, ready: &Ready) {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        renameat_with(CWD, ready.path(), CWD, app.data(), RenameFlags::EXCHANGE).unwrap();
    }

    fn copy_of(app: &App) -> String {
        make(app, CopyKind::Asked)
    }

    fn make(app: &App, kind: CopyKind) -> String {
        make_in(app, app.copies(), kind)
    }

    fn make_in(app: &App, copies: Copies, kind: CopyKind) -> String {
        let still = || Ok(Some(()));
        let made = copies.make(kind, &app.data(), still, &|| false);
        made.unwrap().unwrap().name
    }

    #[test]
    fn a_restore_keeps_what_the_app_had_and_can_be_undone() {
        let (app, database) = App::new();
        let copy = copy_of(&app);
        database.execute_batch("INSERT INTO a VALUES (2)").unwrap();
        fs::write(app.data().join("r2/two"), "two").unwrap();

        // The app goes on until the exchange, and nothing of it changes before.
        let ready = app.copies().ready(&copy, &|| false).unwrap().unwrap();
        assert_eq!(rows_in(ready.path()), 1);
        assert_eq!(rows_in(&app.data()), 2);
        assert!(!ready.path().join("r2/two").exists());
        exchange(&app, &ready);
        // Killed: the last row is only in the log.
        std::mem::forget(database);
        let before = ready.settle().unwrap().unwrap();
        assert_eq!(rows_in(&app.data()), 1);

        let kept = app.copies().kept().unwrap();
        let named: Vec<_> = kept
            .iter()
            .map(|one| (one.name.as_str(), one.replaced))
            .collect();
        assert_eq!(named, [(copy.as_str(), false), (before.as_str(), true)]);
        assert!(kept.iter().all(|one| one.bytes > 0));

        let ready = app.copies().ready(&before, &|| false).unwrap().unwrap();
        assert_eq!(rows_in(ready.path()), 2);
        assert_eq!(fs::read(ready.path().join("r2/two")).unwrap(), b"two");
        exchange(&app, &ready);
        assert!(ready.settle().unwrap().is_some());
        assert_eq!(rows_in(&app.data()), 2);
        // Both are still there, to restore again.
        assert_eq!(app.copies().kept().unwrap().len(), 3);
    }

    #[test]
    fn the_data_that_left_are_kept_when_the_restore_ends_in_the_middle() {
        let (app, database) = App::new();
        let copy = copy_of(&app);
        database.execute_batch("INSERT INTO a VALUES (2)").unwrap();
        drop(database);
        let ready = app.copies().ready(&copy, &|| false).unwrap().unwrap();
        exchange(&app, &ready);
        // An error right after the exchange.
        drop(ready);
        let kept = app.copies().kept().unwrap();
        let before: Vec<_> = kept.iter().filter(|one| one.replaced).collect();
        assert_eq!(before.len(), 1);
        assert_eq!(rows_in(&app.copies().directory.join(&before[0].name)), 2);
        // And before it, what was made goes away.
        drop(app.copies().ready(&copy, &|| false).unwrap().unwrap());
        assert_eq!(app.everything().len(), 2, "{:?}", app.everything());
    }

    /// EdgeR was killed: the next leader, or the next copy, looks at what is there.
    #[test]
    fn a_cut_restore_never_loses_the_data_that_left() {
        let (app, _database) = App::new();
        let copies = app.copies().directory;
        let make = |name: &str, mark: Option<&str>, data: bool| {
            let folder = copies.join(name);
            fs::create_dir_all(folder.join("r2")).unwrap();
            if let Some(mark) = mark {
                fs::write(folder.join(READY), mark).unwrap();
            }
            if data {
                fs::write(folder.join("r2/one"), name).unwrap();
            }
        };
        // Before the exchange.
        make(".swap-a", Some(".swap-a"), true);
        // Right after it: of an app that never had a restore, and of one that had.
        make(".swap-b", None, true);
        make(".swap-c", Some(".swap-old"), true);
        // The app had no data, or the mark was not written yet.
        make(".swap-d", None, false);
        for one in [".swap-a", ".swap-b", ".swap-c", ".swap-d"] {
            settle(&copies.join(one)).unwrap();
        }
        let kept = app.copies().kept().unwrap();
        let has = |one: &Kept| fs::read_to_string(copies.join(&one.name).join("r2/one")).unwrap();
        assert_eq!(
            kept.iter().map(has).collect::<Vec<_>>(),
            [".swap-b", ".swap-c"]
        );
        assert!(kept.iter().all(|one| one.replaced));

        make(".swap-e", None, true);
        make(".swap-f", Some(".swap-f"), true);
        Copies::clear_unfinished(app.0.path(), &|| false).unwrap();
        assert_eq!(app.copies().kept().unwrap().len(), 3);
        assert_eq!(app.everything().len(), 3, "{:?}", app.everything());
    }

    /// A copy takes the place of an old copy, never of what a restore replaced.
    #[test]
    fn copies_never_push_out_the_data_that_a_restore_replaced() {
        let (app, _database) = App::new();
        let before = app.copies().directory.join("before-20200101T000000000Z/r2");
        fs::create_dir_all(&before).unwrap();
        fs::write(before.join("one"), "one").unwrap();
        for _ in 0..KEEP + 2 {
            copy_of(&app);
        }
        assert_eq!(app.copies().list().len(), KEEP);
        assert_eq!(app.copies().kept().unwrap().len(), KEEP + 1);
        assert!(before.join("one").exists());
    }

    #[test]
    fn a_copy_only_takes_the_place_of_one_of_its_kind_and_of_no_other_name() {
        let (app, _database) = App::new();
        let asked = copy_of(&app);
        let brought = app.copies().directory.join("from-the-other-server");
        fs::create_dir_all(&brought).unwrap();
        let scheduled: Vec<_> = (0..KEEP + 2)
            .map(|_| make(&app, CopyKind::Scheduled))
            .collect();
        let mut left = vec![asked, "from-the-other-server".to_owned()];
        left.extend_from_slice(&scheduled[2..]);
        assert_eq!(app.copies().list(), left);
        for _ in 0..KEEP {
            copy_of(&app);
        }
        let now = app.copies().list();
        assert_eq!(now.len(), KEEP + 1 + KEEP);
        assert_eq!(now[KEEP..], left[1..]);
    }

    #[test]
    fn the_number_of_copies_to_keep_is_only_for_the_scheduled_ones() {
        let (app, _database) = App::new();
        let scheduled = |kept: usize| {
            let copies = app.copies().keeping_scheduled(kept);
            make_in(&app, copies, CopyKind::Scheduled)
        };
        let names: Vec<_> = (0..KEEP + 3).map(|_| scheduled(KEEP + 2)).collect();
        assert_eq!(app.copies().list(), names[1..]);
        for _ in 0..KEEP + 1 {
            let copies = app.copies().keeping_scheduled(KEEP + 2);
            make_in(&app, copies, CopyKind::Asked);
        }
        assert_eq!(app.copies().list().len(), KEEP + KEEP + 2);
        // A smaller number takes the ones in excess with the next copy.
        let newest = scheduled(1);
        let left = app.copies().list();
        assert_eq!(left.len(), KEEP + 1);
        assert_eq!(left.last(), Some(&newest));
    }

    #[test]
    fn the_last_copy_is_the_newest_of_any_kind_that_is_not_of_the_future() {
        let (app, _database) = App::new();
        assert_eq!(app.copies().last(), None);
        let has = |name: &str| {
            fs::create_dir_all(app.copies().directory.join(name)).unwrap();
            app.copies().last().map(|time| time.to_string())
        };
        for name in [".new-1", "before-20260101T000000000Z", "strange", "2026"] {
            assert_eq!(has(name), None, "{name}");
        }
        let time = Some("2026-01-02T03:04:05.678Z".to_owned());
        assert_eq!(has("scheduled-20260102T030405678Z"), time);
        assert_eq!(has("20250101T000000000Z"), time);
        assert_eq!(has("scheduled-21000101T000000000Z"), time);
        let time = Some("2026-01-02T03:04:05.679Z".to_owned());
        assert_eq!(has("20260102T030405679Z"), time);
        // What EdgeR writes is what it reads.
        make(&app, CopyKind::Scheduled);
        let age = jiff::Timestamp::now().duration_since(app.copies().last().unwrap());
        assert!(age.as_secs() < 60, "{age}");
    }

    #[test]
    fn a_damaged_copy_or_a_strange_name_is_never_ready() {
        let (app, _database) = App::new();
        let copy = copy_of(&app);
        let strange = ["", ".", "..", "../a", "a/b", ".new-1", ".swap-1", "2020"];
        for name in strange {
            fs::create_dir_all(app.copies().directory.join(".new-1")).unwrap();
            fs::create_dir_all(app.copies().directory.join(".swap-1")).unwrap();
            let ready = app.copies().ready(name, &|| false).unwrap();
            assert!(ready.is_none(), "{name:?}");
        }
        let full = Copies {
            free_bytes: |_| Ok(SPARE_BYTES),
            ..app.copies()
        };
        assert!(matches!(
            full.ready(&copy, &|| false),
            Err(CopyError::NoSpace)
        ));
        let stopped = app.copies().ready(&copy, &|| true);
        assert!(matches!(stopped, Err(CopyError::Stopped)));

        let folder = app.copies().directory.join(&copy);
        let database = folder.join("d1/D1Database/a.sqlite");
        let good = fs::read(&database).unwrap();
        let mut page = good.clone();
        let last = page.len() - 4096;
        page[last..last + 100].fill(0xff);
        let damaged = [
            b"nothing of a database".repeat(400),
            page,
            good[..good.len() / 2].to_vec(),
        ];
        for (which, bytes) in damaged.into_iter().enumerate() {
            fs::write(&database, bytes).unwrap();
            let ready = app.copies().ready(&copy, &|| false);
            let Err(CopyError::Unsound(file, _)) = ready else {
                panic!("{which}: {ready:?}");
            };
            assert_eq!(file, Path::new("d1/D1Database/a.sqlite"));
        }
        fs::write(&database, good).unwrap();
        fs::create_dir_all(folder.join("r2/objects")).unwrap();
        let object = r#"{"etag":"00","blobs":[["gone",3]]}"#;
        fs::write(folder.join("r2/objects/x"), object).unwrap();
        let ready = app.copies().ready(&copy, &|| false);
        assert!(matches!(ready, Err(CopyError::Unsound(..))));
        // Nothing stays of any of them.
        assert_eq!(app.everything(), [copy]);
    }

    #[test]
    fn a_copy_without_room_or_that_stops_leaves_nothing() {
        let (app, _database) = App::new();
        let mut copies = app.copies();
        copies.free_bytes = |_| Ok(SPARE_BYTES);
        let never = || -> Result<Option<()>, CopyError> { panic!("the app was stopped") };
        let refused = copies.make(CopyKind::Asked, &app.data(), never, &|| false);
        assert!(matches!(refused, Err(CopyError::NoSpace)), "{refused:?}");
        copies.free_bytes = |_| Ok(u64::MAX);
        let ending = copies.make(CopyKind::Asked, &app.data(), never, &|| true);
        assert!(matches!(ending, Err(CopyError::Stopped)), "{ending:?}");
        let busy = copies.make::<()>(
            CopyKind::Asked,
            &app.data(),
            || Err(CopyError::Busy),
            &|| false,
        );
        assert!(matches!(busy, Err(CopyError::Busy)), "{busy:?}");
        let gone = copies
            .make::<()>(CopyKind::Asked, &app.data(), || Ok(None), &|| false)
            .unwrap();
        assert!(gone.is_none());
        assert_eq!(app.everything(), [""; 0]);
    }

    #[test]
    fn a_walk_takes_what_is_of_the_app() {
        let (app, _database) = App::new();
        for path in ["app-Room/metadata.sqlite", "app-Room/0a.sqlite"] {
            fs::create_dir_all(app.data().join("app-Room")).unwrap();
            fs::write(app.data().join(path), "").unwrap();
        }
        let found = look(&app.data()).unwrap();
        let files: Vec<_> = found.files.keys().collect();
        assert_eq!(files, [Path::new("r2/one")]);
        let databases: Vec<_> = found.databases.iter().collect();
        assert_eq!(databases.len(), 3, "{databases:?}");
        let alone: Vec<_> = databases
            .iter()
            .filter(|path| is_one_object(path))
            .collect();
        assert_eq!(alone, [&Path::new("app-Room/0a.sqlite")]);
        assert!(found.directories.contains(Path::new("r2/tmp")));
    }

    // What `md5sum` says of each content.
    const NOTHING: &str = "d41d8cd98f00b204e9800998ecf8427e";
    const FIRST: &str = "8b04d5e3775d298e78455efc5ca404d5";
    const SECOND: &str = "a9f0e61a137d86aa9db53465e0801612";
    const THIRD: &str = "dd5c8bf51558ffcbe5007071908e9524";
    const FIRST_AND_SECOND: &str = "018d78427d06dd29caa19b06085b7e7e-2";

    impl App {
        /// Every write of a file goes to `r2/tmp` first, as in workerd.
        fn write(&self, path: &str, text: &str) {
            let place = self.data().join(path);
            fs::create_dir_all(place.parent().unwrap()).unwrap();
            fs::write(self.data().join("r2/tmp/new"), text).unwrap();
            fs::rename(self.data().join("r2/tmp/new"), place).unwrap();
        }

        /// An object of R2: its files, then its description.
        fn object(&self, name: &str, etag: &str, parts: &[(&str, &str)]) {
            for (blob, text) in parts {
                self.write(&format!("r2/blobs/{blob}"), text);
            }
            let blobs: Vec<_> = parts
                .iter()
                .map(|(blob, text)| (blob, text.len()))
                .collect();
            let object = serde_json::json!({ "key": name, "etag": etag, "blobs": blobs });
            self.write(&format!("r2/objects/{name}"), &object.to_string());
        }

        /// The value of the only key of KV, and what D1 has.
        fn value(&self, blob: &str, text: &str) {
            self.write(&format!("kv/blobs/{blob}"), text);
            self.entry(blob);
        }

        fn entry(&self, blob: &str) {
            self.sql(
                "kv/KVNamespace/a.sqlite",
                &format!(
                    "CREATE TABLE IF NOT EXISTS entries (key TEXT PRIMARY KEY, blob TEXT);
                     INSERT OR REPLACE INTO entries VALUES ('key', '{blob}');"
                ),
            );
        }

        fn sql(&self, path: &str, query: &str) {
            let path = self.data().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let database = Connection::open(path).unwrap();
            database
                .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
                .unwrap();
            database.execute_batch(query).unwrap();
        }

        fn remove(&self, path: &str) {
            fs::remove_file(self.data().join(path)).unwrap();
        }

        /// A new value for `hot` in every store, whose old files go away.
        fn change(&self, from: &str, to: &str, etag: &str) {
            self.object("hot", etag, &[(to, to)]);
            self.value(&format!("dir/b/{to}"), to);
            self.sql("d1/D1Database/a.sqlite", "INSERT INTO a VALUES (0)");
            self.remove(&format!("r2/blobs/{from}"));
            self.remove(&format!("kv/blobs/dir/b/{from}"));
        }

        fn started(&self) {
            self.object("hot", FIRST, &[("first", "first")]);
            self.value("dir/b/first", "first");
        }
    }

    /// Runs `0` when the app goes on.
    struct Then<F: FnMut()>(F);

    impl<F: FnMut()> Drop for Then<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    /// With the number that the walk saw, a file that took that number later was
    /// copied with the content of another one.
    #[test]
    fn a_link_is_named_by_the_file_that_it_is() {
        let (app, _database) = App::new();
        for at in 0..20 {
            app.write(&format!("r2/objects/{at}"), "old");
        }
        let replaced = std::cell::Cell::new(false);
        // The walk ended and one link is made: the app replaces everything.
        let stop = || {
            if !replaced.replace(true) {
                for at in 0..20 {
                    app.write(&format!("r2/objects/{at}"), "new");
                }
            }
            false
        };
        let looked = std::cell::Cell::new(0);
        let still = || -> Result<Option<()>, CopyError> {
            let staging = app.everything().pop().unwrap();
            for link in fs::read_dir(app.copies().directory.join(staging).join("links")).unwrap() {
                let link = link.unwrap();
                let number = link.metadata().unwrap().ino().to_string();
                assert_eq!(link.file_name().to_str(), Some(number.as_str()));
                looked.set(looked.get() + 1);
            }
            Ok(None)
        };
        app.copies()
            .make(CopyKind::Asked, &app.data(), still, &stop)
            .unwrap();
        assert!(looked.get() >= 19, "{}", looked.get());
    }

    /// The first link was made while workerd still wrote the value, in `tmp`.
    #[test]
    fn a_file_that_was_incomplete_somewhere_else_is_looked_at_again() {
        use std::io::Write as _;

        let (app, _database) = App::new();
        let (early, place) = (app.data().join("kv/tmp"), app.data().join("kv/blobs"));
        for directory in [&early, &place] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(early.join("value"), "ha").unwrap();
        let stops = std::cell::Cell::new(0);
        let still = || {
            if stops.replace(stops.get() + 1) == 0 {
                let value = fs::OpenOptions::new()
                    .append(true)
                    .open(early.join("value"));
                value.unwrap().write_all(b"lf").unwrap();
                fs::rename(early.join("value"), place.join("value")).unwrap();
                app.entry("value");
            }
            Ok(Some(()))
        };
        let made = app
            .copies()
            .make(CopyKind::Asked, &app.data(), still, &|| false);
        let copy = app.copies().directory.join(made.unwrap().unwrap().name);
        assert_eq!(
            fs::read_to_string(copy.join("kv/blobs/value")).unwrap(),
            "half"
        );
        // It was not made again: the first one was good.
        assert_eq!(stops.get(), 1);
    }

    #[test]
    fn a_copy_is_of_the_instant_at_which_the_app_was_stopped() {
        let (app, _database) = App::new();
        app.started();
        let still = || {
            // Its last writes, and the first ones after.
            app.change("first", "second", SECOND);
            Ok(Some(Then(|| app.change("second", "third", THIRD))))
        };
        let made = app
            .copies()
            .make(CopyKind::Asked, &app.data(), still, &|| false);
        let copy = app.copies().directory.join(made.unwrap().unwrap().name);
        let read = |path: &str| fs::read_to_string(copy.join(path)).unwrap();
        assert!(read("r2/objects/hot").contains(SECOND));
        assert_eq!(read("r2/blobs/second"), "second");
        assert_eq!(read("kv/blobs/dir/b/second"), "second");
        let ask = |path: &str, query: &str| -> String {
            let database = Connection::open(copy.join(path)).unwrap();
            database.query_row(query, [], |row| row.get(0)).unwrap()
        };
        let blob = ask("kv/KVNamespace/a.sqlite", "SELECT blob FROM entries");
        assert_eq!(blob, "dir/b/second");
        let rows = "SELECT CAST(count(*) AS TEXT) FROM a";
        assert_eq!(ask("d1/D1Database/a.sqlite", rows), "2");
        // And the app has what it wrote later.
        assert!(app.data().join("r2/blobs/third").exists());
    }

    #[test]
    fn a_copy_that_does_not_agree_with_its_index_never_gets_a_name() {
        // Everything that is right, which each case below makes wrong.
        let good = || {
            let (app, database) = App::new();
            app.started();
            app.object("empty", NOTHING, &[("nothing", "")]);
            let parts = [("p1", "first"), ("p2", "second")];
            app.object("parts", FIRST_AND_SECOND, &parts);
            // The upload was given up and its first part is gone already.
            let upload = serde_json::json!({ "key": "up", "parts": {
                "1": (NOTHING, 9, "gone"), "2": (THIRD, 5, "p3"),
            } });
            app.write("r2/blobs/p3", "third");
            app.write("r2/uploads/up", &upload.to_string());
            // A write that did not end, and a namespace that nobody used.
            app.write("r2/tmp/half", "ha");
            app.sql("kv/KVNamespace/b.sqlite", "CREATE TABLE other (x)");
            app.sql("kv/KVNamespace/metadata.sqlite", "CREATE TABLE other (x)");
            (app, database)
        };
        let (app, _database) = good();
        let made = app
            .copies()
            .make(CopyKind::Asked, &app.data(), || Ok(Some(())), &|| false);
        assert_eq!(app.everything(), [made.unwrap().unwrap().name]);

        type Harm = fn(&App);
        let cases: [(&str, Harm); 10] = [
            ("r2/blobs/first", |app| app.write("r2/blobs/first", "firs")),
            ("r2/objects/hot", |app| app.write("r2/blobs/first", "tsrif")),
            ("r2/blobs/first", |app| app.remove("r2/blobs/first")),
            ("r2/blobs/nothing", |app| app.write("r2/blobs/nothing", "x")),
            ("r2/objects/parts", |app| app.write("r2/blobs/p2", "dnoces")),
            ("r2/uploads/up", |app| app.write("r2/blobs/p3", "driht")),
            ("r2/objects/hot", |app| app.write("r2/objects/hot", "first")),
            ("r2/uploads/up", |app| app.write("r2/uploads/up", "{}")),
            ("r2/blobs/../objects/hot", |app| {
                app.object("empty", NOTHING, &[("../objects/hot", "")]);
                app.started();
            }),
            ("kv/blobs/dir/b/first", |app| {
                app.remove("kv/blobs/dir/b/first")
            }),
        ];
        for (wrong, harm) in cases {
            let (app, _database) = good();
            harm(&app);
            let tries = std::cell::Cell::new(0);
            let still = || {
                tries.set(tries.get() + 1);
                Ok(Some(()))
            };
            match app
                .copies()
                .make(CopyKind::Asked, &app.data(), still, &|| false)
            {
                Err(CopyError::Unsound(file, _)) => assert_eq!(file, Path::new(wrong)),
                made => panic!("{wrong}: {made:?}"),
            }
            assert_eq!(tries.get(), 2, "{wrong}");
            assert_eq!(app.everything(), [""; 0], "{wrong}");
        }
    }

    #[test]
    fn a_copy_that_does_not_agree_is_made_once_more() {
        let (app, _database) = App::new();
        app.started();
        app.remove("r2/blobs/first");
        let tries = std::cell::Cell::new(0);
        let still = || {
            if tries.replace(tries.get() + 1) == 1 {
                app.write("r2/blobs/first", "first");
            }
            Ok(Some(()))
        };
        let made = app
            .copies()
            .make(CopyKind::Asked, &app.data(), still, &|| false);
        assert_eq!(app.everything(), [made.unwrap().unwrap().name]);
        assert_eq!(tries.get(), 2);
    }

    /// The object is copied after the list of alarms.
    #[test]
    fn an_alarm_goes_with_its_object() {
        let (app, _database) = App::new();
        let alarm = |object: &str, time: &str| {
            let query = format!(
                "CREATE TABLE IF NOT EXISTS _cf_METADATA (key INTEGER PRIMARY KEY, value BLOB);
                 INSERT OR REPLACE INTO _cf_METADATA VALUES (1, {time}), (2, 77);"
            );
            app.sql(object, &query);
        };
        for (object, time) in [("a", "NULL"), ("b", "500"), ("c", "500"), ("d", "NULL")] {
            alarm(&format!("app-Room/{object}.sqlite"), time);
        }
        app.sql("app-Room/e.sqlite", "CREATE TABLE other (x)");
        app.sql(
            "app-Room/metadata.sqlite",
            "CREATE TABLE _cf_ALARM (actor_id TEXT PRIMARY KEY, scheduled_time INTEGER,
             actor_name TEXT) WITHOUT ROWID;
             INSERT INTO _cf_ALARM VALUES ('b', 500, 'bob'), ('c', 500, NULL);",
        );
        // A class whose first alarm is the one of now.
        alarm("app-Other/f.sqlite", "NULL");
        let still = || {
            Ok(Some(Then(|| {
                alarm("app-Room/a.sqlite", "900");
                alarm("app-Room/b.sqlite", "300");
                alarm("app-Room/c.sqlite", "800");
                alarm("app-Other/f.sqlite", "600");
            })))
        };
        let made = app
            .copies()
            .make(CopyKind::Asked, &app.data(), still, &|| false);
        let copy = app.copies().directory.join(made.unwrap().unwrap().name);
        let listed = |class: &str| -> Vec<(String, i64, Option<String>)> {
            let database = Connection::open(copy.join(class).join("metadata.sqlite")).unwrap();
            let mut query = database
                .prepare("SELECT * FROM _cf_ALARM ORDER BY actor_id")
                .unwrap();
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)));
            rows.unwrap().map(Result::unwrap).collect()
        };
        let room = [
            ("a".to_owned(), 900, None),
            ("b".to_owned(), 300, Some("bob".to_owned())),
            ("c".to_owned(), 500, None),
        ];
        assert_eq!(listed("app-Room"), room);
        assert_eq!(listed("app-Other"), [("f".to_owned(), 600, None)]);
    }

    /// workerd only adds to the index of the facets of an object, in its place.
    #[test]
    fn a_file_may_grow_while_it_is_copied_and_not_shrink() {
        let (app, _database) = App::new();
        for (then, whole) in [("0123456789", true), ("012", false)] {
            let place = app.data().join("app-Room/a.facets");
            let still = || {
                app.write("app-Room/a.facets", "01234");
                Ok(Some(Then(|| fs::write(&place, then).unwrap())))
            };
            match app
                .copies()
                .make(CopyKind::Asked, &app.data(), still, &|| false)
            {
                Ok(Some(_)) => assert!(whole),
                Err(CopyError::Unsound(file, _)) => {
                    assert_eq!(file, Path::new("app-Room/a.facets"));
                    assert!(!whole);
                }
                made => panic!("{made:?}"),
            }
        }
    }

    #[test]
    fn a_copy_older_than_the_others_by_its_name_is_kept() {
        let (app, _database) = App::new();
        let copies = app.copies();
        let make = || copies.make(CopyKind::Asked, &app.data(), || Ok(Some(())), &|| false);
        for name in [
            "20990101T000000000Z",
            "20990101T000000001Z",
            "20990101T000000002Z",
        ] {
            fs::create_dir_all(copies.directory.join(name)).unwrap();
        }
        let name = make().unwrap().unwrap().name;
        let kept = [&name, "20990101T000000001Z", "20990101T000000002Z"];
        assert_eq!(copies.list(), kept);
        // The one of before is the oldest by its name, and goes now.
        std::thread::sleep(Duration::from_millis(5));
        let next = make().unwrap().unwrap().name;
        assert_ne!(name, next);
        let kept = [&next, "20990101T000000001Z", "20990101T000000002Z"];
        assert_eq!(copies.list(), kept);
    }
}
