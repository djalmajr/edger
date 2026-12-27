//! Where the data of the apps on workerd lives, and who may open it (EDG-153).
//!
//! `<state root>/.edger/workerd-data/<key>/`, one folder per app, shared by all
//! of its versions. workerd opens a folder that another process already uses
//! without any error, and both would then corrupt it. So a process has the
//! folder only with an exclusive `flock` on a file inside it, and the descriptor
//! of that lock goes to workerd: the kernel gives the lock back when that
//! process is gone, and not before, whatever happens to EdgeR.
//!
//! The descriptors are opened with `O_CLOEXEC`, and only the child that is about
//! to become this workerd clears it for the lock: no Deno, bundler or `release`
//! command ever has one.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use std::os::fd::OwnedFd;

use edger_core::IsolationError;
use sha2::{Digest, Sha256};

/// Another process has the data of the app, and did not leave in time.
pub const WORKERD_DATA_BUSY: &str = "WORKERD_DATA_BUSY";
/// The version has data, and it is not the one that may open them.
pub const WORKERD_DATA_OTHER_VERSION: &str = "WORKERD_DATA_OTHER_VERSION";
/// The version was recycled before its process received the request: nothing
/// executed it. Only the pool sees this code.
pub const WORKERD_NOT_DELIVERED: &str = "WORKERD_NOT_DELIVERED";

const STATE_DIR: &str = ".edger";
const DATA_DIR: &str = "workerd-data";
const LOCK_FILE: &str = ".edger-lock";
/// Above it a file system may refuse the name.
const MAX_KEY: usize = 200;

/// What a version may do with the data of its app now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataAccess {
    Open,
    /// This EdgeR does not lead yet: the leader may have them.
    NotYet,
    /// This EdgeR is ending.
    Never,
    OtherVersion,
}

/// Says which version opens the data of an app. It is asked again and again
/// while a process waits, and it must not block.
pub trait DataOwner: Send + Sync {
    fn access(&self, name: &str, version: &str) -> DataAccess;
}

/// The data of all the apps of one installation.
#[derive(Clone)]
pub struct WorkerdData {
    state_root: PathBuf,
    pub(super) owner: Arc<dyn DataOwner>,
    /// `EDGER_CRON_ENABLED`.
    pub(super) crons: bool,
}

impl WorkerdData {
    /// `state_root` is the directory that has the `.edger` of the installation.
    pub fn new(state_root: impl Into<PathBuf>, owner: Arc<dyn DataOwner>, crons: bool) -> Self {
        Self {
            state_root: state_root.into(),
            owner,
            crons,
        }
    }

    #[cfg(unix)]
    pub(super) fn open(&self, namespace: Option<&str>, name: &str) -> io::Result<DataFolder> {
        DataFolder::open(&self.state_root, &data_key(namespace, name))
    }
}

pub(super) fn busy() -> IsolationError {
    IsolationError::new(
        WORKERD_DATA_BUSY,
        "another process still has the data of this app: a version that is ending, or another EdgeR; try again shortly",
    )
}

pub(super) fn other_version() -> IsolationError {
    IsolationError::new(
        WORKERD_DATA_OTHER_VERSION,
        "this version keeps data, and only the default version of an app opens them; promote it to use it",
    )
}

pub(super) fn not_delivered() -> IsolationError {
    IsolationError::new(
        WORKERD_NOT_DELIVERED,
        "the version was recycled before its process received the request",
    )
}

/// One name of the folder per app. Every byte outside `a-z`, `0-9` and `-`
/// becomes `_xx`, so the one `.` left separates the namespace from the name, and
/// two apps never differ only by the case of a letter. A key that would be too
/// long ends in its digest, after a `..` that no other key has.
pub(super) fn data_key(namespace: Option<&str>, name: &str) -> String {
    let mut key = String::new();
    let encode = |key: &mut String, text: &str| {
        for byte in text.bytes() {
            if byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' {
                key.push(byte as char);
            } else {
                let _ = write!(key, "_{byte:02x}");
            }
        }
    };
    if let Some(namespace) = namespace {
        encode(&mut key, namespace);
        key.push('.');
    }
    encode(&mut key, name);
    if key.len() > MAX_KEY {
        let digest = Sha256::digest(key.as_bytes());
        key.truncate(MAX_KEY - 66);
        key.push_str("..");
        for byte in digest {
            let _ = write!(key, "{byte:02x}");
        }
    }
    key
}

