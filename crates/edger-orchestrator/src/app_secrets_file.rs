//! (EDG-147) The file of the app secrets vault, followed at its path.
//!
//! [`VaultFile::follow`] runs before each operation, with the connection locked:
//! never inside a transaction. A new file is used only after all of this:
//!
//! 1. it is a regular file in the directory of the vault (the one of the path,
//!    or the one a link of the boot led to);
//! 2. no unfinished transaction is next to it;
//! 3. it has the table of the vault, read without its companions;
//! 4. its mode is 0600, set here as the boot does;
//! 5. the `-wal` and `-shm` of the previous file are gone: SQLite finds them by
//!    name and would apply them to the new one.
//!
//! Until then the previous connection stays open, so the same file put back is
//! simply in use again. Nothing is ever created at the path.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::state_file::{companion, settles_without_journal, FileId, ReplaceLog};

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Bytes 18 and 19 of a SQLite file: 2 in WAL mode, 1 otherwise.
const FORMAT: std::ops::Range<usize> = 18..20;
const WAL_FORMAT: u8 = 2;
/// The columns of `app_secrets`, and whether each one is of the primary key.
const COLUMNS: [(&str, bool); 6] = [
    ("worker", true),
    ("name", true),
    ("nonce", false),
    ("ciphertext", false),
    ("created_at", false),
    ("updated_at", false),
];

/// The `-wal` and the `-shm` next to a file.
#[derive(Clone, Copy, Debug, Default)]
struct Companions {
    wal: Option<FileId>,
    shm: Option<FileId>,
}

impl Companions {
    fn at(path: &Path) -> Self {
        Self {
            wal: FileId::at(&companion(path, "-wal")),
            shm: FileId::at(&companion(path, "-shm")),
        }
    }
}

/// Which file the connection of the vault has open.
pub(crate) struct VaultFile {
    path: PathBuf,
    /// Where a link of the boot led to, if the path was one.
    linked_dir: Option<PathBuf>,
    id: FileId,
    /// As the last operation left them.
    companions: Companions,
    log: ReplaceLog,
}

impl VaultFile {
    /// The file at `path` right before the connection of the boot opens it.
    pub(crate) fn before_open(path: &Path) -> Option<FileId> {
        FileId::of(&std::fs::metadata(path).ok()?)
    }

    /// `before` is the answer of [`Self::before_open`]: a file replaced during
    /// the opening is found by the next operation. `None` for what is not a file
    /// (a memory database), and where files have no identity.
    pub(crate) fn opened(path: &Path, before: Option<FileId>) -> Option<Self> {
        let real = path.canonicalize().ok()?;
        let id = before.or_else(|| FileId::at(&real))?;
        Some(Self {
            linked_dir: real.parent().map(Path::to_path_buf),
            path: path.to_path_buf(),
            id,
            companions: Companions::at(&real),
            log: ReplaceLog::new("app secrets vault"),
        })
    }

    /// Whether the file at the path is the one of the connection.
    fn in_place(&self) -> bool {
        Self::before_open(&self.path) == Some(self.id)
    }

    /// Make `conn` the connection of the file at the path. An error leaves it as
    /// it was, and the next operation tries again.
    pub(crate) fn follow(
        &mut self,
        conn: &mut Connection,
        busy_timeout: Duration,
    ) -> Result<(), String> {
        if self.in_place() {
            self.log.in_place();
            return Ok(());
        }
        match self.open_new(busy_timeout) {
            Ok((new, id)) => {
                *conn = new;
                self.id = id;
                self.log.replaced();
                Ok(())
            }
            Err(reason) => {
                self.log.refused(Self::before_open(&self.path), &reason);
                Err(reason)
            }
        }
    }

    /// The end of an operation: remember the companions of the file in use, and
    /// tell whether it is still the one at the path.
    pub(crate) fn end_operation(&mut self) -> bool {
        let companions = self.path.canonicalize().map(|real| Companions::at(&real));
        let in_place = self.in_place();
        if let (true, Ok(companions)) = (in_place, companions) {
            self.companions = companions;
        }
        in_place
    }

