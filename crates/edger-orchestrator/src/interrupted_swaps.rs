//! EDG-187: what an interrupted swap left on disk.
//!
//! A `previous-` entry is a version whose swap did not finish: it goes back
//! to its place. A `removed-` entry is gone for good. Anything else in
//! `.edger-swaps` is from before the names said what they meant, and stays
//! for the operator to look at. The leader only, before the index is loaded:
//! an error here is a `warn`, never a failed start.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::version_dir;

const SWAPS: &str = ".edger-swaps";
const INSTALL_PREFIX: &[u8] = b".edger-install-";

/// Why an entry is in `.edger-swaps`, written in front of its name:
/// `previous-<folder>-<id>` or `removed-<folder>-<id>`. The folder can have any
/// byte that the file system takes. The id is [`ID_LEN`] hexadecimal digits: the name
/// is not longer than `<folder>-<uuid>`, the one of the versions before EDG-187, so it
/// fits wherever that one did, and that one never reads as one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwapIntent {
    /// The version to put back when the swap does not finish.
    Previous,
    /// Gone for good.
    Removed,
}

impl SwapIntent {
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Previous => b"previous-",
            Self::Removed => b"removed-",
        }
    }

    /// A new name for `folder`.
    pub(crate) fn name_for(self, folder: &OsStr) -> OsString {
        let mut name = OsStr::from_bytes(self.prefix()).to_os_string();
        name.push(folder);
        name.push("-");
        name.push(&uuid::Uuid::new_v4().simple().to_string()[..ID_LEN]);
        name
    }

    /// `path`, which has a name of [`Self::name_for`], with this intent.
    fn renamed(self, path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?;
        let (now, _) = Self::read(name)?;
        let mut renamed = self.prefix().to_vec();
        renamed.extend_from_slice(&name.as_bytes()[now.prefix().len()..]);
        Some(path.with_file_name(OsStr::from_bytes(&renamed)))
    }

    /// The intent and the folder of a name made by [`Self::name_for`].
    pub(crate) fn read(name: &OsStr) -> Option<(Self, &OsStr)> {
        let bytes = name.as_bytes();
        let (intent, rest) = [Self::Previous, Self::Removed]
            .into_iter()
            .find_map(|intent| Some((intent, bytes.strip_prefix(intent.prefix())?)))?;
        let (folder, id) = rest.split_at(rest.len().checked_sub(ID_LEN + 1)?);
        let is_id = id
            .strip_prefix(b"-")?
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        (is_id && !folder.is_empty()).then(|| (intent, OsStr::from_bytes(folder)))
    }
}

const ID_LEN: usize = 24;

/// The moment an install or a deletion of `target` is done: no `previous-` of its folder
/// is left, or the next start would put it back over what was done. That takes in the
/// one of an earlier operation that failed and could not put it back. `swap` is the one
/// of this operation; after an error it has the name that the entry has.
pub(crate) fn confirm_swaps(target: &Path, swap: Option<&mut PathBuf>) -> std::io::Result<()> {
    if let Some(swap) = swap {
        *swap = rename_as(swap, SwapIntent::Removed)?;
    }
    let (Some(parent), Some(folder)) = (target.parent(), target.file_name()) else {
        return Err(std::io::Error::other("a version without a folder"));
    };
    let entries = match std::fs::read_dir(parent.join(SWAPS)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // All of them before the first rename, which could hide one from the listing.
        entries => entries?.collect::<std::io::Result<Vec<_>>>()?,
    };
    for entry in entries {
        let path = entry.path();
        if path.file_name().and_then(SwapIntent::read) == Some((SwapIntent::Previous, folder)) {
            rename_as(&path, SwapIntent::Removed)?;
        }
    }
    Ok(())
}

/// Gives the entry the name of another intent. One that has it already stays.
pub(crate) fn rename_as(path: &Path, intent: SwapIntent) -> std::io::Result<PathBuf> {
    let renamed = intent
        .renamed(path)
        .ok_or_else(|| std::io::Error::other("not the name of a swap"))?;
    if renamed != path {
        std::fs::rename(path, &renamed)?;
    }
    Ok(renamed)
}