/// The namespace and the name behind a key; `None` for one that has a digest, or
/// that EdgeR did not write.
fn app_of_key(key: &str) -> Option<(Option<String>, String)> {
    let decode = |text: &str| {
        let mut bytes = Vec::new();
        let mut rest = text.bytes();
        while let Some(byte) = rest.next() {
            bytes.push(if byte == b'_' {
                let pair = [rest.next()?, rest.next()?];
                u8::from_str_radix(std::str::from_utf8(&pair).ok()?, 16).ok()?
            } else {
                byte
            });
        }
        String::from_utf8(bytes).ok()
    };
    let (namespace, name) = match key.split_once('.') {
        Some((namespace, name)) => (Some(decode(namespace)?), decode(name)?),
        None => (None, decode(key)?),
    };
    (data_key(namespace.as_deref(), &name) == key).then_some((namespace, name))
}

/// Whether the app has a folder, which outlives every version of it.
pub fn has_workerd_data(state_root: &Path, namespace: Option<&str>, name: &str) -> bool {
    state_root
        .join(STATE_DIR)
        .join(DATA_DIR)
        .join(data_key(namespace, name))
        .symlink_metadata()
        .is_ok_and(|found| found.is_dir())
}

/// The space that the data of one app takes on the disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerdDataSize {
    pub namespace: Option<String>,
    /// The name of the app or, when the key does not tell it, the key.
    pub name: String,
    pub bytes: u64,
}

/// The size of every folder, of an app that is installed or not. It reads the
/// whole tree and blocks: call it outside the async runtime threads.
pub fn workerd_data_sizes(state_root: &Path) -> Vec<WorkerdDataSize> {
    let root = state_root.join(STATE_DIR).join(DATA_DIR);
    let mut sizes = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let key = entry.file_name().to_string_lossy().into_owned();
        let (namespace, name) = app_of_key(&key).unwrap_or((None, key));
        sizes.push(WorkerdDataSize {
            namespace,
            name,
            bytes: tree_bytes(entry.path()),
        });
    }
    sizes.sort_by(|a, b| (&a.name, &a.namespace).cmp(&(&b.name, &b.namespace)));
    sizes
}

/// Without following a link. A file that goes away meanwhile counts zero.
fn tree_bytes(root: PathBuf) -> u64 {
    let mut bytes = 0;
    let mut pending = vec![root];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            match entry.metadata() {
                Ok(found) if found.is_dir() => pending.push(entry.path()),
                Ok(found) => bytes += bytes_on_disk(&found),
                Err(_) => {}
            }
        }
    }
    bytes
}

#[cfg(unix)]
fn bytes_on_disk(found: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::blocks(found) * 512
}

#[cfg(not(unix))]
fn bytes_on_disk(found: &std::fs::Metadata) -> u64 {
    found.len()
}

/// The folder of an app, not locked yet.
#[cfg(unix)]
pub(super) struct DataFolder {
    dir: OwnedFd,
}

/// The folder with its lock. A process that starts with it has both; when none
/// did, or ever does, the lock is free again.
#[cfg(unix)]
pub(super) struct LockedFolder {
    dir: OwnedFd,
    lock: OwnedFd,
}

