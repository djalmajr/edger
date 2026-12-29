//! EDG-195: the disk state an interrupted upload left, then the start
//! function. The oracle is the tree of the version before and after.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::interrupted_uploads::{
    clean_interrupted_uploads, report_interrupted_uploads, write_plan, PlanStep, UploadPlan,
};

const BEFORE: &str = "rev-before";
const AFTER: &str = "rev-after";

fn plan(steps: Vec<PlanStep>) -> UploadPlan {
    UploadPlan {
        folder: OsString::from("loja"),
        before: Some(BEFORE.to_owned()),
        after: AFTER.to_owned(),
        staging: None,
        steps,
    }
}

fn version(root: &Path, revision: Option<&str>, contents: &[(&str, &str)]) -> PathBuf {
    let dir = root.join("loja");
    fs::create_dir_all(&dir).unwrap();
    for (name, text) in contents {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    if let Some(revision) = revision {
        fs::write(dir.join(".edger-revision"), format!("{revision}\n")).unwrap();
    }
    dir
}

fn old_dir(root: &Path, suffix: &str) -> PathBuf {
    let dir = root.join(format!(".edger-upload-old-{suffix}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn clean(root: &Path) {
    clean_interrupted_uploads(&[root.to_path_buf()]);
}

fn no_upload_leftovers(root: &Path) {
    let names: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.as_bytes().starts_with(b".edger-upload-"))
        .collect();
    assert!(names.is_empty(), "{names:?}");
}

#[test]
fn undo_restores_replaced_and_removes_created() {
    let root = tempfile::tempdir().unwrap();
    let base = version(
        root.path(),
        Some(BEFORE),
        &[("index.ts", "new"), ("new/inner.txt", "inner")],
    );
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    fs::write(old.join("2"), "kept").unwrap();
    write_plan(
        &old,
        &plan(vec![
            PlanStep::CreatedDir(PathBuf::from("new")),
            PlanStep::CreatedFile(PathBuf::from("new/inner.txt")),
            PlanStep::Replaced {
                target: PathBuf::from("index.ts"),
                backup: OsString::from("0"),
            },
        ]),
    )
    .unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
    assert!(!base.join("new").exists());
    assert_eq!(
        fs::read_to_string(base.join(".edger-revision")).unwrap(),
        "rev-before\n"
    );
    no_upload_leftovers(root.path());
}

#[test]
fn undo_restores_mode_and_keeps_unplanned_files() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("a.txt", "new")]);
    fs::set_permissions(base.join("a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    fs::set_permissions(old.join("0"), fs::Permissions::from_mode(0o640)).unwrap();
    write_plan(
        &old,
        &plan(vec![PlanStep::Replaced {
            target: PathBuf::from("a.txt"),
            backup: OsString::from("0"),
        }]),
    )
    .unwrap();
    fs::write(base.join("untouched.txt"), "stay").unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("a.txt")).unwrap(), "old");
    assert_eq!(
        fs::metadata(base.join("a.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert_eq!(
        fs::read_to_string(base.join("untouched.txt")).unwrap(),
        "stay"
    );
}

#[test]
fn a_missing_backup_means_the_step_never_happened() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("fresh.txt", "fresh")]);
    let old = old_dir(root.path(), "abc");
    // The replaced step's backup is gone: skip it, undo the rest.
    write_plan(
        &old,
        &plan(vec![
            PlanStep::CreatedFile(PathBuf::from("fresh.txt")),
            PlanStep::Replaced {
                target: PathBuf::from("index.ts"),
                backup: OsString::from("1"),
            },
        ]),
    )
    .unwrap();
    clean(root.path());
    assert!(!base.join("fresh.txt").exists());
    no_upload_leftovers(root.path());
}

#[test]
fn the_after_revision_keeps_the_new_version_and_deletes_leftovers() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(AFTER), &[("index.ts", "new")]);
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    write_plan(
        &old,
        &plan(vec![PlanStep::Replaced {
            target: PathBuf::from("index.ts"),
            backup: OsString::from("0"),
        }]),
    )
    .unwrap();
    let staging = root.path().join(".edger-upload-new-xyz");
    fs::create_dir_all(&staging).unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "new");
    no_upload_leftovers(root.path());
}

#[test]
fn a_third_revision_leaves_everything() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some("someone-else"), &[("index.ts", "new")]);
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    write_plan(
        &old,
        &plan(vec![PlanStep::Replaced {
            target: PathBuf::from("index.ts"),
            backup: OsString::from("0"),
        }]),
    )
    .unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "new");
    assert!(old.join("plan").exists());
}