/// Where the leader lock does not work, nothing says that this instance is alone, and a
/// swap of another one in progress looks like an interrupted one: only tell the operator.
pub fn report_interrupted_swaps(roots: &[PathBuf]) {
    for (dir, _) in roots.iter().map(|root| swaps_place(root)) {
        let swaps = dir.join(SWAPS);
        if std::fs::read_dir(&swaps).is_ok_and(|mut entries| entries.next().is_some()) {
            tracing::warn!(
                path = %swaps.display(),
                "interrupted swaps: without the leader lock nothing here is restored or removed; look at it by hand"
            );
        }
    }
}

/// Clean every root, in the order given. Never fails. Only with the leader lock.
pub fn clean_interrupted_swaps(roots: &[PathBuf]) {
    for (dir, only) in roots.iter().map(|root| swaps_place(root)) {
        clean_root(&dir, only.as_deref());
    }
}

/// The directory where the swaps of a root are. A root that is itself an app has them
/// next to it, where its operations put them, and only the ones of its folder are its
/// own. One that is not there may be an app that a swap took out of its place.
fn swaps_place(root: &Path) -> (PathBuf, Option<OsString>) {
    let is_app = !root.exists() || crate::manifest_loader::is_worker_dir(root);
    match (root.parent(), root.file_name()) {
        (Some(parent), Some(folder)) if is_app => {
            let here = parent.as_os_str().is_empty();
            let parent = if here { Path::new(".") } else { parent };
            (parent.to_path_buf(), Some(folder.to_os_string()))
        }
        _ => (root.to_path_buf(), None),
    }
}

/// `only` is the folder to look at in a directory that is not a root: the rest there is
/// not of this instance.
fn clean_root(root: &Path, only: Option<&OsStr>) {
    // A listing needs a real descriptor: the one that follows a link to
    // the root is opened with O_PATH, and a listing consumes its offset.
    let canonical = match std::fs::canonicalize(root) {
        Ok(canonical) => canonical,
        // The folder of the core versions exists only after the first install there.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(path = %root.display(), error = %error, "interrupted swaps: root cannot be read");
            return;
        }
    };
    let Ok(root_dir) = version_dir::open_canonical_dir(&canonical) else {
        tracing::warn!(path = %root.display(), "interrupted swaps: root cannot be opened");
        return;
    };
    let swaps = root.join(SWAPS);
    match std::fs::symlink_metadata(&swaps) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            path = %swaps.display(),
            error = %error,
            "interrupted swaps: cannot tell what .edger-swaps is; leaving it"
        ),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                tracing::warn!(
                    path = %swaps.display(),
                    "interrupted swaps: .edger-swaps is a link or a file, not a directory; leaving it"
                );
            } else {
                clean_swaps(&root_dir, &swaps, only);
            }
        }
    }
    if only.is_none() {
        clean_install_temps(&root_dir, root);
    }
}

fn clean_install_temps(root_dir: &std::os::fd::OwnedFd, root: &Path) {
    let Ok(names) = version_dir::names(root_dir) else {
        tracing::warn!(path = %root.display(), "interrupted swaps: cannot list the root");
        return;
    };
    for name in names {
        if !name.as_bytes().starts_with(INSTALL_PREFIX) {
            continue;
        }
        match version_dir::remove_entry(root_dir, &name) {
            Ok(()) => tracing::info!(
                path = %root.join(&name).display(),
                "interrupted install staging removed"
            ),
            Err(error) => tracing::warn!(
                path = %root.join(&name).display(),
                error = %error,
                "interrupted swaps: install staging could not be removed; remove it by hand"
            ),
        }
    }
}

fn clean_swaps(root_dir: &std::os::fd::OwnedFd, swaps: &Path, only: Option<&OsStr>) {
    restore_previous(root_dir, swaps, only);
    remove_removed(swaps, only);
    let empty = version_dir::open_canonical_dir(swaps)
        .and_then(|swaps_dir| version_dir::names(&swaps_dir))
        .is_ok_and(|names| names.is_empty());
    if empty {
        if let Err(error) = version_dir::remove_entry(root_dir, OsStr::new(SWAPS)) {
            tracing::warn!(
                path = %swaps.display(),
                error = %error,
                "interrupted swaps: the empty .edger-swaps could not be removed"
            );
        }
    }
}

/// A fresh descriptor per phase: a listing consumes the offset of the
/// descriptor it reads, so a reused one would look empty.
fn open_swaps(swaps: &Path) -> Option<std::os::fd::OwnedFd> {
    match version_dir::open_canonical_dir(swaps) {
        Ok(fd) => Some(fd),
        Err(error) => {
            tracing::warn!(
                path = %swaps.display(),
                error = %error,
                "interrupted swaps: .edger-swaps cannot be opened without following a link; leaving it"
            );
            None
        }
    }
}

