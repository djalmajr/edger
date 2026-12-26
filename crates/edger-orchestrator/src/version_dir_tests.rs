//! EDG-41: a directory or a file of a version swapped for a link in the middle
//! of an operation. Each test stops the operation at a named point, so nothing
//! here depends on luck. The behavior without a race is in
//! `tests/version_dir_links.rs`.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::version_dir::testing::{at, still_waiting, take_durable_steps};
use crate::version_dir::Point;
use crate::OrchestratorState;

struct StubFactory;

impl edger_worker::IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(edger_isolation::MockIsolate::new())
    }
}

/// `app@1.0.0` in a worker root, with `dir/a.txt`, `dir/inner/b.txt` and the
/// same names in a directory outside the version.
struct Lab {
    _tmp: tempfile::TempDir,
    version: PathBuf,
    outside: PathBuf,
    state: OrchestratorState,
}

impl Lab {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let version = root.join("apps/app@1.0.0");
        let outside = root.join("outside");
        for (base, text) in [(&version, "inside"), (&outside, "outside")] {
            fs::create_dir_all(base.join("dir/inner")).unwrap();
            fs::write(base.join("dir/a.txt"), text).unwrap();
            fs::write(base.join("dir/inner/b.txt"), text).unwrap();
        }
        fs::write(
            version.join("manifest.yaml"),
            "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        )
        .unwrap();
        fs::write(version.join("index.ts"), "").unwrap();
        fs::write(version.join(".edger-revision"), "first\n").unwrap();
        let pool = edger_worker::WorkerPool::with_factory(
            edger_worker::PoolConfig::default(),
            std::sync::Arc::new(StubFactory),
        );
        let server = crate::ServerState::new_unready();
        server.mark_ready(pool.clone());
        let state = OrchestratorState {
            server,
            pool,
            index: crate::load_manifests_from_dirs(&[root.join("apps")]).unwrap(),
            auth: crate::ControlAuth::with_static_key("test-root"),
        };
        Self {
            _tmp: tmp,
            version,
            outside,
            state,
        }
    }

    /// Moves `name` of the version aside and puts a link to the same name
    /// outside in its place.
    fn swap(&self, name: &str) -> impl FnOnce() + 'static {
        let (path, target) = (self.version.join(name), self.outside.join(name));
        move || {
            fs::rename(&path, path.with_extension("moved")).unwrap();
            symlink(target, path).unwrap();
        }
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/admin/workers/app/{uri}"))
            .header("authorization", "Bearer test-root")
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = crate::build_pipeline(self.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    async fn delete(&self, path: &str) -> Value {
        let body = json!({ "paths": [path] });
        let (status, bytes) = self
            .send("POST", "files/delete?version=1.0.0", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&bytes).unwrap()
    }

    fn assert_outside_untouched(&self) {
        for name in ["dir/a.txt", "dir/inner/b.txt"] {
            let text = fs::read_to_string(self.outside.join(name)).unwrap();
            assert_eq!(text, "outside", "{name}");
        }
        let mut names: Vec<_> = fs::read_dir(&self.outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["dir"]);
    }
}

fn code(bytes: &[u8]) -> String {
    let body: Value = serde_json::from_slice(bytes).unwrap();
    body["code"].as_str().unwrap().to_owned()
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink())
}

// [E1] [concurrency]
#[tokio::test]
async fn a_delete_whose_directory_becomes_a_link_after_the_check_is_refused() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    at(Point::DeleteChecked, lab.swap("dir"));
    let body = lab.delete("dir/a.txt").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!([]));
    assert_eq!(body["errors"][0]["code"], "FORBIDDEN", "{body}");
    lab.assert_outside_untouched();
    assert!(lab.version.join("dir.moved/a.txt").exists());
}

