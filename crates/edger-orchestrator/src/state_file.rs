//! (EDG-147) The SQLite files that this process keeps open and an operator can
//! replace while it runs: the app secrets vault and the managed database
//! registry. A connection stays with the file it opened, also after another one
//! took its path, so each operation compares the two before it starts.

use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// Which file it is, whatever its name. The number is not used again while a
/// connection has the file open, even a deleted one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    #[cfg(unix)]
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }

    /// Without an identity there is nothing to compare: the file of the boot
    /// stays in use.
    #[cfg(not(unix))]
    pub(crate) fn of(_metadata: &std::fs::Metadata) -> Option<Self> {
        None
    }

    /// The file at `path` itself; a link has an identity of its own.
    pub(crate) fn at(path: &Path) -> Option<Self> {
        Self::of(&std::fs::symlink_metadata(path).ok()?)
    }
}

/// The name SQLite gives to a companion of the database at `path`.
pub(crate) fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// What SQLite writes at the start of a file. Bytes 18 and 19 are 2 in WAL mode.
const MAGIC: &[u8] = b"SQLite format 3\0";

/// Whether a database that was just put at `path` is all in its own file.
///
/// SQLite finds the `-wal` and the `-journal` by name, and nothing in them tells
/// whose they are: next to a new file they can be of the previous one, and would
/// be applied to it. A file in WAL mode may still wait for its `-wal`. So all of
/// these are refused, and nothing is removed, moved or changed here.
///
/// Only the file itself is opened: to close a companion that a connection of this
/// process has open would release its POSIX locks.
pub(crate) fn check_alone(path: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("it is not a regular file".into());
    }
    let mut header = [0_u8; 20];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|error| error.to_string())?;
    if !header.starts_with(MAGIC) {
        return Err("it is not a SQLite database".into());
    }
    if header[18..].contains(&2) {
        return Err(
            "it is in WAL mode; put a backup made with VACUUM INTO or by the state export".into(),
        );
    }
    let size = |suffix| match std::fs::symlink_metadata(companion(path, suffix)) {
        Ok(metadata) => Some(metadata.len()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(u64::MAX),
    };
    // An empty `-wal` has nothing to apply, but the `-shm` of a process that uses
    // it still has the size of the previous database.
    let left = match (size("-wal"), size("-shm"), size("-journal")) {
        (Some(1..), _, _) | (Some(0), Some(_), _) => "-wal",
        (_, _, Some(1..)) => "-journal",
        _ => return Ok(()),
    };
    Err(format!(
        "there is a {left} next to it, which may be of the previous file; if it is still there after a moment (a change in progress has one too), move the -wal, the -shm and the -journal away, and put a backup made with VACUUM INTO or by the state export"
    ))
}

/// Says once why a file cannot be used, and once that another one is in use.
#[derive(Debug)]
pub(crate) struct ReplaceLog {
    store: &'static str,
    refused: Option<(Option<FileId>, String)>,
}

impl ReplaceLog {
    pub(crate) fn new(store: &'static str) -> Self {
        Self {
            store,
            refused: None,
        }
    }

    pub(crate) fn refused(&mut self, file: Option<FileId>, reason: &str) {
        let now = (file, reason.to_owned());
        if self.refused.as_ref() != Some(&now) {
            tracing::warn!(
                store = self.store,
                reason,
                "the file is not the one in use any more and the one in its place cannot be used; every operation fails until it can"
            );
            self.refused = Some(now);
        }
    }

    pub(crate) fn replaced(&mut self) {
        tracing::info!(
            store = self.store,
            "the file was replaced; using the new one"
        );
        self.refused = None;
    }

    #[cfg(test)]
    pub(crate) fn reason(&self) -> &str {
        self.refused.as_ref().map_or("", |(_, reason)| reason)
    }

    /// The file in use is the one at the path (again).
    pub(crate) fn in_place(&mut self) {
        self.refused = None;
    }
}
