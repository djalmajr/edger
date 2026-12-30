//! Operations inside a version directory that never go through a symbolic link
//! (EDG-40, EDG-41).
//!
//! Every operation is relative to a directory descriptor, opened one component
//! at a time with `O_NOFOLLOW`, and uses the `*at` calls. A link swapped in
//! after a check is never followed either: the open of that component fails.
//! The descriptors live as long as the operation.
//!
//! The version directory itself may be a link that the operator made
//! (`RUNTIME_WORKER_DIRS`), so [`open_version_dir`] follows it. A caller that
//! has its canonical path uses [`open_canonical_dir`], which does not.
//!
//! Unix only, as the rest of the workspace.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, CWD};
use rustix::io::Errno;

/// A directory whose entries are read.
pub const READ_DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A directory only gone through. As with a path, it needs no read permission
/// where the system has `O_PATH`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub const SEARCH_DIR: OFlags = READ_DIR.union(OFlags::PATH);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub const SEARCH_DIR: OFlags = READ_DIR;

/// Directories one inside the other that a version may have below its own. An
/// upload or an install that would pass it is refused before any write, and a
/// download of a deeper tree, which only something else can have made, too.
pub const MAX_LEVELS: usize = 256;

pub enum DirError {
    /// A symbolic link: refused, never followed.
    Link,
    Io(std::io::Error),
}

impl From<std::io::Error> for DirError {
    fn from(err: std::io::Error) -> Self {
        DirError::Io(err)
    }
}

impl From<Errno> for DirError {
    fn from(errno: Errno) -> Self {
        DirError::Io(errno.into())
    }
}

impl DirError {
    pub fn into_io(self) -> std::io::Error {
        match self {
            DirError::Link => Errno::LOOP.into(),
            DirError::Io(err) => err,
        }
    }
}

/// Where a test stops an operation, to change the directory under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// The path of a delete was checked; nothing is open yet.
    DeleteChecked,
    /// The parent of the deleted entry is open; the entry is still there.
    DeleteOpened,
    /// A directory of a recursive delete was seen as one and is not open yet.
    TreeDirSeen,
    /// The directory of a marker is open; the marker was not touched.
    MarkerDirOpened,
    /// The temporary file of a marker is on disk, not published.
    MarkerStaged,
    /// The path to list or download was resolved; nothing is open yet.
    ReadResolved,
    /// An entry to read was seen as a file or a directory and is not open yet.
    ReadSeen,
    /// The file of a routing policy is published; the index still has the old one.
    PolicyPublished,
    /// The worker directory of a bundle cache is open; its cache root is not.
    CacheRootOpened,
    /// The cache root of a bundle is open; its staging directory is not.
    CacheStagingOpened,
    /// The cache root of a bundle is open; the key directory is not.
    CacheHitOpened,
    /// A staging directory was built; its rename into the key is not done.
    CacheRenameReady,
    /// A staging directory was renamed; the published file is not read yet.
    CachePublished,
    /// The cache root of a bundle is open; its entries are not listed yet.
    CachePruneSeen,
    /// A staging directory is about to be removed through its parent.
    CacheCleanupSeen,
}

#[cfg(any(test, feature = "test-hooks"))]
type Hook = (Point, Box<dyn FnOnce()>);

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
    // What a published marker did on disk, in order.
    static DURABLE_STEPS: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub fn reached(point: Point) {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let hook = HOOK.with(|slot| {
            let mut slot = slot.borrow_mut();
            let here = slot.as_ref().is_some_and(|(at, _)| *at == point);
            here.then(|| slot.take()).flatten()
        });
        if let Some((_, hook)) = hook {
            hook();
        }
    }
    let _ = point;
}

fn durable_step(step: &'static str) {
    #[cfg(any(test, feature = "test-hooks"))]
    DURABLE_STEPS.with(|steps| steps.borrow_mut().push(step));
    let _ = step;
}

/// Opens the directory of a version by its path, a link there included.
pub fn open_version_dir(dir: &Path) -> std::io::Result<OwnedFd> {
    let flags = SEARCH_DIR.difference(OFlags::NOFOLLOW);
    let dir = rustix::fs::openat(CWD, dir, flags, Mode::empty())?;
    reached(Point::MarkerDirOpened);
    Ok(dir)
}

/// Opens a directory by its canonical path: a link there is refused.
pub fn open_canonical_dir(dir: &Path) -> std::io::Result<OwnedFd> {
    Ok(rustix::fs::openat(CWD, dir, READ_DIR, Mode::empty())?)
}

/// The type of `name` in `dir`, links not followed: `None` when absent, a
/// link is `DirError::Link`.
pub fn entry_kind(dir: &OwnedFd, name: &OsStr) -> Result<Option<FileType>, DirError> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => Err(DirError::Link),
            kind => Ok(Some(kind)),
        },
        Err(Errno::NOENT) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Creates the directory `name` in `dir` and opens it, never through a link.
