//! (EDG-92) The Deno cache of versions that left the volume.
//!
//! Only the leader calls this, and before it accepts a change: at that point no
//! version can be installed again under a key that is being removed. So the
//! folders are only renamed there, and a thread deletes them later.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use edger_isolation::worker_cache_key;
use rustix::fs::FileType;

use crate::version_dir;

/// Never the end of a [`worker_cache_key`], which ends with its hash.
const SET_ASIDE: &str = ".removed";

/// `roots` are all the worker roots, the ones of the image too, whose apps use
/// the same cache. Nothing here stops the caller.
pub fn clean_stale_deno_cache(first_root: &Path, roots: &[PathBuf]) {
    let Some(cache_root) = std::env::var_os("EDGER_DENO_CACHE_ROOT") else {
        return;
    };
    let Some(cache) = open_own_cache(Path::new(&cache_root), first_root) else {
        return;
    };
    set_aside(&cache, roots);
    let deletion = std::thread::Builder::new()
        .name("deno-cache-cleanup".into())
        .spawn(move || delete_set_aside(&cache));
    if let Err(error) = deletion {
        tracing::warn!(?error, "deno cache: the next start deletes the old folders");
    }
}

/// The cache, only when it is in the place that the chart gives it. One that the
/// operator put anywhere else may be of somebody else too, and a relative one is
/// not one place: each process has it in the folder of its version.
pub(crate) fn open_own_cache(cache_root: &Path, first_root: &Path) -> Option<OwnedFd> {
    if cache_root.is_relative() {
        return None;
    }
    let cache_root = cache_root.canonicalize().ok()?;
    let own = first_root.canonicalize().ok()?.join(".edger/deno-cache");
    if cache_root != own {
        return None;
    }
    version_dir::open_canonical_dir(&cache_root)
        .inspect_err(|error| tracing::warn!(?error, "deno cache: cannot be opened"))
        .ok()
}

/// How many folders were renamed: the ones named by a key that no folder of
/// `roots` has now.
pub(crate) fn set_aside(cache: &OwnedFd, roots: &[PathBuf]) -> usize {
    let listed = keys_on_disk(roots).and_then(|keys| Ok((keys, names(cache)?)));
    let (keys, names) = match listed {
        Ok(listed) => listed,
        Err(error) => {
            tracing::warn!(
                ?error,
                "deno cache: cannot tell what is old; nothing removed"
            );
            return 0;
        }
    };
    let mut renamed = 0;
    for name in &names {
        let Some(key) = name.to_str().filter(|name| is_cache_key(name)) else {
            continue;
        };
        if keys.contains(key) || !is_folder(cache, key) {
            continue;
        }
        let aside = format!("{key}{SET_ASIDE}");
        // Still there from another start: it goes first, and this one next time.
        if !matches!(version_dir::entry_kind(cache, aside.as_ref()), Ok(None)) {
            continue;
        }
        match version_dir::rename_entry(cache, key.as_ref(), cache, aside.as_ref()) {
            Ok(()) => renamed += 1,
            Err(error) => tracing::warn!(?error, "deno cache: an old folder stays"),
        }
    }
    renamed
}

/// How many folders were deleted, the ones that another start left included.
pub(crate) fn delete_set_aside(cache: &OwnedFd) -> usize {
    let names = names(cache).unwrap_or_else(|error| {
        tracing::warn!(?error, "deno cache: cannot be listed; the old folders stay");
        Vec::new()
    });
    let mut deleted = 0;
    for name in names.iter().filter_map(|name| name.to_str()) {
        let key = name.strip_suffix(SET_ASIDE);
        if !key.is_some_and(is_cache_key) || !is_folder(cache, name) {
            continue;
        }
        match version_dir::remove_entry(cache, name.as_ref()) {
            Ok(()) => deleted += 1,
            Err(error) => tracing::warn!(?error, "deno cache: an old folder stays"),
        }
    }
    if deleted > 0 {
        tracing::info!(deleted, "deno cache: the one of versions that left is gone");
    }
    deleted
}

/// The key that each folder of `roots`, or the root itself, would have. What is
/// inside does not matter: a version that does not load keeps its cache.
fn keys_on_disk(roots: &[PathBuf]) -> std::io::Result<HashSet<String>> {
    let mut keys = HashSet::new();
    for root in roots {
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in std::fs::read_dir(&root)? {
            // As the start of a process does: a version can be a link.
            match entry?.path().canonicalize() {
                Ok(dir) => keys.insert(worker_cache_key(&dir)),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
        }
        keys.insert(worker_cache_key(&root));
    }
    Ok(keys)
}

/// Listed by a descriptor of its own: one that was read once is at its end.
fn names(cache: &OwnedFd) -> std::io::Result<Vec<OsString>> {
    let listing = version_dir::open_subdir(cache, ".".as_ref(), version_dir::READ_DIR);
    version_dir::names(&listing.map_err(version_dir::DirError::into_io)?)
}

fn is_folder(cache: &OwnedFd, name: &str) -> bool {
    let kind = version_dir::entry_kind(cache, name.as_ref());
    matches!(kind, Ok(Some(FileType::Directory)))
}

/// Whether `name` has the shape of a [`worker_cache_key`].
fn is_cache_key(name: &str) -> bool {
    let is_hash = |hash: &str| {
        let digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        hash.len() == 16 && hash.bytes().all(digit)
    };
    name.rsplit_once('-')
        .is_some_and(|(folder, hash)| !folder.is_empty() && is_hash(hash))
}