// [E1] [concurrency] The directory that was opened is the one that loses the
// file, wherever it is by then.
#[tokio::test]
async fn a_delete_whose_directory_becomes_a_link_after_the_open_stays_in_the_version() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    for (path, gone) in [
        ("dir/a.txt", "dir.moved/a.txt"),
        ("dir/inner", "dir.moved/inner"),
    ] {
        let lab = Lab::new();
        at(Point::DeleteOpened, lab.swap("dir"));
        let body = lab.delete(path).await;
        assert!(!still_waiting());
        assert_eq!(body["deleted"], json!([path]), "{body}");
        lab.assert_outside_untouched();
        assert!(!lab.version.join(gone).exists(), "{path}");
    }
}

// [E1] [concurrency] The directory to remove turns into a link right before it
// is opened: the link goes, as a link.
#[tokio::test]
async fn a_recursive_delete_does_not_enter_a_link() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    at(Point::TreeDirSeen, lab.swap("dir"));
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["dir"]), "{body}");
    lab.assert_outside_untouched();
    assert!(!is_link(&lab.version.join("dir")));
    assert!(lab.version.join("dir.moved/a.txt").exists());
}

/// Runs `hook` when a recursive delete meets its `count`-th directory.
fn at_directory(count: usize, hook: impl FnOnce() + 'static) {
    if count == 1 {
        at(Point::TreeDirSeen, hook);
    } else {
        at(Point::TreeDirSeen, move || at_directory(count - 1, hook));
    }
}

// [E1] [concurrency] The same below the first level, on the way down.
#[tokio::test]
async fn a_recursive_delete_does_not_enter_a_link_at_any_level() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let inner = lab.version.join("dir/inner");
    let (aside, target) = (lab.version.join("aside"), lab.outside.join("dir/inner"));
    at_directory(2, move || {
        fs::rename(&inner, aside).unwrap();
        symlink(target, inner).unwrap();
    });
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["dir"]), "{body}");
    lab.assert_outside_untouched();
    assert!(lab.version.join("aside/b.txt").exists());
}

// [E1] [concurrency] And on the way up: the directory it is in was taken to
// another place, where `..` is not the directory it came from.
#[tokio::test]
async fn a_recursive_delete_does_not_go_up_to_another_directory() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    fs::create_dir(lab.version.join("dir/inner/last")).unwrap();
    fs::write(lab.version.join("dir/inner/last/c.txt"), "").unwrap();
    fs::remove_file(lab.version.join("dir/a.txt")).unwrap();
    let (inner, elsewhere) = (
        lab.version.join("dir/inner"),
        lab.version.with_file_name("elsewhere"),
    );
    fs::create_dir(&elsewhere).unwrap();
    let moved = elsewhere.join("inner");
    let to = moved.clone();
    at_directory(3, move || fs::rename(inner, to).unwrap());
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["errors"][0]["code"], "DEPLOY_INTERNAL", "{body}");
    assert!(moved.exists(), "nothing goes from the other directory");
}

// [E4] Another process removed a directory during the delete.
#[tokio::test]
async fn a_recursive_delete_goes_on_when_an_entry_is_already_gone() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let inner = lab.version.join("dir/inner");
    at_directory(2, move || fs::remove_dir_all(inner).unwrap());
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["dir"]), "{body}");
    assert!(!lab.version.join("dir").exists());
}

// The same one step later: the delete is already below that directory.
#[tokio::test]
async fn a_recursive_delete_goes_on_when_the_directory_it_is_in_is_gone() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let inner = lab.version.join("dir/inner");
    fs::create_dir_all(inner.join("leaf")).unwrap();
    at_directory(3, move || fs::remove_dir_all(inner).unwrap());
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["dir"]), "{body}");
    assert!(!lab.version.join("dir").exists());
}

// Only a directory that is gone is accepted there: one that is not empty any
// more stays, and the answer says so.
#[tokio::test]
async fn a_recursive_delete_reports_a_directory_that_it_cannot_remove() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let new = lab.version.join("dir/new.txt");
    let late = new.clone();
    at_directory(2, move || fs::write(late, "new").unwrap());
    let body = lab.delete("dir").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!([]), "{body}");
    assert_eq!(body["errors"][0]["code"], "DEPLOY_INTERNAL", "{body}");
    assert_eq!(fs::read_to_string(new).unwrap(), "new");
}

