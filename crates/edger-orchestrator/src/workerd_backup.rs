//! Copies of the data of one app on workerd, with the app running (EDG-163).
//!
//! `<state root>/.edger/workerd-backups/<key>/<date>/` has the same tree as the
//! data folder, so to restore is to put it in the place of that folder.
//!
//! The app is stopped only while it is noted what there is at one instant: a
//! link to each file and a read transaction in each database. The copy then
//! reads those, and the app goes on. A file of R2 or KV is never written again
//! after it is in place (workerd puts another one there), so a link keeps what it
//! was, and its number is not given to another file; a transaction does the same for a database, whose log only grows until
//! the copy ends. A Durable Object has a database of its own and there may be
//! thousands: each one is copied at an instant of its own, after that.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, DirEntryExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use edger_isolation::workerd::{workerd_tree_bytes, StillData};
use rusqlite::{ffi, Connection, OpenFlags};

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
/// A copy that is not complete.
const STAGING: &str = ".new-";

#[derive(Debug)]
pub(crate) enum CopyError {
    NoSpace,
    /// The files at one instant were not all noted in time.
    Busy,
    /// This EdgeR is ending.
    Stopped,
    Io(io::Error),
    Database(rusqlite::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSpace => formatter.write_str("no room for the copy"),
            Self::Busy => formatter.write_str("the data were not still in time"),
            Self::Stopped => formatter.write_str("EdgeR is ending"),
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

/// The files of the app at one instant.
#[derive(Default)]
struct Instantaneous {
    directories: BTreeSet<PathBuf>,
    /// With the number of the file, which says whether it is still the same.
    files: BTreeMap<PathBuf, u64>,
    databases: BTreeSet<PathBuf>,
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
                found.files.insert(path, entry.ino());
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

/// Where the file number `at` of the instant is kept until it is copied.
fn kept(links: &Path, number: u64) -> PathBuf {
    links.join(number.to_string())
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

    /// Copy `data`. `still` stops the app. It blocks for as long as the copy
    /// takes, and one copy runs at a time.
    pub(crate) fn make(
        &self,
        data: &Path,
        still: impl Fn() -> Result<Option<StillData>, CopyError>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<DataCopy>, CopyError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        // Of a copy that was interrupted: only one runs at a time.
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(STAGING) {
                fs::remove_dir_all(entry.path())?;
            }
        }
        let needed = workerd_tree_bytes(data).saturating_add(SPARE_BYTES);
        if (self.free_bytes)(&self.directory)? < needed {
            return Err(CopyError::NoSpace);
        }

        let staging = tempfile::Builder::new()
            .prefix(STAGING)
            .tempdir_in(&self.directory)?;
        let (links, copy) = (staging.path().join("links"), staging.path().join("copy"));
        for directory in [&links, &copy] {
            fs::DirBuilder::new().mode(0o700).create(directory)?;
        }
        // Most of the files, with the app running: the stop is then short.
        for (path, number) in look(data)?.files {
            match fs::hard_link(data.join(path), kept(&links, number)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                linked => linked?,
            }
            if stop() {
                return Err(CopyError::Stopped);
            }
        }
        let Some((instant, snapshots, still)) = self.at_one_instant(data, &links, still)? else {
            return Ok(None);
        };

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
        for path in instant.databases.iter().filter(|path| is_one_object(path)) {
            match Snapshot::open(&data.join(path)) {
                Ok(snapshot) => snapshot.copy_to(&copy.join(path), &mut flush, stop)?,
                // The object deleted everything it had.
                Err(_) if !data.join(path).exists() => {}
                Err(err) => return Err(err.into()),
            }
        }
        for (path, number) in &instant.files {
            flush.wrote(fs::copy(kept(&links, *number), copy.join(path))?)?;
            if stop() {
                return Err(CopyError::Stopped);
            }
        }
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
        for old in self.list().iter().rev().skip(KEEP) {
            fs::remove_dir_all(self.directory.join(old))?;
        }
        Ok(Some(DataCopy { name, bytes, still }))
    }

    /// Note everything there is while the app is stopped.
    #[allow(clippy::type_complexity)]
    fn at_one_instant(
        &self,
        data: &Path,
        links: &Path,
        still: impl Fn() -> Result<Option<StillData>, CopyError>,
    ) -> Result<Option<(Instantaneous, Vec<(PathBuf, Snapshot)>, Duration)>, CopyError> {
        // The app may have been stopped in the middle of a commit, whose lock
        // nobody gives back meanwhile: let it go on, and try again.
        const TRIES: usize = 5;
        for _ in 0..TRIES {
            let Some(stopped) = still()? else {
                return Ok(None);
            };
            let since = Instant::now();
            let noted = (|| {
                let in_time = || match since.elapsed() < STILL_LIMIT {
                    true => Ok(()),
                    false => Err(CopyError::Busy),
                };
                let instant = look(data)?;
                for (path, number) in &instant.files {
                    let kept = kept(links, *number);
                    if !kept.exists() {
                        fs::hard_link(data.join(path), &kept)?;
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
                Ok((instant, snapshots)) => return Ok(Some((instant, snapshots, since.elapsed()))),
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
        let never = || -> Result<Option<StillData>, CopyError> { panic!("the app was stopped") };
        let refused = copies.make(&app.data(), never, &|| false);
        assert!(matches!(refused, Err(CopyError::NoSpace)), "{refused:?}");
        copies.free_bytes = |_| Ok(u64::MAX);
        let ending = copies.make(&app.data(), never, &|| true);
        assert!(matches!(ending, Err(CopyError::Stopped)), "{ending:?}");
        let busy = copies.make(&app.data(), || Err(CopyError::Busy), &|| false);
        assert!(matches!(busy, Err(CopyError::Busy)), "{busy:?}");
        let gone = copies.make(&app.data(), || Ok(None), &|| false).unwrap();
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
}
