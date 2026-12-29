//! EDG-195: what an interrupted files upload left on disk.
//!
//! A plan, written in the copies folder before the first effect on the
//! version, says which version it was, the revision before and the
//! revision it was going to write, and every step in order. The next
//! start undoes it in reverse order, only when the revision on disk is
//! still the one before; when it is the one after, the upload finished
//! and only the leftovers go. Anything else is left for the operator.
//! Leader only, before the index is loaded: an error is a `warn`.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use crate::version_dir;

pub(crate) const PLAN_FILE: &str = "plan";
pub(crate) const UPLOAD_NEW_PREFIX: &str = ".edger-upload-new-";
pub(crate) const UPLOAD_OLD_PREFIX: &str = ".edger-upload-old-";
pub(crate) const UPLOAD_PREFIX: &str = ".edger-upload-";
const MAGIC: &[u8] = b"EDG-UP1\0";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanStep {
    CreatedDir(PathBuf),
    CreatedFile(PathBuf),
    Replaced { target: PathBuf, backup: OsString },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UploadPlan {
    /// The folder of the version, in its parent.
    pub(crate) folder: OsString,
    /// Revision on disk before the upload, or `None` when there was none.
    pub(crate) before: Option<String>,
    /// Revision the upload was going to write.
    pub(crate) after: String,
    /// Name of the staging folder (`.edger-upload-new-*`), when known.
    pub(crate) staging: Option<OsString>,
    /// Steps relative to the version root, in the order they happen.
    pub(crate) steps: Vec<PlanStep>,
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode(plan: &UploadPlan) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    field(&mut out, plan.folder.as_bytes());
    match &plan.before {
        Some(before) => {
            out.push(1);
            field(&mut out, before.as_bytes());
        }
        None => out.push(0),
    }
    field(&mut out, plan.after.as_bytes());
    out.extend_from_slice(&(plan.steps.len() as u32).to_le_bytes());
    for step in &plan.steps {
        match step {
            PlanStep::CreatedDir(path) => {
                out.push(1);
                field(&mut out, path.as_os_str().as_bytes());
            }
            PlanStep::CreatedFile(path) => {
                out.push(2);
                field(&mut out, path.as_os_str().as_bytes());
            }
            PlanStep::Replaced { target, backup } => {
                out.push(3);
                field(&mut out, target.as_os_str().as_bytes());
                field(&mut out, backup.as_bytes());
            }
        }
    }
    // Trailing, so plans written before EDG-195 correction 1 still read.
    match &plan.staging {
        Some(staging) => {
            out.push(1);
            field(&mut out, staging.as_bytes());
        }
        None => out.push(0),
    }
    out
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn take(&mut self, count: usize) -> Option<&[u8]> {
        let slice = self.bytes.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(slice)
    }
    fn byte(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn field(&mut self) -> Option<Vec<u8>> {
        let count = self.u32()? as usize;
        Some(self.take(count)?.to_vec())
    }
}

fn valid_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn decode(bytes: &[u8]) -> Option<UploadPlan> {
    let mut cursor = Cursor { bytes, at: 0 };
    if cursor.take(MAGIC.len())? != MAGIC {
        return None;
    }
    let folder = OsString::from_vec(cursor.field()?);
    if folder.as_os_str().as_bytes().is_empty()
        || !valid_relative(Path::new(&folder))
        || folder.as_bytes().contains(&b'/')
    {
        return None;
    }
    let before = match cursor.byte()? {
        0 => None,
        1 => Some(String::from_utf8(cursor.field()?).ok()?),
        _ => return None,
    };
    let after = String::from_utf8(cursor.field()?).ok()?;
    if after.is_empty() {
        return None;
    }
    let mut steps = Vec::new();
    for _ in 0..cursor.u32()? {
        let kind = cursor.byte()?;
        let path = PathBuf::from(OsString::from_vec(cursor.field()?));
        if !valid_relative(&path) {
            return None;
        }
        match kind {
            1 => steps.push(PlanStep::CreatedDir(path)),
            2 => steps.push(PlanStep::CreatedFile(path)),
            3 => {
                let backup = OsString::from_vec(cursor.field()?);
                if backup.is_empty()
                    || backup.as_bytes().contains(&b'/')
                    || backup == "."
                    || backup == ".."
                {
                    return None;
                }
                steps.push(PlanStep::Replaced {
                    target: path,
                    backup,
                });
            }
            _ => return None,
        }
    }
    let staging = if cursor.at == cursor.bytes.len() {
        None
    } else {
        match cursor.byte()? {
            0 => None,
            1 => {
                let staging = OsString::from_vec(cursor.field()?);
                if !staging.as_bytes().starts_with(UPLOAD_NEW_PREFIX.as_bytes())
                    || staging.as_bytes().contains(&b'/')
                {
                    return None;
                }
                Some(staging)
            }
            _ => return None,
        }
    };
    if cursor.at != cursor.bytes.len() {
        return None;
    }
    Some(UploadPlan {
        folder,
        before,
        after,
        staging,
        steps,
    })
}

/// Writes the plan in `backup_dir`, in a temporary name, synced, then
/// renamed: a crash leaves the old plan or the new one, never a half one.
pub(crate) fn write_plan(backup_dir: &Path, plan: &UploadPlan) -> std::io::Result<()> {
    let temporary = backup_dir.join(format!("{PLAN_FILE}.tmp-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = file
        .write_all(&encode(plan))
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, backup_dir.join(PLAN_FILE)));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Ok(dir) = std::fs::File::open(backup_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Removes the plan file, through a descriptor, when there is one.
pub(crate) fn remove_plan(backup_dir: &Path) -> std::io::Result<()> {
    let Ok(dir) = version_dir::open_canonical_dir(backup_dir) else {
        return Ok(());
    };
    match rustix::fs::unlinkat(&dir, PLAN_FILE, rustix::fs::AtFlags::empty()) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_plan(old: &Path) -> Result<Option<UploadPlan>, ()> {
    let Ok(dir) = version_dir::open_canonical_dir(old) else {
        return Err(());
    };
    let mut file = match version_dir::open_file(&dir, OsStr::new(PLAN_FILE)) {
        Ok(file) => file,
        Err(version_dir::DirError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(_) => return Err(()),
    };
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Err(());
    }
    decode(&bytes).map(Some).ok_or(())
}

/// The revision first line on disk, or `None` when there is no marker.
pub(crate) fn read_revision(version: &std::os::fd::OwnedFd) -> std::io::Result<Option<String>> {
    let mut raw = String::new();
    match version_dir::open_file(version, OsStr::new(crate::deploy::REVISION_FILE)) {
        Ok(mut file) => {
            file.read_to_string(&mut raw)?;
            Ok(raw
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned))
        }
        Err(version_dir::DirError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error.into_io()),
    }
}

fn is_legacy(name: &OsStr) -> bool {
    let Some(rest) = name.as_bytes().strip_prefix(UPLOAD_PREFIX.as_bytes()) else {
        return false;
    };
    rest.len() == 6 && rest.iter().all(|byte| byte.is_ascii_alphanumeric())
}

pub fn report_interrupted_uploads(roots: &[PathBuf]) {
    for (place, _) in roots.iter().map(|root| upload_place(root)) {
        if std::fs::read_dir(&place).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .as_os_str()
                    .as_bytes()
                    .starts_with(UPLOAD_PREFIX.as_bytes())
            })
        }) {
            tracing::warn!(
                path = %place.display(),
                "interrupted uploads: without the leader lock nothing here is undone or removed; look at it by hand"
            );
        }
    }
}