#[cfg(unix)]
impl DataFolder {
    /// Each level is opened from the one above, and none of them may be a link:
    /// it would give the app the files of somebody else.
    fn open(state_root: &Path, key: &str) -> io::Result<Self> {
        use rustix::fs::{fchmod, fstat, mkdirat, open, openat, Mode, OFlags};
        use rustix::io::Errno;

        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let private = Mode::from_raw_mode(0o700);
        let mut dir = open(state_root, flags, Mode::empty())?;
        for (level, only_for_data) in [(STATE_DIR, false), (DATA_DIR, true), (key, true)] {
            match mkdirat(&dir, level, private) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(err) => return Err(err.into()),
            }
            dir = openat(&dir, level, flags | OFlags::NOFOLLOW, Mode::empty())?;
            if only_for_data && fstat(&dir)?.st_mode & 0o7777 != 0o700 {
                fchmod(&dir, private)?;
            }
        }
        refuse_links(&dir, 1)?;
        Ok(Self { dir })
    }

    /// Take the lock without waiting; `None` when another process has it.
    pub(super) fn try_lock(&self) -> io::Result<Option<LockedFolder>> {
        use rustix::fs::{flock, fstat, openat, statat, AtFlags, FlockOperation, Mode, OFlags};
        use rustix::io::Errno;

        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let lock = openat(&self.dir, LOCK_FILE, flags, Mode::from_raw_mode(0o600))?;
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        // A lock on a file that is no longer there excludes nobody.
        let mine = fstat(&lock)?;
        match statat(&self.dir, LOCK_FILE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(there) if (there.st_dev, there.st_ino) == (mine.st_dev, mine.st_ino) => {}
            Ok(_) | Err(Errno::NOENT) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        Ok(Some(LockedFolder {
            dir: self.dir.try_clone()?,
            lock,
        }))
    }
}

