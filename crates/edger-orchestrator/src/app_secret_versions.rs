//! The versions of an app secret (EDG-66).
//!
//! `app_secrets` keeps the value in use, exactly as before, and is the only table
//! that an older EdgeR knows. Next to it, `app_secret_versions` has every value
//! that this EdgeR wrote, the one in use included, each under a number that never
//! has another value: an app version that asks for a number gets the same value
//! after a rotation, a restart or a rollback.
//!
//! `mark` is the nonce of the row of `app_secrets` that the version was written
//! with, so the version in use is the one with the mark of that row. A row without
//! a version is of an older EdgeR: it has the number after the last one, which
//! [`adopt`] gives to it before the next write.
//!
//! A version has a value or, since EDG-69, a [`SecretReference`]: where the value is
//! in an external vault. Both are sealed, each under a name of its own, so that an
//! older EdgeR does not take a reference for a value: it finds a secret that it cannot
//! decrypt, and leaves the variable out.
//!
//! The functions run inside an operation of the vault: a change, or a read.

use std::collections::BTreeSet;

use edger_core::{CoreError, SecretReference};
use rusqlite::{params, Connection, OptionalExtension};
use zeroize::Zeroizing;

use crate::app_secrets::{db_err, decrypt, encrypt, KEY_LEN, NONCE_LEN};

type Key = Zeroizing<[u8; KEY_LEN]>;

/// The newest values that a secret keeps. One that an installed version of the
/// app asks for stays too, however old.
pub const MAX_SECRET_VERSIONS: usize = 10;

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppSecretVersion {
    pub version: u32,
    /// Unix seconds.
    pub created_at: i64,
    /// (EDG-69) Where the value is, for a version of an external vault.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<SecretReference>,
}

/// What a version has.
pub(crate) enum Stored {
    Value(Zeroizing<String>),
    Reference(SecretReference),
}

/// The authenticated name of a reference. The name of a version ends in digits.
fn as_reference(name: &str) -> String {
    format!("{name}\0reference")
}

impl Stored {
    pub(crate) fn seal(
        &self,
        key: &Key,
        worker: &str,
        name: &str,
    ) -> Result<([u8; NONCE_LEN], Vec<u8>), CoreError> {
        match self {
            Self::Value(value) => encrypt(key, worker, name, value),
            Self::Reference(reference) => {
                let text = serde_json::to_string(reference).map_err(|_| {
                    CoreError::new("STORE_ERROR", "the reference cannot be written")
                })?;
                encrypt(key, worker, &as_reference(name), &text)
            }
        }
    }

    /// The error of a value when it is neither.
    pub(crate) fn open(
        key: &Key,
        worker: &str,
        name: &str,
        nonce: &[u8],
        ciphertext: &[u8],
    ) -> Result<Self, CoreError> {
        match decrypt(key, worker, name, nonce, ciphertext) {
            Ok(value) => Ok(Self::Value(value)),
            Err(error) => open_reference(key, worker, name, nonce, ciphertext)
                .map(Self::Reference)
                .ok_or(error),
        }
    }
}

/// The reference, for a list: a value is never decrypted for it.
pub(crate) fn open_reference(
    key: &Key,
    worker: &str,
    name: &str,
    nonce: &[u8],
    ciphertext: &[u8],
) -> Option<SecretReference> {
    let text = decrypt(key, worker, &as_reference(name), nonce, ciphertext).ok()?;
    let reference: SecretReference = serde_json::from_str(&text).ok()?;
    reference.validate().is_ok().then_some(reference)
}

/// Also for a file that took the place of the vault, which may be older.
pub(crate) fn create_table(conn: &Connection) -> rusqlite::Result<()> {
    // Without a value (`nonce` null) a row only holds its number: it was removed.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_secret_versions (
            worker TEXT NOT NULL,
            name TEXT NOT NULL,
            version INTEGER NOT NULL,
            mark BLOB NOT NULL,
            nonce BLOB,
            ciphertext BLOB,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (worker, name, version)
        );",
    )
}