/// What is already there is `AlreadyExists`.
pub fn create_subdir(dir: &OwnedFd, name: &OsStr, mode: u32) -> std::io::Result<OwnedFd> {
    match rustix::fs::mkdirat(dir, name, Mode::from_raw_mode(mode)) {
        Ok(()) => open_subdir(dir, name, READ_DIR).map_err(DirError::into_io),
        Err(errno) => Err(errno.into()),
    }
}

/// Opens the directory `name` of `dir` without following a link: a link
/// there (`ELOOP`, or `ENOTDIR` where a platform answers that) is
/// `DirError::Link`.
pub fn open_subdir(dir: &OwnedFd, name: &OsStr, flags: OFlags) -> Result<OwnedFd, DirError> {
    match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(Errno::LOOP) => Err(DirError::Link),
        Err(Errno::NOTDIR) => match entry_kind(dir, name) {
            Err(DirError::Link) => Err(DirError::Link),
            _ => Err(Errno::NOTDIR.into()),
        },
        Err(errno) => Err(errno.into()),
    }
}

/// The normal segments of a relative path (`.` dropped; the callers refuse or
/// normalize `..` before).
pub fn segments(relative: &Path) -> Vec<&OsStr> {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(segment) => Some(segment),
            _ => None,
        })
        .collect()
}

/// Opens the directory `relative` below `root`, one segment at a time and
/// without following links; the last one with `flags`.
pub fn open_beneath(root: &OwnedFd, relative: &Path, flags: OFlags) -> Result<OwnedFd, DirError> {
    let segments = segments(relative);
    let Some((last, parents)) = segments.split_last() else {
        return Ok(rustix::fs::openat(root, ".", flags, Mode::empty())?);
    };
    let mut dir = root.try_clone()?;
    for segment in parents {
        dir = open_subdir(&dir, segment, SEARCH_DIR)?;
    }
    open_subdir(&dir, last, flags)
}

/// Opens the regular file `name` of `dir` to read it. A link is
/// `DirError::Link`; a FIFO, a device or a directory is an error, and the open
/// does not wait for a writer.
pub fn open_file(dir: &OwnedFd, name: &OsStr) -> Result<File, DirError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::LOOP) => return Err(DirError::Link),
        Err(errno) => return Err(errno.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file").into());
    }
    Ok(file)
}

/// The names in `dir`, in the order of the disk, without `.` and `..`. Read by a
/// descriptor of its own: one that was read before is at its end.
pub fn names(dir: &OwnedFd) -> std::io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStrExt;
    let listing = open_subdir(dir, OsStr::new("."), READ_DIR).map_err(DirError::into_io)?;
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::new(listing)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsStr::from_bytes(name).to_os_string());
        }
    }
    Ok(names)
}

/// Replaces `name` in `dir` with a regular file: a temporary file, `fsync`,
/// rename, `fsync` of the directory. A crash leaves the old file or the new
/// one. A link at `name` is replaced, never written through.
pub fn publish_file(dir: &OwnedFd, name: &str, contents: &str) -> std::io::Result<()> {
    publish_with_mode(dir, name, contents, 0o666)
}

/// [`publish_file`] for a file that only its owner reads.
pub fn publish_private_file(dir: &OwnedFd, name: &str, contents: &str) -> std::io::Result<()> {
    publish_with_mode(dir, name, contents, 0o600)
}

fn publish_with_mode(dir: &OwnedFd, name: &str, contents: &str, mode: u32) -> std::io::Result<()> {
    let temporary = format!("{name}-{}.tmp", uuid::Uuid::new_v4());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::from_raw_mode(mode);
    let mut file = File::from(rustix::fs::openat(dir, &temporary, flags, mode)?);
    let published = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            durable_step("file synced");
            reached(Point::MarkerStaged);
            Ok(rustix::fs::renameat(dir, &temporary, dir, name)?)
        });
    if let Err(error) = published {
        let _ = rustix::fs::unlinkat(dir, &temporary, AtFlags::empty());
        return Err(error);
    }
    durable_step("renamed");
    sync_dir(dir);
    Ok(())
}

/// Best effort: a file system that cannot sync a directory is not an error.
pub fn sync_dir(dir: &OwnedFd) {
    let synced = rustix::fs::openat(dir, ".", READ_DIR, Mode::empty()).and_then(rustix::fs::fsync);
    if synced.is_ok() {
        durable_step("directory synced");
    }
}

