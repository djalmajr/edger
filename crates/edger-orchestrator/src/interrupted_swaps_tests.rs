//! EDG-187: the disk state at each interruption point, then the start
//! function. The oracle is the tree of each version before and after.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::interrupted_swaps::{
    clean_interrupted_swaps, confirm_swaps, report_interrupted_swaps, SwapIntent,
};

const ID: &str = "111122223333444455556666";
const ID2: &str = "aaaabbbbccccddddeeeeffff";
/// Of a name from a version before EDG-187.
const UUID: &str = "11111111-2222-3333-4444-555555555555";

fn version(dir: &Path, marker: &str, contents: &[(&str, &str)]) {
    fs::create_dir_all(dir).unwrap();
    for (name, text) in contents {
        fs::write(dir.join(name), text).unwrap();
    }
    if !marker.is_empty() {
        fs::write(dir.join(".edger-enabled"), marker).unwrap();
    }
}

fn swap(root: &Path, name: &str, marker: &str, contents: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(".edger-swaps").join(name);
    version(&dir, marker, contents);
    dir
}

fn entries(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .collect()
}

fn clean(root: &tempfile::TempDir) {
    clean_interrupted_swaps(&[root.path().to_path_buf()]);
}

#[test]
fn force_after_first_rename_restores_previous() {
    let root = tempfile::tempdir().unwrap();
    swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "enabled=true",
        &[("index.ts", "old"), ("manifest.yaml", "old")],
    );
    clean(&root);
    assert_eq!(entries(root.path()), ["loja"]);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("loja/.edger-enabled")).unwrap(),
        "enabled=true"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn force_after_second_rename_restores_previous_and_removes_new() {
    let root = tempfile::tempdir().unwrap();
    version(
        &root.path().join("loja"),
        "",
        &[("index.ts", "new"), ("manifest.yaml", "new")],
    );
    swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "enabled=true",
        &[("index.ts", "old")],
    );
    clean(&root);
    assert_eq!(entries(root.path()), ["loja"]);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "old"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn force_after_confirmation_rename_removes_the_old_version() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "new")]);
    swap(
        root.path(),
        &format!("removed-loja-{ID}"),
        "",
        &[("index.ts", "old")],
    );
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "new"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn force_removal_halfway_removes_the_rest() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "new")]);
    let left = swap(
        root.path(),
        &format!("removed-loja-{ID}"),
        "",
        &[("index.ts", "old")],
    );
    fs::create_dir_all(left.join("nested/deep")).unwrap();
    fs::write(left.join("nested/deep/file"), "partial").unwrap();
    clean(&root);
    assert!(!root.path().join(".edger-swaps").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "new"
    );
}

#[test]
fn rollback_after_staging_removes_refused_and_restores_previous() {
    let root = tempfile::tempdir().unwrap();
    swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "",
        &[("index.ts", "old")],
    );
    swap(
        root.path(),
        &format!("removed-loja-{ID2}"),
        "",
        &[("index.ts", "refused")],
    );
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "old"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn rollback_after_restoring_previous_removes_refused() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "old")]);
    swap(
        root.path(),
        &format!("removed-loja-{ID}"),
        "",
        &[("index.ts", "refused")],
    );
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "old"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn deletion_after_rename_removes_it_without_restoring() {
    let root = tempfile::tempdir().unwrap();
    swap(
        root.path(),
        &format!("removed-loja-{ID}"),
        "",
        &[("index.ts", "gone")],
    );
    clean(&root);
    assert!(entries(root.path()).is_empty());
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn deletion_removal_halfway_removes_the_rest() {
    let root = tempfile::tempdir().unwrap();
    let left = swap(
        root.path(),
        &format!("removed-loja-{ID}"),
        "",
        &[("index.ts", "gone")],
    );
    fs::create_dir_all(left.join("nested")).unwrap();
    fs::write(left.join("nested/file"), "partial").unwrap();
    clean(&root);
    assert!(entries(root.path()).is_empty());
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn a_new_install_leaves_no_staging_dir() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join(".edger-install-AbCdEf");
    version(&staging, "", &[("index.ts", "package")]);
    version(&root.path().join("loja"), "", &[("index.ts", "kept")]);
    clean(&root);
    assert!(!staging.exists());
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "kept"
    );
}