    fn open_new(&self, busy_timeout: Duration) -> Result<(Connection, FileId), String> {
        let real = self.path.canonicalize().map_err(text)?;
        self.check_directory(&real)?;
        let (id, wal_mode) = self.check_file(&real)?;
        if !settles_without_journal(&real) {
            return Err("there is an unfinished transaction (-journal) next to the file".into());
        }
        let stale = self.stale_companions(&real, wal_mode)?;
        let own_wal = !stale.contains(&"-wal") && Companions::at(&real).wal.is_some();
        if !own_wal {
            // Before anything is removed. Its own `-wal` may still have the
            // table, and then the check below is the one that counts.
            let alone = Connection::open_with_flags(
                immutable_uri(&real),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )
            .map_err(text)?;
            check_table(&alone)?;
        }
        make_private(&real)?;
        for suffix in stale {
            match std::fs::remove_file(companion(&real, suffix)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(text(error));
                }
                _ => {}
            }
        }
        // Without `CREATE`: a file that is gone by now is an error.
        let conn = Connection::open_with_flags(
            &real,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(text)?;
        if wal_mode {
            // The vault never asks for WAL. Out of it, no other instance has to
            // tell whose `-wal` is there. When somebody else uses the file it
            // stays in WAL mode, which works too.
            conn.busy_timeout(Duration::ZERO).map_err(text)?;
            let _ = conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()));
        }
        conn.busy_timeout(busy_timeout).map_err(text)?;
        check_table(&conn)?;
        if Self::before_open(&self.path) != Some(id) {
            return Err("the file was replaced again".into());
        }
        Ok((conn, id))
    }

    fn check_directory(&self, real: &Path) -> Result<(), String> {
        let own = self
            .path
            .parent()
            .map(|dir| {
                if dir.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    dir
                }
            })
            .and_then(|dir| dir.canonicalize().ok());
        let dir = real.parent();
        if dir.is_some() && (dir == own.as_deref() || dir == self.linked_dir.as_deref()) {
            Ok(())
        } else {
            Err("the file is a link to another directory".into())
        }
    }

    /// The identity of the file and whether it is in WAL mode.
    fn check_file(&self, real: &Path) -> Result<(FileId, bool), String> {
        let metadata = std::fs::symlink_metadata(real).map_err(text)?;
        if !metadata.is_file() {
            return Err("it is not a regular file".into());
        }
        let id = FileId::of(&metadata).ok_or("the file has no identity")?;
        let mut header = [0_u8; 20];
        std::fs::File::open(real)
            .and_then(|mut file| file.read_exact(&mut header))
            .map_err(text)?;
        if !header.starts_with(MAGIC) {
            return Err("it is not a SQLite database".into());
        }
        Ok((id, header[FORMAT].contains(&WAL_FORMAT)))
    }

    /// The companions that are not of the new file. A file out of WAL mode has
    /// none. For one in WAL mode, they are the ones the previous file had; when
    /// it was not seen with any, whose `-wal` this is cannot be known.
    fn stale_companions(&self, real: &Path, wal_mode: bool) -> Result<Vec<&'static str>, String> {
        let there = Companions::at(real);
        let stale_wal = there.wal.is_some() && (!wal_mode || there.wal == self.companions.wal);
        if there.wal.is_some() && !stale_wal && self.companions.wal.is_none() {
            return Err(
                "the file is in WAL mode and the -wal next to it may be of the previous file; put a copy made with VACUUM INTO, or remove the -wal"
                    .into(),
            );
        }
        // The `-shm` only describes a `-wal`.
        let stale_shm = there.shm.is_some()
            && (stale_wal || there.wal.is_none() || there.shm == self.companions.shm);
        let mut stale = Vec::new();
        if stale_wal {
            stale.push("-wal");
        }
        if stale_shm {
            stale.push("-shm");
        }
        Ok(stale)
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// A connection that reads the file alone: no lock, no `-wal`, no `-journal`.
fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'/' | b'.' | b'-' | b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => {
                uri.push(char::from(*byte));
            }
            other => {
                let _ = write!(uri, "%{other:02X}");
            }
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn check_table(conn: &Connection) -> Result<(), String> {
    let mut statement = conn
        .prepare("SELECT name, pk > 0 FROM pragma_table_info('app_secrets')")
        .map_err(text)?;
    let found = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .and_then(Iterator::collect::<Result<Vec<(String, bool)>, _>>)
        .map_err(text)?;
    let complete = found.len() == COLUMNS.len()
        && COLUMNS
            .iter()
            .all(|(name, key)| found.iter().any(|(there, pk)| there == name && pk == key));
    if complete {
        Ok(())
    } else {
        Err("it does not have the table of the vault".into())
    }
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