/// Refuse a link in the folder and in the ones right below it, where workerd
/// keeps the stores. It creates none.
#[cfg(unix)]
fn refuse_links(dir: &OwnedFd, levels: u32) -> io::Result<()> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};

    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if [&b"."[..], b".."].contains(&name.to_bytes()) {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => {
                FileType::from_raw_mode(statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
            }
            kind => kind,
        };
        if kind == FileType::Symlink {
            return Err(io::Error::other("it has a symbolic link"));
        }
        if kind == FileType::Directory && levels > 0 {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            refuse_links(&openat(dir, name, flags, Mode::empty())?, levels - 1)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
impl LockedFolder {
    /// Where the folder is, to keep it out of what a visitor reads.
    pub(super) fn location(&self) -> Option<String> {
        use std::os::fd::AsRawFd;

        let link = format!("/proc/self/fd/{}", self.dir.as_raw_fd());
        let path = std::fs::read_link(link).ok()?;
        path.to_str().map(str::to_owned)
    }

    /// `command` starts in the folder and inherits the lock. The copies of EdgeR
    /// go away with `command`.
    pub(super) fn give_to(self, command: &mut tokio::process::Command) {
        use std::os::fd::AsRawFd;

        // SAFETY: between `fork` and `exec` it only makes two system calls that
        // are async-signal-safe, on descriptors that the closure owns.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(self.dir.as_raw_fd()) != 0
                    || libc::fcntl(self.lock.as_raw_fd(), libc::F_SETFD, 0) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn two_apps_never_share_a_key() {
        let apps = [
            (None, "app"),
            (None, "App"),
            (None, "a.b"),
            (Some("a"), "b"),
            (Some("a.b"), "c"),
            (Some("a"), "b.c"),
            (None, "a_2eb"),
            (Some(""), "app"),
            (Some("@a"), "@a/b"),
            (None, "@a/b"),
            (Some("@a"), "b"),
            (None, ".."),
            (None, "../x"),
            (None, "é"),
            (None, "_"),
        ];
        let long = |tail: &str| "n".repeat(300) + tail;
        let (one, two) = (long("1"), long("2"));
        let mut keys: Vec<_> = apps.iter().map(|(ns, name)| data_key(*ns, name)).collect();
        keys.push(data_key(None, &one));
        keys.push(data_key(None, &two));
        for key in &keys {
            assert!(key.len() <= MAX_KEY, "{key}");
            assert!(
                key.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b)),
                "{key}"
            );
            assert!(![".", ".."].contains(&key.as_str()));
        }
        let unique: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len(), "{keys:?}");
        for ((namespace, name), key) in apps.iter().zip(&keys) {
            let app = (namespace.map(str::to_owned), (*name).to_owned());
            assert_eq!(app_of_key(key), Some(app), "{key}");
        }
        assert_eq!(app_of_key(&keys[apps.len()]), None);
        assert_eq!(app_of_key("lost+found"), None);
    }

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn the_folder_is_private_even_when_it_was_not() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join(".edger/workerd-data");
        DataFolder::open(root.path(), "app").unwrap();
        assert_eq!((mode(&data), mode(&data.join("app"))), (0o700, 0o700));
        let open = std::fs::Permissions::from_mode(0o775);
        std::fs::set_permissions(data.join("app"), open).unwrap();
        std::fs::write(data.join("app/kept"), "1").unwrap();
        DataFolder::open(root.path(), "app").unwrap();
        assert_eq!(mode(&data.join("app")), 0o700);
        assert!(data.join("app/kept").exists());
        assert!(has_workerd_data(root.path(), None, "app"));
        assert!(!has_workerd_data(root.path(), None, "other"));
    }

    #[test]
    fn a_link_at_any_level_is_refused() {
        for place in [
            ".edger",
            ".edger/workerd-data",
            ".edger/workerd-data/app",
            ".edger/workerd-data/app/d1",
            ".edger/workerd-data/app/d1/D1Database",
            ".edger/workerd-data/app/.edger-lock",
        ] {
            let root = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let link = root.path().join(place);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(elsewhere.path(), &link).unwrap();
            let opened = DataFolder::open(root.path(), "app").and_then(|dir| dir.try_lock());
            assert!(opened.is_err(), "{place}");
            assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".edger"), "").unwrap();
        assert!(DataFolder::open(root.path(), "app").is_err());
        assert!(DataFolder::open(&root.path().join("absent"), "app").is_err());
    }

    #[test]
    fn the_lock_has_one_owner_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let folder = DataFolder::open(root.path(), "app").unwrap();
        let first = folder.try_lock().unwrap().unwrap();
        assert!(folder.try_lock().unwrap().is_none());
        drop(first);
        assert!(folder.try_lock().unwrap().is_some());
    }

    /// The lock is the one of the process, and of no other child of EdgeR.
    #[tokio::test]
    async fn the_lock_lasts_as_long_as_the_process_that_got_it() {
        let root = tempfile::tempdir().unwrap();
        let folder = DataFolder::open(root.path(), "app").unwrap();
        let locked = folder.try_lock().unwrap().unwrap();

        // Started while EdgeR still has the lock.
        let mut stranger = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("60");
        locked.give_to(&mut command);
        let mut process = command.spawn().unwrap();
        drop(command);

        let there = std::fs::read_link(format!("/proc/{}/cwd", process.id().unwrap())).unwrap();
        assert_eq!(
            there,
            root.path()
                .canonicalize()
                .unwrap()
                .join(".edger/workerd-data/app")
        );
        for _ in 0..20 {
            assert!(folder.try_lock().unwrap().is_none());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        process.kill().await.unwrap();
        // The other child still runs, and has no copy of it.
        let free = folder.try_lock().unwrap().is_some();
        stranger.kill().unwrap();
        stranger.wait().unwrap();
        assert!(free);
    }

    #[test]
    fn the_size_is_per_app_and_follows_no_link() {
        let root = tempfile::tempdir().unwrap();
        assert!(workerd_data_sizes(root.path()).is_empty());
        let data = root.path().join(".edger/workerd-data");
        let scoped = data.join(data_key(Some("@s"), "@s/app"));
        std::fs::create_dir_all(scoped.join("d1/deep")).unwrap();
        std::fs::create_dir_all(data.join("plain")).unwrap();
        std::fs::write(scoped.join("d1/deep/one"), vec![7; 300_000]).unwrap();
        std::fs::write(root.path().join("large"), vec![7; 900_000]).unwrap();
        symlink(root.path().join("large"), data.join("plain/link")).unwrap();
        let sizes = workerd_data_sizes(root.path());
        assert_eq!(sizes.len(), 2, "{sizes:?}");
        assert_eq!(
            (sizes[0].namespace.as_deref(), sizes[0].name.as_str()),
            (Some("@s"), "@s/app")
        );
        assert_eq!(
            (sizes[1].name.as_str(), &sizes[1].namespace),
            ("plain", &None)
        );
        assert!(sizes[1].bytes < 100_000, "{sizes:?}");
    }
}
