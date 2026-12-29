use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use edger_isolation::worker_cache_key;

use crate::deno_cache_cleanup::{delete_set_aside, open_own_cache, set_aside};

const OLD: &str = "gone-0123456789abcdef";
const OLD_ASIDE: &str = "gone-0123456789abcdef.removed";

struct Lab {
    root: tempfile::TempDir,
    /// One for both steps, as in a start.
    open: OwnedFd,
}

impl Lab {
    /// A root with the cache of a version that left.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".edger/deno-cache");
        fs::create_dir_all(&cache).unwrap();
        let open = open_own_cache(&cache, root.path()).unwrap();
        let lab = Self { root, open };
        lab.cached(OLD);
        lab
    }

    fn cache(&self) -> PathBuf {
        self.root.path().join(".edger/deno-cache")
    }

    fn cached(&self, name: &str) {
        let dir = self.cache().join(name).join("npm");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("module.js"), "x").unwrap();
    }

    fn set_aside(&self, others: &[&Path]) -> usize {
        let mut roots = vec![self.root.path().to_path_buf()];
        roots.extend(others.iter().map(|root| root.to_path_buf()));
        set_aside(&self.open, &roots)
    }

    fn delete(&self) -> usize {
        delete_set_aside(&self.open)
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(self.cache()).unwrap();
        let name = |entry: fs::DirEntry| entry.file_name().into_string().unwrap();
        let mut names: Vec<_> = entries.map(|entry| name(entry.unwrap())).collect();
        names.sort();
        names
    }
}

fn key(dir: &Path) -> String {
    worker_cache_key(&dir.canonicalize().unwrap())
}

fn version(root: &Path, folder: &str, manifest: &str) -> String {
    let dir = root.join(folder);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    key(&dir)
}

#[test]
fn only_the_cache_of_a_version_that_left_goes() {
    let lab = Lab::new();
    let kept = version(lab.root.path(), "app@1.0.0", "name: app\n");
    lab.cached(&kept);
    let strange = [
        "gone",
        "gone-0123456789ABCDEF",
        "gone-0123456789abcde",
        "-0123456789abcdef",
        "mine.removed",
    ];
    strange.iter().for_each(|name| lab.cached(name));
    fs::write(lab.cache().join("file-0123456789abcdef"), "x").unwrap();
    let mut expected: Vec<String> = strange.map(String::from).to_vec();
    expected.extend([kept, "file-0123456789abcdef".into()]);
    expected.sort();

    assert_eq!(lab.set_aside(&[]), 1);
    assert!(!lab.cache().join(OLD).exists());
    assert!(lab.cache().join(OLD_ASIDE).is_dir());
    assert_eq!(lab.delete(), 1);
    assert_eq!(lab.names(), expected);
}

/// What the load thinks of a folder does not matter, nor what it is called.
#[test]
fn every_folder_on_disk_keeps_its_cache() {
    let lab = Lab::new();
    let (image, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = lab.root.path();
    let locked = version(root, "locked", "name: locked\n");
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    version(elsewhere.path(), "target", "name: target\n");
    symlink(elsewhere.path().join("target"), root.join("linked")).unwrap();
    symlink("nowhere", root.join("broken-link")).unwrap();
    let keys = [
        version(root, "broken", "name: ["),
        version(root, "another-name", "name: app\nversion: 2.0.0\n"),
        version(root, ".removed-app", "name: dotted\n"),
        version(image.path(), "of-the-image", "name: image\n"),
        key(&root.join("linked")),
        locked,
        key(root),
    ];
    keys.iter().for_each(|key| lab.cached(key));

    assert_eq!(
        lab.set_aside(&[image.path(), Path::new("/no/such/root")]),
        1
    );
    assert_eq!(lab.delete(), 1);
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut expected = keys.to_vec();
    expected.sort();
    assert_eq!(lab.names(), expected);
}

/// Without knowing every version, nothing is old.
#[test]
fn a_root_that_cannot_be_read_keeps_everything() {
    let lab = Lab::new();
    let other = tempfile::tempdir().unwrap();
    let file = other.path().join("file");
    fs::write(&file, "x").unwrap();
    assert_eq!(lab.set_aside(&[&file]), 0);
    // Not even whether the root is there can be known.
    assert_eq!(lab.set_aside(&[&file.join("below")]), 0);
    assert_eq!(lab.names(), [OLD]);
}

#[test]
fn a_cache_in_another_place_is_not_ours() {
    let lab = Lab::new();
    let other = Lab::new();
    assert!(open_own_cache(&other.cache(), lab.root.path()).is_none());
    assert!(open_own_cache(&lab.cache().join(OLD), lab.root.path()).is_none());
    // Ours, but as a process with another directory would not find it.
    let here = std::env::current_dir().unwrap().canonicalize().unwrap();
    let up: PathBuf = here.components().skip(1).map(|_| "..").collect();
    let ours = lab.cache().canonicalize().unwrap();
    let relative = up.join(ours.strip_prefix("/").unwrap());
    assert_eq!(relative.canonicalize().unwrap(), ours);
    assert!(open_own_cache(&relative, lab.root.path()).is_none());
    // A link in our place, to a cache of somebody else.
    fs::remove_dir_all(lab.cache()).unwrap();
    symlink(other.cache(), lab.cache()).unwrap();
    assert!(open_own_cache(&lab.cache(), lab.root.path()).is_none());
    // Another spelling of our place.
    let link = lab.root.path().join("root");
    symlink(other.root.path(), &link).unwrap();
    assert!(open_own_cache(&link.join(".edger/deno-cache"), other.root.path()).is_some());
}

#[test]
fn a_link_with_the_name_of_a_key_is_not_followed() {
    let lab = Lab::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("canary"), "keep").unwrap();
    let links = ["link-0123456789abcdef", "link-0123456789abcdee.removed"];
    for name in links {
        symlink(outside.path(), lab.cache().join(name)).unwrap();
    }
    assert_eq!(lab.set_aside(&[]), 1);
    assert_eq!(lab.delete(), 1);
    assert_eq!(lab.names(), ["link-0123456789abcdee.removed", links[0]]);
    assert!(outside.path().join("canary").is_file());
}

/// The same version, installed again before the thread deletes the old cache.
#[test]
fn a_version_that_comes_back_keeps_its_new_cache() {
    let lab = Lab::new();
    let dir = lab.root.path().join("app");
    let key = version(lab.root.path(), "app", "name: app\n");
    lab.cached(&key);
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(lab.set_aside(&[]), 2);
    assert_eq!(version(lab.root.path(), "app", "name: app\n"), key);
    lab.cached(&key);
    assert_eq!(lab.delete(), 2);
    assert_eq!(lab.names(), [key]);
}

/// A start that ended before the deletion, or a takeover that is tried again.
#[test]
fn what_another_start_left_goes_with_the_next_one() {
    let lab = Lab::new();
    assert_eq!(lab.set_aside(&[]), 1);
    lab.cached(OLD);
    assert_eq!(lab.set_aside(&[]), 0);
    assert_eq!(lab.names(), [OLD, OLD_ASIDE]);
    assert_eq!(lab.delete(), 1);
    assert_eq!((lab.set_aside(&[]), lab.delete()), (1, 1));
    assert!(lab.names().is_empty());
}
