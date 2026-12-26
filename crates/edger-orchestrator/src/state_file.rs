//! (EDG-147) The SQLite files that this process keeps open and an operator can
//! replace while it runs: the app secrets vault and the managed database
//! registry. A connection stays with the file it opened, also after another one
//! took its path, so each operation compares the two before it starts.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a new file waits for the transaction of another process on it.
const JOURNAL_WAIT: Duration = Duration::from_secs(1);
const JOURNAL_POLL: Duration = Duration::from_millis(10);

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

/// Whether the database at `path` has no transaction left to undo. SQLite undoes
/// it with the `-journal` that it finds by name, and nothing in it tells whose it
/// is: next to a file that was just put there, it can be of the previous one. One
/// that another process is writing now goes away by itself.
pub(crate) fn settles_without_journal(path: &Path) -> bool {
    let journal = companion(path, "-journal");
    let deadline = Instant::now() + JOURNAL_WAIT;
    while has_content(&journal) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(JOURNAL_POLL);
    }
    true
}

/// The rule of SQLite: a journal that is empty, or that starts with a zero, is
/// one that already ended. What cannot be read counts as content.
fn has_content(journal: &Path) -> bool {
    use std::io::{ErrorKind, Read};
    if std::fs::symlink_metadata(journal).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return false;
    }
    let mut first = [0_u8];
    match std::fs::File::open(journal).and_then(|mut file| file.read(&mut first)) {
        Ok(read) => read > 0 && first[0] != 0,
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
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

    /// The file in use is the one at the path (again).
    pub(crate) fn in_place(&mut self) {
        self.refused = None;
    }
}
