//! Refusal of a version directory with a symbolic link that leaves it (EDG-106).
//!
//! `--allow-read` of a Deno process names the version directory, and a read
//! follows the links that are already in it. Before each new process (and
//! before a WASM module is loaded) the whole directory is walked: no name is
//! skipped, the directories EdgeR creates there included, and a link is never
//! descended through. Files served by the host are checked one by one, on the
//! path of the request ([`refuse_outside_path`]).
//!
//! Limit: the check and the start of the process are not one atomic step. An
//! app cannot create a link, so this window is only open to whoever writes on
//! the volume.

use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind};
use std::path::{Component, Path, PathBuf};

use edger_core::IsolationError;

use crate::error::OUTSIDE_SYMLINK_CODE;

/// Links followed for one path before it counts as a cycle, as in Linux.
const MAX_LINKS: usize = 40;

/// Refuse a version directory with a symbolic link whose final destination is
/// outside it, existing or not. What cannot be read is refused too. A
/// directory that does not exist is left to the caller, which reads nothing.
///
/// It blocks: call it outside the async runtime threads.
pub fn refuse_outside_links(worker_dir: &Path) -> Result<(), IsolationError> {
    let root = match worker_dir.canonicalize() {
        Ok(root) => root,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(unreadable(Path::new("."), &err)),
    };
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Removed during the walk (a bundle being published): nothing left
            // to read there.
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(unreadable(relative(&root, &dir), &err)),
        };
        for entry in entries {
            let entry = entry.map_err(|err| unreadable(relative(&root, &dir), &err))?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(unreadable(relative(&root, &entry.path()), &err)),
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                destination_inside(&root, &dir, &entry.file_name())
                    .map_err(|refusal| refusal.at(&root, &entry.path()))?;
            }
        }
    }
    Ok(())
}

/// [`refuse_outside_links`] on a blocking thread.
#[cfg(any(feature = "multiproc", feature = "wasm"))]
pub(crate) async fn refuse_outside_links_off_runtime(
    worker_dir: &Path,
) -> Result<(), IsolationError> {
    let worker_dir = worker_dir.to_path_buf();
    tokio::task::spawn_blocking(move || refuse_outside_links(&worker_dir))
        .await
        .map_err(|err| {
            IsolationError::new(
                OUTSIDE_SYMLINK_CODE,
                format!("the check for symbolic links did not complete: {err}"),
            )
        })?
}

/// The same rule for one path below `root` (canonical), as a request names it:
/// refused when a link on the way leaves `root`. Only the links on that path
/// are looked at, so a static app costs no walk per request. A path that cannot
/// be examined (a name too long, for example) is not judged here: the caller
/// cannot open it either.
pub(crate) fn refuse_outside_path(root: &Path, path: &Path) -> Result<(), IsolationError> {
    let Ok(below) = path.strip_prefix(root) else {
        return Ok(());
    };
    let mut at = root.to_path_buf();
    for component in below.components() {
        match component {
            Component::Normal(name) => match destination_inside(root, &at, name) {
                Ok(end) => at = end,
                Err(Refusal::Unreadable(_)) => return Ok(()),
                Err(refusal) => return Err(refusal.at(root, &at.join(name))),
            },
            Component::CurDir => {}
            // The callers refuse these before they build the path.
            _ => return Ok(()),
        }
    }
    Ok(())
}

enum Refusal {
    Outside,
    Unreadable(Error),
}

impl Refusal {
    fn at(self, root: &Path, link: &Path) -> IsolationError {
        match self {
            Self::Outside => outside(relative(root, link)),
            Self::Unreadable(err) => unreadable(relative(root, link), &err),
        }
    }
}

/// Where `dir/name` ends, following links; `dir` is canonical and inside
/// `root`. A missing part does not stop it: the rest of the path is applied by
/// name, so a broken link has a destination as well. A cycle has none, and is
/// refused only when one of its links is outside.
fn destination_inside(root: &Path, dir: &Path, name: &OsStr) -> Result<PathBuf, Refusal> {
    let mut at = dir.to_path_buf();
    let mut rest = vec![Part::Name(name.to_os_string())];
    let mut links = 0;
    let mut link_outside = false;
    while let Some(part) = rest.pop() {
        let next = match part {
            Part::Root(root) => {
                at = root;
                continue;
            }
            Part::Parent => {
                at.pop();
                continue;
            }
            Part::Name(name) => at.join(name),
        };
        let target = match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&next),
            Ok(_) => {
                at = next;
                continue;
            }
            Err(err) => Err(err),
        };
        match target {
            Ok(target) => {
                links += 1;
                link_outside |= !next.starts_with(root);
                if links > MAX_LINKS {
                    if link_outside {
                        return Err(Refusal::Outside);
                    }
                    return Ok(dir.join(name));
                }
                rest.extend(parts(&target).into_iter().rev());
            }
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                at = next;
            }
            Err(err) => return Err(Refusal::Unreadable(err)),
        }
    }
    if at.starts_with(root) {
        Ok(at)
    } else {
        Err(Refusal::Outside)
    }
}

enum Part {
    Root(PathBuf),
    Parent,
    Name(OsString),
}

fn parts(target: &Path) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut prefix = PathBuf::new();
    for component in target.components() {
        match component {
            Component::Prefix(_) => prefix.push(component),
            Component::RootDir => {
                prefix.push(component);
                parts.push(Part::Root(prefix.clone()));
            }
            Component::CurDir => {}
            Component::ParentDir => parts.push(Part::Parent),
            Component::Normal(name) => parts.push(Part::Name(name.to_os_string())),
        }
    }
    parts
}

fn relative<'a>(root: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

/// The path is escaped (`{:?}`): a name can hold a line break or bytes that
/// are not UTF-8. The destination is never in the message.
fn outside(link: &Path) -> IsolationError {
    IsolationError::new(
        OUTSIDE_SYMLINK_CODE,
        format!(
            "the symbolic link {link:?} leaves the version directory; remove it or replace it with the file"
        ),
    )
}

fn unreadable(path: &Path, err: &Error) -> IsolationError {
    IsolationError::new(
        OUTSIDE_SYMLINK_CODE,
        format!(
            "{path:?} in the version directory cannot be checked for symbolic links: {}",
            err.kind()
        ),
    )
}
