use std::path::{Component, Path, PathBuf};

use edger_orchestrator::{discover_worker_dirs, ManifestIndex};

fn materialize(path: &Path) -> anyhow::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(path.canonicalize()?)
}

// The unknown future worker is one abstract component. While it remains on
// the stack the existing scan root covers the result; after it is cancelled,
// the rest of the path is resolved by the filesystem from the known root.
fn future_cache_path(scan_root: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    let mut depth = 1usize;
    let mut components = relative.components();
    for component in components.by_ref() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth == 0 {
                    return Ok(scan_root.join(components.as_path()));
                }
            }
            _ => anyhow::bail!("relative cache path has a root component"),
        }
    }
    Ok(scan_root.to_path_buf())
}

pub(super) fn protection_roots(
    users: &[PathBuf],
    core: &Path,
    overlay: &Path,
    index: &ManifestIndex,
) -> anyhow::Result<Vec<PathBuf>> {
    let cwd = std::env::current_dir()?;
    let mut roots = Vec::new();
    let mut future_roots = Vec::new();
    for user in users {
        let root = user.canonicalize()?;
        future_roots.push(root.clone());
        roots.push(root);
    }
    roots.push(core.canonicalize()?);
    let overlay = materialize(overlay)?;
    future_roots.push(overlay.clone());
    roots.push(overlay);

    let mut workers = Vec::new();
    for worker in index.worker_refs() {
        let root = worker.dir.canonicalize()?;
        workers.push(root.clone());
        roots.push(root);
    }
    // A version that the boot left out counts too: a rescan can bring it in
    // later, and this check does not run again (EDG-117). It is only read: a
    // broken app stops no boot, and what does not exist holds no key.
    let mut left_out = Vec::new();
    for dir in discover_worker_dirs(&future_roots)? {
        match dir.canonicalize() {
            Ok(root) if !workers.contains(&root) => {
                left_out.push(root.clone());
                roots.push(root);
            }
            _ => {}
        }
    }

    let deno = std::env::var("DENO_DIR").ok();
    let home = std::env::var("HOME").ok();
    let cache = std::env::var("EDGER_DENO_CACHE_ROOT").ok();
    for path in edger_isolation::deno_cache_protection_roots(
        deno.as_deref(),
        home.as_deref(),
        None,
        cache.as_deref(),
    ) {
        if path.is_absolute() {
            roots.extend(cache_places(&path)?);
        } else {
            roots.extend(cache_places(&cwd.join(&path))?);
            for worker in &workers {
                roots.extend(cache_places(&worker.join(&path))?);
            }
            roots.extend(left_out.iter().flat_map(|dir| {
                let cache = dir.join(&path);
                [cache.canonicalize(), by_text(&cache).canonicalize()]
                    .into_iter()
                    .flatten()
            }));
            for root in &future_roots {
                roots.extend(cache_places(&future_cache_path(root, &path)?)?);
            }
        }
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// The disk and the text can disagree about a `..`: after a link, or after a
/// directory that does not exist. Deno may follow either, so both count. Only
/// the place on the disk is created, as the cache of an app that is served.
fn cache_places(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut places = vec![materialize(path)?];
    places.extend(by_text(path).canonicalize().ok());
    Ok(places)
}

/// `path` without `.` and `..`, resolved by the text alone.
fn by_text(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn future_worker_cache_is_covered_before_and_after_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let scan = tmp.path().join("scan");
        std::fs::create_dir(&scan).unwrap();
        let scan = scan.canonicalize().unwrap();
        assert_eq!(
            future_cache_path(&scan, Path::new("nested/../cache")).unwrap(),
            scan
        );
        assert_eq!(
            materialize(&future_cache_path(&scan, Path::new("nested/../../shared")).unwrap())
                .unwrap(),
            scan.join("shared").canonicalize().unwrap()
        );
        assert_eq!(
            materialize(&future_cache_path(&scan, Path::new("../..")).unwrap()).unwrap(),
            tmp.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn a_parent_after_a_link_counts_on_the_disk_and_by_the_text() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("external/a/b")).unwrap();
        std::fs::create_dir(root.join("scan")).unwrap();
        symlink(root.join("external/a/b"), root.join("scan/link")).unwrap();
        let path = future_cache_path(&root.join("scan"), Path::new("../link/../../shared"));
        let path = path.unwrap();
        assert_eq!(cache_places(&path).unwrap(), [root.join("external/shared")]);
        assert!(!root.join("shared").exists());
        std::fs::create_dir(root.join("shared")).unwrap();
        assert_eq!(
            cache_places(&path).unwrap(),
            [root.join("external/shared"), root.join("shared")]
        );
    }

    #[test]
    fn existing_symlink_is_resolved_before_parent_and_modes_are_preserved() {
        let tmp = tempfile::tempdir().unwrap();
        let worker = tmp.path().join("worker");
        let external = tmp.path().join("external");
        std::fs::create_dir(&worker).unwrap();
        std::fs::create_dir(&external).unwrap();
        std::fs::create_dir(external.join("target")).unwrap();
        symlink(external.join("target"), worker.join("link")).unwrap();
        let created = materialize(&worker.join("link/../new-cache")).unwrap();
        assert_eq!(created, external.join("new-cache").canonicalize().unwrap());
        assert_eq!(
            std::fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::set_permissions(&created, std::fs::Permissions::from_mode(0o750)).unwrap();
        materialize(&created).unwrap();
        assert_eq!(
            std::fs::metadata(&created).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }
}
