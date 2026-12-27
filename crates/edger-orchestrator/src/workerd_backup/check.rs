//! Whether a copy agrees with itself, before anybody can take it for a good one
//! (EDG-163).
//!
//! This reads what workerd writes: the index of R2 has the size and the MD5 of
//! each file, the one of KV has only the names. With a format that it does not
//! know, there is no copy.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use md5::{Digest, Md5};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use super::{CopyError, File};

/// Of everything that `from` gives. MD5 only because the index of R2 has it: it
/// says whether a copy is whole, and nothing about who wrote it.
fn md5(mut from: impl Read) -> io::Result<[u8; 16]> {
    let mut hash = Md5::new();
    io::copy(&mut from, &mut hash)?;
    Ok(hash.finalize().into())
}

fn hex(digest: [u8; 16]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `r2/objects/<name>`.
#[derive(Deserialize)]
struct Object {
    etag: String,
    blobs: Vec<(String, u64)>,
}

/// `r2/uploads/<name>`: the parts of an object that is not complete, each one
/// with its MD5, its size and its file.
#[derive(Deserialize)]
struct Upload {
    parts: BTreeMap<String, (String, u64, String)>,
}

pub(super) struct Check<'a> {
    pub copy: &'a Path,
    /// The files at the instant of the copy.
    pub noted: &'a BTreeMap<PathBuf, File>,
    pub stop: &'a dyn Fn() -> bool,
}

fn unsound<T>(file: &Path, why: &'static str) -> Result<T, CopyError> {
    Err(CopyError::Unsound(file.to_path_buf(), why))
}

/// The files of `directory`, which may not exist.
fn files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(directory) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        entries => entries?.map(|entry| Ok(entry?.path())).collect(),
    }
}

impl Check<'_> {
    pub(super) fn run(&self) -> Result<(), CopyError> {
        self.r2()?;
        self.kv()
    }

    /// The file `name` of an index, with the size that it has to have.
    fn sized(&self, directory: &str, name: &str, bytes: Option<u64>) -> Result<PathBuf, CopyError> {
        if (self.stop)() {
            return Err(CopyError::Stopped);
        }
        let file = Path::new(directory).join(name);
        let plain = |part| matches!(part, Component::Normal(_));
        if name.is_empty() || !Path::new(name).components().all(plain) {
            return unsound(&file, "the index has a strange name");
        }
        let Some(bytes) = bytes.or_else(|| self.noted.get(&file).map(|file| file.bytes)) else {
            return unsound(&file, "it is in the index and does not exist");
        };
        match fs::metadata(self.copy.join(&file)) {
            Ok(found) if found.len() == bytes => Ok(self.copy.join(file)),
            Ok(_) => unsound(&file, "it does not have the size that it should"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                unsound(&file, "it is in the index and does not exist")
            }
            Err(err) => Err(err.into()),
        }
    }

    fn digest(&self, name: &str, bytes: u64) -> Result<[u8; 16], CopyError> {
        Ok(md5(fs::File::open(self.sized(
            "r2/blobs",
            name,
            Some(bytes),
        )?)?)?)
    }

    fn r2(&self) -> Result<(), CopyError> {
        const CONTENT: &str = "it does not have the content that the index says";
        for path in files(&self.copy.join("r2/objects"))? {
            let file = path.strip_prefix(self.copy).unwrap_or(&path);
            let Ok(object) = serde_json::from_slice::<Object>(&fs::read(&path)?) else {
                return unsound(file, "it is not the description of an object");
            };
            let digests: Vec<_> = object
                .blobs
                .iter()
                .map(|(name, bytes)| self.digest(name, *bytes))
                .collect::<Result<_, _>>()?;
            // Of one that came in parts, it is the MD5 of the ones of the parts.
            let etag = match (object.etag.contains('-'), digests.as_slice()) {
                (false, [digest]) => hex(*digest),
                _ => format!("{}-{}", hex(md5(&*digests.concat())?), digests.len()),
            };
            if etag != object.etag {
                return unsound(file, CONTENT);
            }
        }
        for path in files(&self.copy.join("r2/uploads"))? {
            let file = path.strip_prefix(self.copy).unwrap_or(&path);
            let Ok(upload) = serde_json::from_slice::<Upload>(&fs::read(&path)?) else {
                return unsound(file, "it is not the description of an upload");
            };
            for (etag, bytes, name) in upload.parts.values() {
                // To give up an upload, workerd deletes the parts first.
                let blob = Path::new("r2/blobs").join(name);
                if self.noted.contains_key(&blob) && hex(self.digest(name, *bytes)?) != *etag {
                    return unsound(file, CONTENT);
                }
            }
        }
        Ok(())
    }

    fn kv(&self) -> Result<(), CopyError> {
        for path in files(&self.copy.join("kv/KVNamespace"))? {
            let is_database = path.extension().is_some_and(|kind| kind == "sqlite");
            if !is_database || path.ends_with("metadata.sqlite") {
                continue;
            }
            // Not read-only, which would leave the files of its log behind.
            let index = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            // Stopped before its first use, it has no table yet.
            if !index.table_exists(None, "entries")? {
                continue;
            }
            let mut query = index.prepare("SELECT blob FROM entries WHERE blob IS NOT NULL")?;
            let names = query.query_map([], |row| row.get::<_, String>(0))?;
            for name in names {
                self.sized("kv/blobs", &name?, None)?;
            }
        }
        Ok(())
    }
}
