//! Copies of the data of one app on workerd, with the app running (EDG-163).
//!
//! `<state root>/.edger/workerd-backups/<key>/<date>/` has the same tree as the
//! data folder, so to restore is to put it in the place of that folder.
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
/// Copies kept for each app.
const KEEP: usize = 3;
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

/// The copies of one app, next to the folder of its data.
pub(crate) struct Copies {
    directory: PathBuf,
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
        if name.to_string_lossy().starts_with(STAGING) {
            fs::remove_dir_all(directory)?;
        }
    }
    Ok(())
}

impl Copies {
    /// Of the app whose data are in `data`, `<state>/.edger/workerd-data/<key>`.
    pub(crate) fn of(state_root: &Path, key: &std::ffi::OsStr) -> Self {
        let edger = state_root.join(".edger");
        Self {
            directory: edger.join(BACKUPS_DIR).join(key),
            free_bytes,
        }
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
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    /// Copy `data`. `still` stops the app until what it gives is dropped. It
    /// blocks for as long as the copy takes, and one copy runs at a time.
    pub(crate) fn make<Still>(
        &self,
        data: &Path,
        still: impl Fn() -> Result<Option<Still>, CopyError>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<DataCopy>, CopyError> {
        let mut tries = 1;
        loop {
            match self.make_one(data, &still, stop) {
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
        let name = self.publish(&copy)?;
        drop(staging);
        // By the name, but for this one: the clock may be behind the others.
        let others = self.list().into_iter().filter(|other| *other != name);
        for old in others.rev().skip(KEEP - 1) {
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
    fn publish(&self, copy: &Path) -> io::Result<String> {
        let now = jiff::Timestamp::now();
        // As long as the last one, so the names have the order of the copies.
        let name = now.strftime("%Y%m%dT%H%M%S%3fZ").to_string();
        let place = self.directory.join(&name);
        if place.exists() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(copy, &place)?;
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

    #[test]
    fn a_copy_without_room_or_that_stops_leaves_nothing() {
        let (app, _database) = App::new();
        let mut copies = app.copies();
        copies.free_bytes = |_| Ok(SPARE_BYTES);
        let never = || -> Result<Option<()>, CopyError> { panic!("the app was stopped") };
        let refused = copies.make(&app.data(), never, &|| false);
        assert!(matches!(refused, Err(CopyError::NoSpace)), "{refused:?}");
        copies.free_bytes = |_| Ok(u64::MAX);
        let ending = copies.make(&app.data(), never, &|| true);
        assert!(matches!(ending, Err(CopyError::Stopped)), "{ending:?}");
        let busy = copies.make::<()>(&app.data(), || Err(CopyError::Busy), &|| false);
        assert!(matches!(busy, Err(CopyError::Busy)), "{busy:?}");
        let gone = copies
            .make::<()>(&app.data(), || Ok(None), &|| false)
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
        app.copies().make(&app.data(), still, &stop).unwrap();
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
        let made = app.copies().make(&app.data(), still, &|| false);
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
        let made = app.copies().make(&app.data(), still, &|| false);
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
        let made = app.copies().make(&app.data(), || Ok(Some(())), &|| false);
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
            match app.copies().make(&app.data(), still, &|| false) {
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
        let made = app.copies().make(&app.data(), still, &|| false);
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
        let made = app.copies().make(&app.data(), still, &|| false);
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
            match app.copies().make(&app.data(), still, &|| false) {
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
        let make = || copies.make(&app.data(), || Ok(Some(())), &|| false);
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