/// Clean every root, in the order given. Never fails. Only with the leader lock.
pub fn clean_interrupted_uploads(roots: &[PathBuf]) {
    for (place, only) in roots.iter().map(|root| upload_place(root)) {
        clean_place(&place, only.as_deref());
    }
}

fn upload_place(root: &Path) -> (PathBuf, Option<OsString>) {
    // A root that is an app uses its canonical path: its folders are
    // siblings of the destination, not of the link.
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let is_app = !root.exists() || crate::manifest_loader::is_worker_dir(&root);
    match (root.parent(), root.file_name()) {
        (Some(parent), Some(folder)) if is_app => {
            let here = parent.as_os_str().is_empty();
            let parent = if here { Path::new(".") } else { parent };
            (parent.to_path_buf(), Some(folder.to_os_string()))
        }
        _ => (root.to_path_buf(), None),
    }
}

fn clean_place(place: &Path, only: Option<&OsStr>) {
    let canonical = match std::fs::canonicalize(place) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(path = %place.display(), error = %error, "interrupted uploads: place cannot be read");
            return;
        }
    };
    let place = canonical.as_path();
    let Ok(place_dir) = version_dir::open_canonical_dir(place) else {
        tracing::warn!(path = %place.display(), "interrupted uploads: place cannot be opened");
        return;
    };
    let Ok(names) = version_dir::names(&place_dir) else {
        tracing::warn!(path = %place.display(), "interrupted uploads: place cannot be listed");
        return;
    };
    let planned = handle_plans(&place_dir, place, &names, only);
    for name in &names {
        let bytes = name.as_bytes();
        if bytes.starts_with(UPLOAD_NEW_PREFIX.as_bytes())
            || bytes.starts_with(UPLOAD_OLD_PREFIX.as_bytes())
        {
            if planned.contains(name) {
                continue;
            }
            // A folder with a plan was handled above; a planless one of
            // this instance has no sole copy in it. A root that is an app
            // only touches folders with a plan naming it.
            if only.is_some() {
                continue;
            }
            if let Err(error) = version_dir::remove_entry(&place_dir, name) {
                tracing::warn!(
                    path = %place.join(name).display(),
                    error = %error,
                    "interrupted uploads: planless folder could not be removed"
                );
            }
        } else if bytes.starts_with(UPLOAD_PREFIX.as_bytes()) && is_legacy(name) {
            tracing::warn!(
                path = %place.join(name).display(),
                "interrupted uploads: folder from an older EdgeR is left for the operator"
            );
        }
    }
    if only.is_none() {
        clean_linked_versions(place, &names);
    }
}