fn restore_previous(root_dir: &std::os::fd::OwnedFd, swaps: &Path, only: Option<&OsStr>) {
    let Some(swaps_dir) = open_swaps(swaps) else {
        return;
    };
    let Ok(names) = version_dir::names(&swaps_dir) else {
        tracing::warn!(
            path = %swaps.display(),
            "interrupted swaps: cannot list .edger-swaps"
        );
        return;
    };
    let previous: Vec<(&OsString, &OsStr)> = names
        .iter()
        .filter_map(|name| match SwapIntent::read(name)? {
            (SwapIntent::Previous, folder) => Some((name, folder)),
            _ => None,
        })
        .filter(|(_, folder)| only.is_none_or(|only| *folder == only))
        .collect();
    let mut counts: HashMap<&OsStr, usize> = HashMap::new();
    for (_, folder) in &previous {
        *counts.entry(folder).or_default() += 1;
    }
    for (name, folder) in &previous {
        if counts[folder] > 1 {
            tracing::warn!(
                path = %swaps.join(name).display(),
                "interrupted swaps: two previous versions of one folder; leaving both"
            );
            continue;
        }
        restore_one(root_dir, swaps, name, folder);
    }
}

fn restore_one(root_dir: &std::os::fd::OwnedFd, swaps: &Path, name: &OsStr, destination: &OsStr) {
    let Some(swaps_dir) = open_swaps(swaps) else {
        return;
    };
    match version_dir::entry_kind(root_dir, destination) {
        Ok(Some(_)) | Err(version_dir::DirError::Link) => {
            // The swap already moved the new version in: move it aside as
            // removed, then bring the previous one back.
            let aside = SwapIntent::Removed.name_for(destination);
            if let Err(error) = version_dir::rename_entry(root_dir, destination, &swaps_dir, &aside)
            {
                tracing::warn!(
                    path = %swaps.join(name).display(),
                    error = %error,
                    "interrupted swaps: the version in place could not be moved aside; leaving the previous version"
                );
                return;
            }
            match version_dir::rename_entry(&swaps_dir, name, root_dir, destination) {
                Ok(()) => {
                    let _ = version_dir::remove_entry(&swaps_dir, &aside);
                    tracing::info!(
                        path = %swaps.join(name).display(),
                        "interrupted swap: previous version restored"
                    );
                }
                Err(error) => {
                    // The version in place is aside and gone from its place:
                    // put it back rather than leave the folder empty.
                    let _ = version_dir::rename_entry(&swaps_dir, &aside, root_dir, destination);
                    tracing::warn!(
                        path = %swaps.join(name).display(),
                        error = %error,
                        "interrupted swaps: previous version could not be restored; leaving both"
                    );
                }
            }
        }
        Ok(None) => match version_dir::rename_entry(&swaps_dir, name, root_dir, destination) {
            Ok(()) => tracing::info!(
                path = %swaps.join(name).display(),
                "interrupted swap: previous version restored"
            ),
            Err(error) => tracing::warn!(
                path = %swaps.join(name).display(),
                error = %error,
                "interrupted swaps: previous version could not be restored; leaving it"
            ),
        },
        Err(error) => tracing::warn!(
            path = %swaps.join(name).display(),
            error = %error.into_io(),
            "interrupted swaps: cannot tell whether the destination exists; leaving the previous version"
        ),
    }
}

fn remove_removed(swaps: &Path, only: Option<&OsStr>) {
    let Some(swaps_dir) = open_swaps(swaps) else {
        return;
    };
    let Ok(names) = version_dir::names(&swaps_dir) else {
        return;
    };
    for name in names {
        let path = swaps.join(&name);
        let read = SwapIntent::read(&name);
        if only.is_some() && read.map(|(_, folder)| folder) != only {
            continue;
        }
        match read {
            Some((SwapIntent::Removed, _)) => match version_dir::remove_entry(&swaps_dir, &name) {
                Ok(()) => tracing::info!(
                    path = %path.display(),
                    "interrupted swap: what was left of a removed version is gone"
                ),
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "interrupted swaps: removed version could not be removed; remove it by hand"
                ),
            },
            None => tracing::warn!(
                path = %path.display(),
                "interrupted swaps: the name does not say whether this version was replaced or removed; look at it, and remove it by hand"
            ),
            Some((SwapIntent::Previous, _)) => {}
        }
    }
}