#[test]
fn two_previous_for_one_folder_are_left_alone() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "new")]);
    swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "",
        &[("index.ts", "first")],
    );
    swap(
        root.path(),
        &format!("previous-loja-{ID2}"),
        "",
        &[("index.ts", "second")],
    );
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "new"
    );
    let left = fs::read_dir(root.path().join(".edger-swaps"))
        .unwrap()
        .count();
    assert_eq!(left, 2);
}

#[test]
fn names_from_an_older_edger_are_left_for_the_operator() {
    let root = tempfile::tempdir().unwrap();
    swap(
        root.path(),
        &format!("loja-{UUID}"),
        "",
        &[("index.ts", "old")],
    );
    swap(
        root.path(),
        "previous-loja-not-a-uuid",
        "",
        &[("index.ts", "old")],
    );
    clean(&root);
    assert_eq!(
        fs::read_dir(root.path().join(".edger-swaps"))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn a_name_that_only_looks_like_a_new_one_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let names = [
        // The old name of an app that starts with the word.
        "removed-notes".to_owned(),
        format!("removed-notes-{UUID}"),
        format!("previous-notes-{UUID}"),
        // As long as an id, and not one.
        format!("removed-notes-{}", "x".repeat(24)),
        format!("previous-notes-{}", "11112222333344445555666G"),
        // No folder.
        format!("removed-{ID}"),
        format!("removed--{ID}"),
        format!("Removed-notes-{ID}"),
    ];
    for name in &names {
        swap(root.path(), name, "", &[("index.ts", "only copy")]);
    }
    clean(&root);
    for name in &names {
        let kept = root.path().join(".edger-swaps").join(name).join("index.ts");
        assert!(kept.exists(), "{name}");
    }
    assert!(entries(root.path()).is_empty());
}

#[test]
fn a_swaps_link_is_never_followed() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    version(&target, "", &[("index.ts", "real")]);
    // A removed- entry behind the link: following it would delete this.
    let behind = target.join(format!("removed-loja-{ID}"));
    version(&behind, "", &[("index.ts", "behind")]);
    std::os::unix::fs::symlink(&target, root.path().join(".edger-swaps")).unwrap();
    clean(&root);
    assert!(root.path().join(".edger-swaps").is_symlink());
    assert_eq!(fs::read_to_string(target.join("index.ts")).unwrap(), "real");
    assert!(
        behind.join("index.ts").exists(),
        "the link target is untouched"
    );
}

#[test]
fn a_folder_with_non_utf8_bytes_comes_back() {
    let root = tempfile::tempdir().unwrap();
    let folder = OsString::from_vec(vec![b'l', 0xff, b'o', b'j', b'a']);
    let name = OsString::from_vec(
        b"previous-"
            .to_vec()
            .into_iter()
            .chain(folder.as_bytes().iter().copied())
            .chain(b"-".iter().copied())
            .chain(ID.as_bytes().iter().copied())
            .collect(),
    );
    let dir = root.path().join(".edger-swaps").join(&name);
    version(&dir, "", &[("index.ts", "old")]);
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join(folder).join("index.ts")).unwrap(),
        "old"
    );
    assert!(!root.path().join(".edger-swaps").exists());
}

#[test]
fn every_root_is_cleaned_in_order() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    swap(
        first.path(),
        &format!("removed-a-{ID}"),
        "",
        &[("index.ts", "x")],
    );
    swap(
        second.path(),
        &format!("removed-b-{ID}"),
        "",
        &[("index.ts", "x")],
    );
    clean_interrupted_swaps(&[first.path().to_path_buf(), second.path().to_path_buf()]);
    assert!(!first.path().join(".edger-swaps").exists());
    assert!(!second.path().join(".edger-swaps").exists());
}