/// A version that is a link to a folder elsewhere: its upload folders
/// are siblings of the destination, so look there too, only for the
/// plans of that version.
fn clean_linked_versions(place: &Path, names: &[OsString]) {
    for name in names {
        let link = place.join(name);
        let Ok(metadata) = std::fs::symlink_metadata(&link) else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(destination) = std::fs::canonicalize(&link) else {
            continue;
        };
        let (Some(parent), Some(folder)) = (destination.parent(), destination.file_name()) else {
            continue;
        };
        if parent == place {
            continue;
        }
        let Ok(parent_dir) = version_dir::open_canonical_dir(parent) else {
            continue;
        };
        let Ok(linked_names) = version_dir::names(&parent_dir) else {
            continue;
        };
        handle_plans(&parent_dir, parent, &linked_names, Some(folder));
    }
}

/// Finishes the uploads whose plans are here, of `only` when there is one, and
/// says which folders have a plan: the sweep leaves these alone. Of two plans of
/// one version with the same revision before, nobody knows which came first, so
/// both stay.
fn handle_plans(
    place_dir: &std::os::fd::OwnedFd,
    place: &Path,
    names: &[OsString],
    only: Option<&OsStr>,
) -> Vec<OsString> {
    let mut with_plan = Vec::new();
    let mut plans: Vec<(&OsString, UploadPlan)> = Vec::new();
    for name in names {
        if !name.as_bytes().starts_with(UPLOAD_OLD_PREFIX.as_bytes()) {
            continue;
        }
        match read_plan(&place.join(name)) {
            Ok(None) => continue,
            Ok(Some(plan)) if only.is_none_or(|only| plan.folder == only) => {
                plans.push((name, plan));
            }
            Ok(Some(_)) => {}
            Err(()) => {
                tracing::warn!(path = %place.join(name).display(), "interrupted uploads: plan cannot be read; leaving it");
            }
        }
        with_plan.push(name.clone());
    }
    for (name, plan) in &plans {
        let same =
            |other: &UploadPlan| (&other.folder, &other.before) == (&plan.folder, &plan.before);
        if plans.iter().filter(|(_, other)| same(other)).count() > 1 {
            tracing::warn!(path = %place.join(name).display(), "interrupted uploads: two plans of one version with the same revision before; leaving both");
        } else {
            finish(place_dir, place, name, plan);
        }
    }
    with_plan
}

fn finish(place_dir: &std::os::fd::OwnedFd, place: &Path, name: &OsStr, plan: &UploadPlan) {
    let old = place.join(name);
    let version = place.join(&plan.folder);
    if std::fs::symlink_metadata(&version).is_err() {
        tracing::warn!(path = %version.display(), "interrupted uploads: version is gone; leaving the plan");
        return;
    }
    let Ok(version_dir_fd) = version_dir::open_canonical_dir(&version) else {
        tracing::warn!(path = %version.display(), "interrupted uploads: version cannot be opened; leaving the plan");
        return;
    };
    let Ok(revision) = read_revision(&version_dir_fd) else {
        tracing::warn!(path = %version.display(), "interrupted uploads: revision cannot be read; leaving the plan");
        return;
    };
    if revision.as_deref() == Some(plan.after.as_str()) {
        remove_leftover(place_dir, place, name, plan);
        return;
    }
    if revision != plan.before {
        tracing::warn!(path = %old.display(), "interrupted uploads: revision is neither the one before nor the one after; leaving the plan");
        return;
    }
    if undo_plan(&version_dir_fd, &old, plan) {
        remove_leftover(place_dir, place, name, plan);
    }
}