/// The row of `app_secrets`.
struct InUse {
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    updated_at: i64,
    /// `None` when an older EdgeR wrote it.
    version: Option<u32>,
}

fn in_use(conn: &Connection, worker: &str, name: &str) -> Result<Option<InUse>, CoreError> {
    conn.query_row(
        "SELECT s.nonce, s.ciphertext, s.updated_at, v.version FROM app_secrets s \
         LEFT JOIN app_secret_versions v \
             ON v.worker = s.worker AND v.name = s.name AND v.mark = s.nonce \
         WHERE s.worker = ?1 AND s.name = ?2",
        params![worker, name],
        |row| {
            Ok(InUse {
                nonce: row.get(0)?,
                ciphertext: row.get(1)?,
                updated_at: row.get(2)?,
                version: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

/// The highest number that the secret ever had here, 0 without one.
fn last(conn: &Connection, worker: &str, name: &str) -> Result<u32, CoreError> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM app_secret_versions \
         WHERE worker = ?1 AND name = ?2",
        params![worker, name],
        |row| row.get(0),
    )
    .map_err(db_err)
}

/// The authenticated name of a version: a value moved to another number does not
/// decrypt. A name of a secret has no NUL.
fn numbered(name: &str, version: u32) -> String {
    format!("{name}\0{version}")
}

fn insert(
    conn: &Connection,
    worker: &str,
    name: &str,
    version: u32,
    mark: &[u8],
    value: Option<(&[u8], &[u8])>,
    created_at: i64,
) -> Result<(), CoreError> {
    conn.execute(
        "INSERT INTO app_secret_versions \
             (worker, name, version, mark, nonce, ciphertext, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            worker,
            name,
            version,
            mark,
            value.map(|(nonce, _)| nonce),
            value.map(|(_, ciphertext)| ciphertext),
            created_at
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

/// Before a write: the value in use gets its number, when it has none.
pub(crate) fn adopt(
    conn: &Connection,
    key: &Key,
    worker: &str,
    name: &str,
) -> Result<(), CoreError> {
    let Some(row) = in_use(conn, worker, name)? else {
        return Ok(());
    };
    if row.version.is_some() {
        return Ok(());
    }
    let version = last(conn, worker, name)? + 1;
    let value = match Stored::open(key, worker, name, &row.nonce, &row.ciphertext) {
        Ok(stored) => Some(stored.seal(key, worker, &numbered(name, version))?),
        // Another master key: nobody could read it, and the write replaces it.
        Err(error) => {
            tracing::warn!(
                worker,
                secret = name,
                "the replaced app secret is lost: {error}"
            );
            None
        }
    };
    let value = value
        .as_ref()
        .map(|(nonce, ciphertext)| (nonce.as_slice(), ciphertext.as_slice()));
    insert(
        conn,
        worker,
        name,
        version,
        &row.nonce,
        value,
        row.updated_at,
    )
}

/// After the write of the row with the nonce `mark`: `stored` is the next version.
/// The oldest ones above [`MAX_SECRET_VERSIONS`] leave, but the ones in `keep`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record(
    conn: &Connection,
    key: &Key,
    worker: &str,
    name: &str,
    stored: &Stored,
    mark: &[u8],
    now: i64,
    keep: &BTreeSet<u32>,
) -> Result<u32, CoreError> {
    let version = last(conn, worker, name)? + 1;
    let (nonce, ciphertext) = stored.seal(key, worker, &numbered(name, version))?;
    insert(
        conn,
        worker,
        name,
        version,
        mark,
        Some((&nonce, &ciphertext)),
        now,
    )?;
    for old in kept(conn, None, worker, name)?
        .iter()
        .skip(MAX_SECRET_VERSIONS)
    {
        if !keep.contains(&old.version) {
            conn.execute(
                "DELETE FROM app_secret_versions \
                 WHERE worker = ?1 AND name = ?2 AND version = ?3",
                params![worker, name, old.version],
            )
            .map_err(db_err)?;
        }
    }
    Ok(version)
}

/// The versions that still have a value, the newest first. With the key, the ones of
/// an external vault say where it is.
fn kept(
    conn: &Connection,
    key: Option<&Key>,
    worker: &str,
    name: &str,
) -> Result<Vec<AppSecretVersion>, CoreError> {
    let mut statement = conn
        .prepare(
            "SELECT version, created_at, nonce, ciphertext FROM app_secret_versions \
             WHERE worker = ?1 AND name = ?2 AND nonce IS NOT NULL ORDER BY version DESC",
        )
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![worker, name], |row| {
            let version = row.get(0)?;
            let (nonce, ciphertext): (Vec<u8>, Vec<u8>) = (row.get(2)?, row.get(3)?);
            Ok(AppSecretVersion {
                version,
                created_at: row.get(1)?,
                reference: key.and_then(|key| {
                    open_reference(key, worker, &numbered(name, version), &nonce, &ciphertext)
                }),
            })
        })
        .map_err(db_err)?;
    rows.collect::<Result<_, _>>().map_err(db_err)
}

/// The number of the value in use and every version that can be asked for, the
/// newest first. `None` for a secret that is not there.
pub(crate) fn numbers(
    conn: &Connection,
    key: &Key,
    worker: &str,
    name: &str,
) -> Result<Option<(u32, Vec<AppSecretVersion>)>, CoreError> {
    let Some(row) = in_use(conn, worker, name)? else {
        return Ok(None);
    };
    let mut versions = kept(conn, Some(key), worker, name)?;
    let version = match row.version {
        Some(version) => version,
        None => {
            let version = last(conn, worker, name)? + 1;
            let reference = open_reference(key, worker, name, &row.nonce, &row.ciphertext);
            versions.insert(
                0,
                AppSecretVersion {
                    version,
                    created_at: row.updated_at,
                    reference,
                },
            );
            version
        }
    };
    Ok(Some((version, versions)))
}

/// What one version has. A removed secret has none.
pub(crate) fn read(
    conn: &Connection,
    key: &Key,
    worker: &str,
    name: &str,
    version: u32,
) -> Result<Option<Stored>, CoreError> {
    let Some(row) = in_use(conn, worker, name)? else {
        return Ok(None);
    };
    if row.version.is_none() && version == last(conn, worker, name)? + 1 {
        return Stored::open(key, worker, name, &row.nonce, &row.ciphertext).map(Some);
    }
    let stored: Option<(Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT nonce, ciphertext FROM app_secret_versions \
             WHERE worker = ?1 AND name = ?2 AND version = ?3 AND nonce IS NOT NULL",
            params![worker, name, version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    stored
        .map(|(nonce, ciphertext)| {
            Stored::open(key, worker, &numbered(name, version), &nonce, &ciphertext)
        })
        .transpose()
}

/// With the row of the secret, in one change: no value stays, and the last number
/// does, so that a secret of the same name never has it again.
pub(crate) fn forget(conn: &Connection, worker: &str, name: &str) -> Result<(), CoreError> {
    let Some(row) = in_use(conn, worker, name)? else {
        return Ok(());
    };
    let mut version = last(conn, worker, name)?;
    if row.version.is_none() {
        version += 1;
        insert(
            conn,
            worker,
            name,
            version,
            &row.nonce,
            None,
            row.updated_at,
        )?;
    }
    conn.execute(
        "DELETE FROM app_secret_versions WHERE worker = ?1 AND name = ?2 AND version < ?3",
        params![worker, name, version],
    )
    .map_err(db_err)?;
    conn.execute(
        "UPDATE app_secret_versions SET nonce = NULL, ciphertext = NULL \
         WHERE worker = ?1 AND name = ?2",
        params![worker, name],
    )
    .map_err(db_err)?;
    Ok(())
}