#[test]
fn a_cleaned_root_without_swaps_is_untouched() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "kept")]);
    clean(&root);
    assert_eq!(
        fs::read_to_string(root.path().join("loja/index.ts")).unwrap(),
        "kept"
    );
}

/// What the next start finds after a confirmed operation on `loja`: nothing to put back,
/// also from an earlier operation that failed.
#[test]
fn a_confirmation_leaves_nothing_of_its_folder_to_put_back() {
    let root = tempfile::tempdir().unwrap();
    version(&root.path().join("loja"), "", &[("index.ts", "new")]);
    let mut own = swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "",
        &[("a", "")],
    );
    let stale = swap(
        root.path(),
        &format!("previous-loja-{ID2}"),
        "",
        &[("a", "")],
    );
    let other = swap(
        root.path(),
        &format!("previous-loja-x-{ID}"),
        "",
        &[("a", "")],
    );
    confirm_swaps(&root.path().join("loja"), Some(&mut own)).unwrap();
    assert!(own.ends_with(format!("removed-loja-{ID}")) && own.exists());
    assert!(!stale.exists() && other.exists());

    clean(&root);
    let page = fs::read_to_string(root.path().join("loja/index.ts")).unwrap();
    assert_eq!(page, "new");
    assert!(root.path().join("loja-x/a").exists());
}

#[test]
fn a_confirmation_that_fails_gives_the_name_that_the_swap_has() {
    let root = tempfile::tempdir().unwrap();
    let own = swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "",
        &[("a", "")],
    );
    // In the way of the new name.
    swap(root.path(), &format!("removed-loja-{ID}"), "", &[("a", "")]);
    let mut now = own.clone();
    assert!(confirm_swaps(&root.path().join("loja"), Some(&mut now)).is_err());
    assert_eq!(now, own);

    let mut own = swap(
        root.path(),
        &format!("previous-loja-{ID2}"),
        "",
        &[("a", "")],
    );
    assert!(confirm_swaps(&root.path().join("loja"), Some(&mut own)).is_err());
    assert!(own.exists(), "{own:?}");
}

#[test]
fn a_name_is_not_longer_than_the_one_of_an_older_edger() {
    let longest = "a".repeat(255 - UUID.len() - 1);
    for intent in [SwapIntent::Previous, SwapIntent::Removed] {
        let name = intent.name_for(longest.as_ref());
        assert!(name.len() <= 255, "{}", name.len());
        assert_eq!(SwapIntent::read(&name), Some((intent, longest.as_ref())));
    }
}

/// Its swaps are next to it, in a directory that is not of this instance alone.
#[test]
fn a_root_that_is_an_app_comes_back_and_its_neighbours_stay() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("loja");
    let neighbour = swap(
        parent.path(),
        &format!("previous-blog-{ID}"),
        "",
        &[("a", "")],
    );
    let gone = swap(
        parent.path(),
        &format!("removed-blog-{ID2}"),
        "",
        &[("a", "")],
    );
    let staging = parent.path().join(".edger-install-x");
    fs::create_dir(&staging).unwrap();
    for new_version_in_place in [false, true] {
        if new_version_in_place {
            fs::write(root.join("index.ts"), "new").unwrap();
        }
        swap(
            parent.path(),
            &format!("previous-loja-{ID}"),
            "",
            &[("index.ts", "old")],
        );
        clean_interrupted_swaps(std::slice::from_ref(&root));
        assert_eq!(fs::read_to_string(root.join("index.ts")).unwrap(), "old");
        assert!(neighbour.exists() && gone.exists() && staging.exists());
        assert_eq!(
            fs::read_dir(neighbour.parent().unwrap()).unwrap().count(),
            2
        );
    }
}

#[test]
fn a_report_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let previous = swap(
        root.path(),
        &format!("previous-loja-{ID}"),
        "",
        &[("a", "")],
    );
    let removed = swap(root.path(), &format!("removed-blog-{ID}"), "", &[("a", "")]);
    report_interrupted_swaps(&[root.path().to_path_buf()]);
    assert!(previous.exists() && removed.exists());
}