/// The folder of the new files goes first: only the plan, in the other one, says
/// whose it is.
fn remove_leftover(
    place_dir: &std::os::fd::OwnedFd,
    place: &Path,
    name: &OsStr,
    plan: &UploadPlan,
) {
    for leftover in plan.staging.as_deref().into_iter().chain([name]) {
        match version_dir::remove_entry(place_dir, leftover) {
            Ok(()) => {}
            // An upload that failed while EdgeR lived removed its new files.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %place.join(leftover).display(), error = %error, "interrupted uploads: leftovers could not be removed");
            }
        }
    }
}

/// Undoes `plan` in reverse order through descriptors. A step that
/// never happened (no backup, no parent, no entry) counts as done.
/// Used by the next start and by a bump that fails in-process.
pub(crate) fn undo_plan(version: &std::os::fd::OwnedFd, old: &Path, plan: &UploadPlan) -> bool {
    let mut clean = true;
    for step in plan.steps.iter().rev() {
        let ok = match step {
            PlanStep::CreatedDir(path) | PlanStep::CreatedFile(path) => {
                remove_created(version, path, matches!(step, PlanStep::CreatedDir(_)))
            }
            PlanStep::Replaced { target, backup } => restore_backup(version, old, target, backup),
        };
        if !ok {
            clean = false;
        }
    }
    clean
}

fn parent_of(version: &std::os::fd::OwnedFd, path: &Path) -> Option<std::os::fd::OwnedFd> {
    let parent = path.parent().unwrap_or(Path::new(""));
    version_dir::open_beneath(version, parent, version_dir::READ_DIR).ok()
}

fn remove_created(version: &std::os::fd::OwnedFd, path: &Path, is_dir: bool) -> bool {
    let Some(dir) = parent_of(version, path) else {
        // A parent that was itself a predicted creation and never
        // happened means this step never happened either.
        let parent = path.parent().unwrap_or(Path::new(""));
        if !parent.as_os_str().is_empty()
            && version_dir::open_beneath(version, parent, version_dir::READ_DIR)
                .is_err_and(|err| matches!(err, version_dir::DirError::Io(error) if error.kind() == std::io::ErrorKind::NotFound))
        {
            return true;
        }
        tracing::warn!(path = %path.display(), "interrupted uploads: parent cannot be opened");
        return false;
    };
    let Some(name) = path.file_name() else {
        return false;
    };
    let flags = if is_dir {
        rustix::fs::AtFlags::REMOVEDIR
    } else {
        rustix::fs::AtFlags::empty()
    };
    match rustix::fs::unlinkat(&dir, name, flags) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => true,
        // A created folder that someone filled is not ours to empty:
        // it stays, with a warn, and the step counts as done.
        Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) if is_dir => {
            tracing::warn!(path = %path.display(), "interrupted uploads: created folder is not empty; leaving it");
            true
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "interrupted uploads: created entry could not be removed; leaving the plan");
            false
        }
    }
}

fn restore_backup(
    version: &std::os::fd::OwnedFd,
    old: &Path,
    target: &Path,
    backup: &OsStr,
) -> bool {
    let backup_path = old.join(backup);
    match std::fs::symlink_metadata(&backup_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Ok(metadata) if !metadata.file_type().is_file() => {
            tracing::warn!(path = %backup_path.display(), "interrupted uploads: backup is not a file; leaving the plan");
            return false;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(path = %backup_path.display(), error = %error, "interrupted uploads: backup cannot be told; leaving the plan");
            return false;
        }
    }
    let Some(dir) = parent_of(version, target) else {
        tracing::warn!(path = %target.display(), "interrupted uploads: parent cannot be opened");
        return false;
    };
    let Some(name) = target.file_name() else {
        return false;
    };
    match rustix::fs::renameat(rustix::fs::CWD, &backup_path, &dir, name) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(path = %target.display(), error = %error, "interrupted uploads: backup could not be restored; leaving the plan");
            false
        }
    }
}
