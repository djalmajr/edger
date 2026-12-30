//! (EDG-147) The file of the app secrets vault, followed at its path.
//!
//! [`VaultFile::follow`] runs before each operation, with the connection locked:
//! never inside a transaction. A new file is used only after all of this:
//!
//! 1. it is a regular file in the directory of the vault (the one of the path,
//!    or the one a link of the boot led to);
//! 2. it is complete without a `-wal` or a `-journal` ([`check_alone`]);
//! 3. it has the table of the vault;
//! 4. its mode is 0600, set here as the boot does.
//!
//! Until then the previous connection stays open, so the same file put back is
//! simply in use again. Nothing is ever created at the path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::state_file::{check_alone, FileId, ReplaceLog};

/// The columns of `app_secrets`, and whether each one is of the primary key.
const COLUMNS: [(&str, bool); 6] = [
    ("worker", true),
    ("name", true),
    ("nonce", false),
    ("ciphertext", false),
    ("created_at", false),
    ("updated_at", false),
];

/// Which file the connection of the vault has open.
pub(crate) struct VaultFile {
    path: PathBuf,
    /// Where a link of the boot led to, if the path was one.
    linked_dir: Option<PathBuf>,
    id: FileId,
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
            log: ReplaceLog::new("app secrets vault"),
        })
    }

    /// Whether the file at the path is the one of the connection.
    pub(crate) fn in_place(&self) -> bool {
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

    #[cfg(test)]
    pub(crate) fn refusal(&self) -> &str {
        self.log.reason()
    }

    fn open_new(&self, busy_timeout: Duration) -> Result<(Connection, FileId), String> {
        let real = self.path.canonicalize().map_err(text)?;
        self.check_directory(&real)?;
        let id = FileId::at(&real).ok_or("the file has no identity")?;
        check_alone(&real)?;
        // Without `CREATE`: a file that is gone by now is an error.
        let conn = Connection::open_with_flags(
            &real,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(text)?;
        conn.busy_timeout(busy_timeout).map_err(text)?;
        check_table(&conn)?;
        make_private(&real)?;
        // (EDG-66) A copy from before the versions.
        crate::app_secret_versions::create_table(&conn).map_err(text)?;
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
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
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