#[test]
fn a_gone_version_leaves_the_plan() {
    let root = tempfile::tempdir().unwrap();
    let old = old_dir(root.path(), "abc");
    write_plan(&old, &plan(vec![])).unwrap();
    clean(root.path());
    assert!(old.exists());
}

#[test]
fn a_corrupt_plan_is_left() {
    let root = tempfile::tempdir().unwrap();
    version(root.path(), Some(BEFORE), &[("index.ts", "old")]);
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("plan"), b"not a plan").unwrap();
    clean(root.path());
    assert!(old.join("plan").exists());
}

#[test]
fn a_path_that_escapes_the_version_is_not_undone() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("index.ts", "old")]);
    let old = old_dir(root.path(), "abc");
    write_plan(
        &old,
        &plan(vec![PlanStep::CreatedFile(PathBuf::from("../escape.txt"))]),
    )
    .unwrap();
    clean(root.path());
    assert!(old.join("plan").exists());
    assert!(!root.path().join("escape.txt").exists());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
}

#[test]
fn planless_folders_are_removed_but_a_legacy_one_is_not() {
    let root = tempfile::tempdir().unwrap();
    version(root.path(), Some(BEFORE), &[("index.ts", "old")]);
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    let staging = root.path().join(".edger-upload-new-xyz");
    fs::create_dir_all(staging.join("sub")).unwrap();
    let legacy = root.path().join(".edger-upload-AbC123");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("file"), "keep").unwrap();
    clean(root.path());
    assert!(!old.exists());
    assert!(!staging.exists());
    assert_eq!(fs::read_to_string(legacy.join("file")).unwrap(), "keep");
}

#[test]
fn a_link_in_the_middle_keeps_the_plan() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("index.ts", "old")]);
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, base.join("sub")).unwrap();
    let old = old_dir(root.path(), "abc");
    write_plan(
        &old,
        &plan(vec![PlanStep::CreatedFile(PathBuf::from("sub/evil.txt"))]),
    )
    .unwrap();
    clean(root.path());
    assert!(old.join("plan").exists());
    assert!(!outside.join("evil.txt").exists());
}

#[test]
fn a_non_empty_created_dir_stays_but_the_plan_goes() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("new/extra.txt", "extra")]);
    let old = old_dir(root.path(), "abc");
    write_plan(
        &old,
        &plan(vec![PlanStep::CreatedDir(PathBuf::from("new"))]),
    )
    .unwrap();
    clean(root.path());
    assert!(base.join("new/extra.txt").exists());
    assert!(!old.exists());
    no_upload_leftovers(root.path());
}

#[test]
fn a_second_clean_finishes_a_first_one_cut_short() {
    let root = tempfile::tempdir().unwrap();
    let base = version(
        root.path(),
        Some(BEFORE),
        &[("index.ts", "new"), ("fresh.txt", "fresh")],
    );
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    write_plan(
        &old,
        &plan(vec![
            PlanStep::CreatedFile(PathBuf::from("fresh.txt")),
            PlanStep::Replaced {
                target: PathBuf::from("index.ts"),
                backup: OsString::from("0"),
            },
        ]),
    )
    .unwrap();
    // The first clean restored the backup but died before the rest.
    fs::rename(old.join("0"), base.join("index.ts")).unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
    assert!(!base.join("fresh.txt").exists());
    no_upload_leftovers(root.path());
    // Running again changes nothing.
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
}

#[test]
fn a_root_that_is_an_app_keeps_its_neighbours() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("loja");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".edger-revision"), format!("{BEFORE}\n")).unwrap();
    fs::write(root.join("index.ts"), "new").unwrap();
    let own = parent.path().join(".edger-upload-old-own");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("0"), "old").unwrap();
    write_plan(
        &own,
        &plan(vec![PlanStep::Replaced {
            target: PathBuf::from("index.ts"),
            backup: OsString::from("0"),
        }]),
    )
    .unwrap();
    let neighbour = parent.path().join(".edger-upload-old-neighbour");
    fs::create_dir_all(&neighbour).unwrap();
    let mut neighbour_plan = plan(vec![]);
    neighbour_plan.folder = OsString::from("blog");
    write_plan(&neighbour, &neighbour_plan).unwrap();
    let planless = parent.path().join(".edger-upload-new-xyz");
    fs::create_dir_all(&planless).unwrap();
    clean_interrupted_uploads(std::slice::from_ref(&root));
    assert_eq!(fs::read_to_string(root.join("index.ts")).unwrap(), "old");
    assert!(!own.exists());
    assert!(neighbour.exists());
    assert!(planless.exists());
}