// What a delete that stops leaves behind is what comes later in the directory.
#[tokio::test]
async fn a_recursive_delete_follows_the_order_of_the_directory() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let many = lab.version.join("many");
    fs::create_dir(&many).unwrap();
    for n in 0..5 {
        fs::write(many.join(format!("a{n}")), "").unwrap();
    }
    fs::create_dir(many.join("middle")).unwrap();
    for n in 0..5 {
        fs::write(many.join(format!("b{n}")), "").unwrap();
    }
    let list = move || -> Vec<_> {
        let entries = fs::read_dir(&many).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect()
    };
    let before = list();
    at_directory(2, move || {
        let middle = before.iter().position(|name| name == "middle").unwrap();
        assert_eq!(list(), before[middle..]);
    });
    let body = lab.delete("many").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["many"]), "{body}");
}

// [lifetime] The descriptors of a delete do not grow with the depth.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_recursive_delete_keeps_few_descriptors() {
    use crate::version_dir::testing::open_below;
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    fs::create_dir_all(lab.version.join("deep").join("d/".repeat(60))).unwrap();
    let root = lab.version.clone();
    at_directory(50, move || {
        let open = open_below(&root).len();
        assert!((1..=5).contains(&open), "{open} descriptors");
    });
    let body = lab.delete("deep").await;
    assert!(!still_waiting());
    assert_eq!(body["deleted"], json!(["deep"]), "{body}");
}

// [E3] [concurrency]
#[tokio::test]
async fn a_read_whose_directory_becomes_a_link_after_the_check_is_refused() {
    for uri in [
        "files?version=1.0.0&path=dir",
        "files?version=1.0.0&path=dir%2Finner",
        "files/download?version=1.0.0&path=dir",
        "files/download?version=1.0.0&path=dir%2Fa.txt",
    ] {
        let lab = Lab::new();
        at(Point::ReadResolved, lab.swap("dir"));
        let (status, bytes) = lab.send("GET", uri, None).await;
        assert!(!still_waiting());
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(code(&bytes), "FORBIDDEN", "{uri}");
    }
}

// [E3] [concurrency] Between the look at an entry and its open: the file asked
// for, the directory asked for, and one met by the zip.
#[tokio::test]
async fn a_download_never_opens_an_entry_that_became_a_link() {
    for (uri, swapped) in [
        ("files/download?version=1.0.0&path=dir%2Fa.txt", "dir/a.txt"),
        ("files/download?version=1.0.0&path=dir", "dir"),
        (
            "files/download?version=1.0.0&path=dir%2Finner",
            "dir/inner/b.txt",
        ),
        ("files/download?version=1.0.0&path=", "dir"),
    ] {
        let lab = Lab::new();
        if swapped == "dir/inner/b.txt" || uri.ends_with('=') {
            // The first point is the directory asked for, the second one its
            // first entry.
            let swap = lab.swap(swapped);
            at(Point::ReadSeen, move || at(Point::ReadSeen, swap));
            if uri.ends_with('=') {
                for name in ["index.ts", "manifest.yaml", ".edger-revision"] {
                    fs::remove_file(lab.version.join(name)).unwrap();
                }
            }
        } else {
            at(Point::ReadSeen, lab.swap(swapped));
        }
        let (status, bytes) = lab.send("GET", uri, None).await;
        assert!(!still_waiting(), "{uri}");
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(code(&bytes), "FORBIDDEN", "{uri}");
    }
}

/// The version directory itself, swapped once it is open.
fn swap_version(lab: &Lab) -> impl FnOnce() + 'static {
    let (version, outside) = (lab.version.clone(), lab.outside.clone());
    move || {
        fs::rename(&version, version.with_file_name("moved")).unwrap();
        symlink(outside, version).unwrap();
    }
}