/// Removes `name` from `dir`: a directory with all it holds, anything else as
/// the entry it is. A link is removed as a link, one swapped in during the
/// walk included.
///
/// Any depth: it neither calls itself nor keeps a descriptor per level. It goes
/// back up by `..`, and stops with an error when that is not the directory it
/// came down from (somebody moved the tree meanwhile).
pub fn remove_entry(dir: &OwnedFd, name: &OsStr) -> std::io::Result<()> {
    let mut at = dir.try_clone()?;
    let mut levels = vec![Level {
        name: OsString::new(),
        identity: identity(&at)?,
        children: vec![name.to_os_string()],
    }];
    loop {
        let top = levels.len() == 1;
        let Some(level) = levels.last_mut() else {
            return Ok(());
        };
        if let Some(name) = level.children.pop() {
            match remove_or_enter(&at, &name) {
                Ok(None) => {}
                Ok(Some((inner, children))) => {
                    levels.push(Level {
                        name,
                        identity: identity(&inner)?,
                        children,
                    });
                    at = inner;
                }
                // Somebody else removed it.
                Err(err) if !top && err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            continue;
        }
        let emptied = std::mem::take(&mut level.name);
        levels.pop();
        let Some(parent) = levels.last() else {
            return Ok(());
        };
        at = rustix::fs::openat(&at, "..", SEARCH_DIR, Mode::empty())?;
        if identity(&at)? != parent.identity {
            return Err(std::io::Error::other("the directory was moved"));
        }
        match rustix::fs::unlinkat(&at, &emptied, AtFlags::REMOVEDIR) {
            // Somebody else removed it.
            Ok(()) | Err(Errno::NOENT) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

/// A directory that [`remove_entry`] is in.
struct Level {
    /// Its name in the level above.
    name: OsString,
    identity: (u64, u64),
    /// What is still to remove from it, the next one last.
    children: Vec<OsString>,
}

fn identity(dir: &OwnedFd) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = File::from(dir.try_clone()?).metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Removes `name` from `dir`, or opens it when it is a directory that holds
/// something: then the answer is its descriptor and its [`Level::children`].
fn remove_or_enter(
    dir: &OwnedFd,
    name: &OsStr,
) -> std::io::Result<Option<(OwnedFd, Vec<OsString>)>> {
    let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let mut flags = AtFlags::empty();
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        reached(Point::TreeDirSeen);
        match open_subdir(dir, name, READ_DIR) {
            Ok(inner) => {
                allow_removal_inside(&inner);
                let mut children = names(&inner)?;
                if !children.is_empty() {
                    children.reverse();
                    return Ok(Some((inner, children)));
                }
                flags = AtFlags::REMOVEDIR;
            }
            Err(DirError::Link) => {}
            Err(DirError::Io(err)) => return Err(err),
        }
    }
    rustix::fs::unlinkat(dir, name, flags)?;
    Ok(None)
}

/// Gives back to the owner the permissions without which nothing in `dir` can be
/// removed: a `release` may leave folders that are read-only, as the module cache
/// of Go is (EDG-182). A failure shows in the removal itself.
fn allow_removal_inside(dir: &OwnedFd) {
    let Ok(stat) = rustix::fs::fstat(dir) else {
        return;
    };
    let mode = Mode::from_raw_mode(stat.st_mode);
    if !mode.contains(Mode::RWXU) {
        let _ = rustix::fs::fchmod(dir, mode | Mode::RWXU);
    }
}

/// Renames `from` in `from_dir` to `to` in `to_dir`. Neither descriptor is
/// followed into: the entry itself is renamed, as a link would be.
pub fn rename_entry(
    from_dir: &OwnedFd,
    from: &OsStr,
    to_dir: &OwnedFd,
    to: &OsStr,
) -> std::io::Result<()> {
    rustix::fs::renameat(from_dir, from, to_dir, to)?;
    Ok(())
}

/// [`remove_entry`] by path, for a whole version directory: only `path` itself
/// is not followed.
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("not the path of an entry"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let flags = SEARCH_DIR.difference(OFlags::NOFOLLOW);
    let parent = rustix::fs::openat(CWD, parent, flags, Mode::empty())?;
    remove_entry(&parent, name)
}

#[cfg(any(test, feature = "test-hooks"))]
pub mod testing {
    use super::{Point, DURABLE_STEPS, HOOK};

    /// Runs `hook` once, the next time this thread gets to `point`.
    pub fn at(point: Point, hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some((point, Box::new(hook))));
    }

    /// Whether the hook of [`at`] is still waiting; it is dropped.
    pub fn still_waiting() -> bool {
        HOOK.with(|slot| slot.borrow_mut().take()).is_some()
    }

    pub fn take_durable_steps() -> Vec<&'static str> {
        DURABLE_STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
    }

    /// The descriptors of this process on something below `root`.
    #[cfg(target_os = "linux")]
    pub fn open_below(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target.starts_with(root))
            .collect()
    }
}