#[test]
fn a_report_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    version(root.path(), Some(BEFORE), &[("index.ts", "new")]);
    let old = old_dir(root.path(), "abc");
    write_plan(&old, &plan(vec![])).unwrap();
    report_interrupted_uploads(&[root.path().to_path_buf()]);
    assert!(old.exists());
}

#[test]
fn a_non_utf8_folder_is_undone() {
    let root = tempfile::tempdir().unwrap();
    let folder = OsString::from_vec(vec![b'l', 0xff, b'o', b'j', b'a']);
    let base = root.path().join(&folder);
    fs::create_dir_all(&base).unwrap();
    fs::write(base.join(".edger-revision"), format!("{BEFORE}\n")).unwrap();
    fs::write(base.join("index.ts"), "new").unwrap();
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    let mut upload_plan = plan(vec![PlanStep::Replaced {
        target: PathBuf::from("index.ts"),
        backup: OsString::from("0"),
    }]);
    upload_plan.folder = folder.clone();
    write_plan(&old, &upload_plan).unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
    no_upload_leftovers(root.path());
}

#[test]
fn the_staging_folder_named_by_the_plan_goes_too() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("index.ts", "new")]);
    let old = old_dir(root.path(), "abc");
    fs::write(old.join("0"), "old").unwrap();
    let staging = root.path().join(".edger-upload-new-xyz");
    fs::create_dir_all(&staging).unwrap();
    let mut upload_plan = plan(vec![PlanStep::Replaced {
        target: PathBuf::from("index.ts"),
        backup: OsString::from("0"),
    }]);
    upload_plan.staging = Some(OsString::from(".edger-upload-new-xyz"));
    write_plan(&old, &upload_plan).unwrap();
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "old");
    assert!(!staging.exists());
    no_upload_leftovers(root.path());
}

#[test]
fn two_plans_with_the_same_before_revision_are_both_left() {
    let root = tempfile::tempdir().unwrap();
    let base = version(root.path(), Some(BEFORE), &[("index.ts", "new")]);
    for suffix in ["one", "two"] {
        let old = old_dir(root.path(), suffix);
        fs::write(old.join("0"), "old").unwrap();
        write_plan(
            &old,
            &plan(vec![PlanStep::Replaced {
                target: PathBuf::from("index.ts"),
                backup: OsString::from("0"),
            }]),
        )
        .unwrap();
    }
    clean(root.path());
    assert_eq!(fs::read_to_string(base.join("index.ts")).unwrap(), "new");
    assert!(root.path().join(".edger-upload-old-one/plan").exists());
    assert!(root.path().join(".edger-upload-old-two/plan").exists());
}

#[test]
fn a_version_that_is_a_link_is_undone_at_its_destination() {
    let parent = tempfile::tempdir().unwrap();
    let elsewhere = parent.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let real = elsewhere.join("real-loja");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join(".edger-revision"), format!("{BEFORE}\n")).unwrap();
    fs::write(real.join("index.ts"), "new").unwrap();
    std::os::unix::fs::symlink(&real, parent.path().join("loja")).unwrap();
    let old = elsewhere.join(".edger-upload-old-dead");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("0"), "old").unwrap();
    let mut upload_plan = plan(vec![PlanStep::Replaced {
        target: PathBuf::from("index.ts"),
        backup: OsString::from("0"),
    }]);
    upload_plan.folder = OsString::from("real-loja");
    write_plan(&old, &upload_plan).unwrap();
    clean_interrupted_uploads(&[parent.path().to_path_buf()]);
    assert_eq!(fs::read_to_string(real.join("index.ts")).unwrap(), "old");
    assert!(!old.exists());
}

#[test]
fn a_root_that_is_an_app_through_a_link_uses_its_canonical_place() {
    let parent = tempfile::tempdir().unwrap();
    let real_root = parent.path().join("real");
    fs::create_dir_all(&real_root).unwrap();
    fs::write(real_root.join("manifest.yaml"), "name: real\n").unwrap();
    fs::write(real_root.join(".edger-revision"), format!("{BEFORE}\n")).unwrap();
    fs::write(real_root.join("index.ts"), "new").unwrap();
    std::os::unix::fs::symlink(&real_root, parent.path().join("loja")).unwrap();
    let old = parent.path().join(".edger-upload-old-dead");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("0"), "old").unwrap();
    let mut upload_plan = plan(vec![PlanStep::Replaced {
        target: PathBuf::from("index.ts"),
        backup: OsString::from("0"),
    }]);
    upload_plan.folder = OsString::from("real");
    write_plan(&old, &upload_plan).unwrap();
    clean_interrupted_uploads(&[parent.path().join("loja")]);
    assert_eq!(
        fs::read_to_string(real_root.join("index.ts")).unwrap(),
        "old"
    );
    assert!(!old.exists());
}