// [E2] [concurrency]
#[test]
fn a_marker_is_written_read_and_removed_in_the_directory_that_was_opened() {
    use crate::deploy::{read_enabled_override, remove_enabled_marker, write_enabled_marker};
    let lab = Lab::new();
    let moved = lab.version.with_file_name("moved");
    at(Point::MarkerDirOpened, swap_version(&lab));
    write_enabled_marker(&lab.version, false).unwrap();
    assert!(!still_waiting());
    lab.assert_outside_untouched();
    let text = fs::read_to_string(moved.join(".edger-enabled")).unwrap();
    assert_eq!(text, "enabled=false\n");

    let lab = Lab::new();
    fs::write(lab.version.join(".edger-enabled"), "enabled=true\n").unwrap();
    fs::write(lab.outside.join(".edger-enabled"), "enabled=false\n").unwrap();
    at(Point::MarkerDirOpened, swap_version(&lab));
    assert_eq!(read_enabled_override(&lab.version).unwrap(), Some(true));
    assert!(!still_waiting());

    let lab = Lab::new();
    let moved = lab.version.with_file_name("moved");
    fs::write(lab.version.join(".edger-enabled"), "enabled=true\n").unwrap();
    fs::write(lab.outside.join(".edger-enabled"), "enabled=false\n").unwrap();
    at(Point::MarkerDirOpened, swap_version(&lab));
    remove_enabled_marker(&lab.version).unwrap();
    assert!(!still_waiting());
    assert!(lab.outside.join(".edger-enabled").exists());
    assert!(!moved.join(".edger-enabled").exists());
}

// [E2] [concurrency] The same for the revision after a delete and for the
// release marker, each through the operation that writes it.
#[tokio::test]
async fn the_revision_and_the_release_are_marked_in_the_directory_that_was_opened() {
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let moved = lab.version.with_file_name("moved");
    at(Point::DeleteOpened, swap_version(&lab));
    lab.delete("dir/a.txt").await;
    assert!(!still_waiting());
    lab.assert_outside_untouched();
    let revision = fs::read_to_string(moved.join(".edger-revision")).unwrap();
    assert_ne!(revision, "first\n");

    let lab = Lab::new();
    let moved = lab.version.with_file_name("moved");
    let mut worker = lab.state.index.worker_refs().remove(0);
    worker.config.release_command = Some("true".into());
    // The first open looks for the marker, the second one writes it.
    let swap = swap_version(&lab);
    at(Point::MarkerDirOpened, move || {
        at(Point::MarkerDirOpened, swap)
    });
    let events = crate::observability::OperationalStore::new(Default::default());
    let ran = crate::deploy::run_worker_release_with_events(&worker, &events).await;
    assert!(ran.unwrap());
    assert!(!still_waiting());
    lab.assert_outside_untouched();
    let release = fs::read_to_string(moved.join(".edger-release")).unwrap();
    assert_eq!(release, "released\n");
}

// [E2] [concurrency] A marker that turns into a link while the new one waits
// to be published is replaced, not written through.
#[test]
fn a_marker_that_becomes_a_link_is_replaced() {
    let lab = Lab::new();
    let marker = lab.version.join(".edger-enabled");
    let target = lab.outside.join("dir/a.txt");
    let (link, to) = (marker.clone(), target.clone());
    at(Point::MarkerStaged, move || symlink(to, link).unwrap());
    crate::deploy::write_enabled_marker(&lab.version, true).unwrap();
    assert!(!still_waiting());
    assert!(!is_link(&marker));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=true\n");
    assert_eq!(fs::read_to_string(target).unwrap(), "outside");
}

// [E2] [persist] The process dies between the temporary file and the rename:
// the old marker is whole and the leftover is not read.
#[test]
fn a_crash_before_the_rename_keeps_the_old_marker() {
    let lab = Lab::new();
    crate::deploy::write_enabled_marker(&lab.version, false).unwrap();
    at(Point::MarkerStaged, || panic!("crash"));
    let version = lab.version.clone();
    let crashed =
        std::panic::catch_unwind(|| crate::deploy::write_enabled_marker(&version, true)).is_err();
    assert!(crashed);
    let read = crate::deploy::read_enabled_override(&lab.version).unwrap();
    assert_eq!(read, Some(false));
    crate::deploy::write_enabled_marker(&lab.version, true).unwrap();
    let read = crate::deploy::read_enabled_override(&lab.version).unwrap();
    assert_eq!(read, Some(true));
}

// [E4] A rename that fails leaves no temporary file behind.
#[test]
fn a_marker_that_cannot_be_published_leaves_no_temporary_file() {
    let lab = Lab::new();
    fs::create_dir(lab.version.join(".edger-enabled")).unwrap();
    crate::deploy::write_enabled_marker(&lab.version, true).unwrap_err();
    let left = fs::read_dir(&lab.version)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .count();
    assert_eq!(left, 0);
}

// [E2] [persist] All three markers: the file reaches the disk before its name
// does, and the name before the answer.
#[tokio::test]
async fn every_marker_is_synced_renamed_and_its_directory_synced() {
    const DURABLE: [&str; 3] = ["file synced", "renamed", "directory synced"];
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    take_durable_steps();
    crate::deploy::write_enabled_marker(&lab.version, true).unwrap();
    assert_eq!(take_durable_steps(), DURABLE);
    crate::deploy::remove_enabled_marker(&lab.version).unwrap();
    assert_eq!(take_durable_steps(), ["directory synced"]);
    lab.delete("dir").await;
    assert_eq!(take_durable_steps(), DURABLE);

    let mut worker = lab.state.index.worker_refs().remove(0);
    worker.config.release_command = Some("true".into());
    let events = crate::observability::OperationalStore::new(Default::default());
    let ran = crate::deploy::run_worker_release_with_events(&worker, &events).await;
    assert!(ran.unwrap());
    assert_eq!(take_durable_steps(), DURABLE);
    let marker = fs::read_to_string(lab.version.join(".edger-release")).unwrap();
    assert_eq!(marker, "released\n");
}

// [lifetime] After each operation, refused or not, nothing of the version is
// open any more.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn no_descriptor_outlives_its_operation() {
    use crate::version_dir::testing::open_below;
    let _plane = crate::deploy::TEST_MUTATION_PLANE_LOCK.lock().await;
    let lab = Lab::new();
    let root = lab.version.parent().unwrap().parent().unwrap().to_owned();
    symlink("dir", lab.version.join("alias")).unwrap();
    let probe = root.clone();
    at(Point::DeleteOpened, move || {
        assert!(!open_below(&probe).is_empty(), "the probe sees nothing");
    });
    for path in ["dir/a.txt", "alias/inner", "ghost/x", "alias", "dir"] {
        lab.delete(path).await;
        assert_eq!(open_below(&root), Vec::<PathBuf>::new(), "{path}");
    }
    assert!(!still_waiting());
    for uri in [
        "files?version=1.0.0",
        "files?version=1.0.0&path=index.ts",
        "files/download?version=1.0.0&path=index.ts",
        "files/download?version=1.0.0",
    ] {
        lab.send("GET", uri, None).await;
        assert_eq!(open_below(&root), Vec::<PathBuf>::new(), "{uri}");
    }
    symlink("index.ts", lab.version.join(".edger-enabled")).unwrap();
    crate::deploy::read_enabled_override(&lab.version).unwrap_err();
    crate::deploy::write_enabled_marker(&lab.version, true).unwrap();
    crate::deploy::remove_enabled_marker(&lab.version).unwrap();
    crate::deploy::purge_release_marker(&lab.version).unwrap();
    assert_eq!(open_below(&root), Vec::<PathBuf>::new());
}
