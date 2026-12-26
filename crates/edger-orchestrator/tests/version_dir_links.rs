//! EDG-41: listing, download, delete and the markers of a version directory.
//! The tests of the first part have no link at all: they pass as they are on
//! the code before EDG-41. The second part has the links that are on disk
//! before the operation; the ones swapped in during it are in
//! `src/version_dir_tests.rs`.

#![cfg(unix)]

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, ControlAuth, OrchestratorState, ServerState,
};
use serde_json::{json, Value};
use tower::ServiceExt;

struct StubFactory;

impl edger_worker::IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(edger_isolation::MockIsolate::new())
    }
}

struct Lab {
    tmp: tempfile::TempDir,
    version: PathBuf,
    app: axum::Router,
}

impl Lab {
    /// `prepare` runs before the load, on the directory of `app@1.0.0`.
    fn new(prepare: impl FnOnce(&Path)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let version = tmp.path().join("apps/app@1.0.0");
        fs::create_dir_all(version.join("dir/inner")).unwrap();
        for (name, text) in [
            (
                "manifest.yaml",
                "name: app\nversion: \"1.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
            ),
            ("index.ts", ""),
            (".edger-revision", "first\nstaged=true\n"),
            ("dir/a.txt", "a"),
            ("dir/inner/b.txt", "bb"),
        ] {
            fs::write(version.join(name), text).unwrap();
        }
        prepare(&version);
        let app = build_pipeline(state(&tmp.path().join("apps")));
        Self { tmp, version, app }
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/admin/workers/app/{uri}"))
            .header("authorization", "Bearer test-root")
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    async fn json(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, bytes) = self.send(method, uri, body).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// The code of each path, `deleted` for one that went.
    async fn delete(&self, paths: &[&str]) -> Vec<String> {
        let body = json!({ "paths": paths });
        let (status, body) = self
            .json("POST", "files/delete?version=1.0.0", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let errors = body["errors"].as_array().unwrap();
        paths
            .iter()
            .map(|path| {
                errors
                    .iter()
                    .find(|error| error["path"] == *path)
                    .map_or("deleted", |error| error["code"].as_str().unwrap())
                    .to_owned()
            })
            .collect()
    }

    async fn names(&self, path: &str) -> Vec<String> {
        let (status, body) = self
            .json("GET", &format!("files?version=1.0.0&path={path}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                format!(
                    "{} {} {}",
                    entry["kind"].as_str().unwrap(),
                    entry["name"].as_str().unwrap(),
                    entry["size"]
                )
            })
            .filter(|entry| !entry.starts_with("dir "))
            .collect()
    }
}

fn state(root: &Path) -> OrchestratorState {
    let pool = edger_worker::WorkerPool::with_factory(
        edger_worker::PoolConfig::default(),
        std::sync::Arc::new(StubFactory),
    );
    let server = ServerState::new_unready();
    server.mark_ready(pool.clone());
    OrchestratorState {
        server,
        pool,
        index: load_manifests_from_dirs(&[root.to_path_buf()]).unwrap(),
        auth: ControlAuth::with_static_key("test-root"),
    }
}

fn fifo(path: &Path) {
    let mode = rustix::fs::Mode::from_raw_mode(0o644);
    rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, mode, 0).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn zip_names(bytes: Vec<u8>) -> Vec<String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .unwrap()
                .name()
                .unwrap()
                .into_owned()
        })
        .collect()
}

// Without links: the same answers as before EDG-41.

#[tokio::test]
async fn a_delete_answers_the_same_codes_as_before() {
    let lab = Lab::new(|dir| {
        fifo(&dir.join("pipe"));
        fs::create_dir_all(dir.join("deep/er/still")).unwrap();
        fs::write(dir.join("deep/er/still/x"), "").unwrap();
        fs::write(dir.join("half"), "").unwrap();
    });
    let long = "n".repeat(300);
    let long_parent = format!("{long}/x");
    let long_path = "p/".repeat(3000) + "x";
    let cases = [
        ("..", "FORBIDDEN"),
        ("dir/../index.ts", "FORBIDDEN"),
        ("/", "VALIDATION_ERROR"),
        (".", "VALIDATION_ERROR"),
        ("./.", "VALIDATION_ERROR"),
        (".edger-revision", "FORBIDDEN"),
        (".edger-enabled", "FORBIDDEN"),
        ("./.EDGER-RELEASE", "FORBIDDEN"),
        ("ghost", "NOT_FOUND"),
        ("ghost/x", "NOT_FOUND"),
        ("half/x", "DEPLOY_INTERNAL"),
        ("half/x/y", "NOT_FOUND"),
        ("half/.", "DEPLOY_INTERNAL"),
        ("nul\0", "DEPLOY_INTERNAL"),
        ("nul\0/x", "NOT_FOUND"),
        (long.as_str(), "DEPLOY_INTERNAL"),
        (long_parent.as_str(), "NOT_FOUND"),
        (long_path.as_str(), "NOT_FOUND"),
        ("dir//inner/./b.txt", "deleted"),
        ("dir/inner", "deleted"),
        ("pipe", "deleted"),
        ("deep", "deleted"),
        ("/half/", "deleted"),
    ];
    let paths: Vec<_> = cases.iter().map(|(path, _)| *path).collect();
    let expected: Vec<_> = cases.iter().map(|(_, code)| *code).collect();
    assert_eq!(lab.delete(&paths).await, expected);
    let mut left: Vec<_> = fs::read_dir(&lab.version)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [".edger-revision", "dir", "index.ts", "manifest.yaml"]
    );
    assert!(lab.version.join("dir/a.txt").exists());
}

#[tokio::test]
async fn a_listing_and_a_download_answer_the_same_as_before() {
    let lab = Lab::new(|dir| {
        fifo(&dir.join("dir/pipe"));
        fs::write(
            dir.join("dir")
                .join(std::ffi::OsStr::from_bytes(b"bad\xff")),
            "bad",
        )
        .unwrap();
        fs::create_dir(dir.join("dir/empty")).unwrap();
    });
    assert_eq!(
        lab.names("dir").await,
        ["file a.txt 1", "file bad\u{fffd} 3", "file pipe 0"]
    );
    assert_eq!(lab.names("dir%2F..%2Fdir%2Finner").await, ["file b.txt 2"]);
    let get = |uri: &'static str| lab.send("GET", uri, None);
    for (uri, status, code) in [
        ("files?version=1.0.0&path=index.ts", 400, "BAD_REQUEST"),
        ("files?version=1.0.0&path=dir%2Fpipe", 400, "BAD_REQUEST"),
        ("files?version=1.0.0&path=ghost", 404, "NOT_FOUND"),
        ("files?version=1.0.0&path=..", 403, "FORBIDDEN"),
        ("files?version=1.0.0&path=a%00b", 404, "NOT_FOUND"),
        ("files/download?version=1.0.0&path=ghost", 404, "NOT_FOUND"),
        ("files/download?version=1.0.0&path=..", 403, "FORBIDDEN"),
        (
            "files/download?version=1.0.0&path=index.ts%2Fx",
            404,
            "NOT_FOUND",
        ),
        (
            "files/download?version=1.0.0&path=dir%2Fpipe",
            400,
            "BAD_REQUEST",
        ),
    ] {
        let (answered, bytes) = get(uri).await;
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answered.as_u16(), status, "{uri} {body}");
        assert_eq!(body["code"], code, "{uri}");
    }
    let (_, bytes) = get("files/download?version=1.0.0&path=dir%2Finner%2Fb.txt").await;
    assert_eq!(bytes, b"bb");
    let (_, bytes) = get("files/download?version=1.0.0&path=dir").await;
    assert_eq!(
        zip_names(bytes),
        ["a.txt", "bad\u{fffd}", "empty/", "inner/", "inner/b.txt"]
    );
}

// Round trip: a marker of an older version is read, and the ones written now
// have its text and mode and are read by the next boot.
#[tokio::test]
async fn markers_keep_their_text_their_mode_and_their_reading() {
    let lab = Lab::new(|dir| {
        fs::write(dir.join(".edger-enabled"), "enabled=false\n").unwrap();
    });
    let plain = lab.tmp.path().join("plain");
    fs::write(&plain, "").unwrap();
    let reload = || {
        let index = load_manifests_from_dirs(&[lab.tmp.path().join("apps")]).unwrap();
        let worker = index.admin_workers().remove(0);
        (worker.status.clone(), json!(worker)["staged"].clone())
    };
    let before = reload();
    assert_eq!(before.0, "disabled");
    let (answer, body) = lab.json("POST", "enable?version=1.0.0", None).await;
    assert_eq!(answer, StatusCode::OK, "{body}");
    assert_eq!(lab.delete(&["dir"]).await, ["deleted"]);
    let enabled = lab.version.join(".edger-enabled");
    let revision = lab.version.join(".edger-revision");
    assert_eq!(fs::read_to_string(&enabled).unwrap(), "enabled=true\n");
    let text = fs::read_to_string(&revision).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next().unwrap().len(), 36, "{text}");
    assert_eq!(lines.next(), Some("staged=true"));
    assert_eq!(mode(&enabled), mode(&plain));
    assert_eq!(mode(&revision), mode(&plain));
    let after = reload();
    assert_ne!(after.0, "disabled");
    assert_eq!(after.1, before.1);
    let leftovers = fs::read_dir(&lab.version)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
}

// [E4] A directory that only lets through (no read permission) is not in the
// way, as with a path. Root ignores the permission, and passes too.
#[tokio::test]
async fn a_directory_without_read_permission_is_gone_through() {
    let lab = Lab::new(|_| {});
    let dir = lab.version.join("dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o311)).unwrap();
    let uri = "files/download?version=1.0.0&path=dir%2Finner%2Fb.txt";
    let (status, bytes) = lab.send("GET", uri, None).await;
    let deleted = lab.delete(&["dir/inner/b.txt", "dir/a.txt"]).await;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!((status.as_u16(), bytes.as_slice()), (200, &b"bb"[..]));
    assert_eq!(deleted, ["deleted", "deleted"]);
}

// [E4] A package with a directory named as a marker installs without it.
#[tokio::test]
async fn an_install_drops_a_directory_named_as_a_marker() {
    let lab = Lab::new(|_| {});
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in [
        (
            "manifest.yaml",
            "name: app\nversion: \"2.0.0\"\nentrypoint: index.ts\nkind: fetch\n",
        ),
        ("index.ts", ""),
        (".edger-enabled/a/b.txt", "x"),
        (".edger-release/c.txt", "x"),
    ] {
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file(name, options).unwrap();
        std::io::Write::write_all(&mut writer, text.as_bytes()).unwrap();
    }
    let request = Request::builder()
        .method("POST")
        .uri("/api/admin/workers/install")
        .header("authorization", "Bearer test-root")
        .body(Body::from(writer.finish().unwrap().into_inner()))
        .unwrap();
    let response = lab.app.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    let installed = lab.version.with_file_name("app");
    assert!(installed.join("index.ts").exists());
    assert!(!installed.join(".edger-release").exists());
    assert!(!installed.join(".edger-enabled").is_dir());
}

// With links.

#[tokio::test]
async fn a_delete_refuses_a_path_through_a_link_and_removes_a_link_as_a_link() {
    let lab = Lab::new(|dir| {
        symlink("dir", dir.join("alias")).unwrap();
        symlink("loop", dir.join("loop")).unwrap();
    });
    let outside = lab.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a.txt"), "outside").unwrap();
    symlink(&outside, lab.version.join("out")).unwrap();
    symlink(&outside, lab.version.join("dir/inner/out")).unwrap();
    let codes = lab
        .delete(&[
            "alias/a.txt",
            "alias/inner/b.txt",
            "out/a.txt",
            "loop/x",
            "dir/a.txt",
            "dir",
            "alias",
            "out",
            "loop",
        ])
        .await;
    assert_eq!(codes[..3], ["FORBIDDEN"; 3]);
    assert_eq!(codes[3], "NOT_FOUND");
    assert_eq!(codes[4..], ["deleted"; 5]);
    assert_eq!(
        fs::read_to_string(outside.join("a.txt")).unwrap(),
        "outside"
    );
}

#[tokio::test]
async fn a_link_that_ends_inside_is_read_and_one_that_leaves_is_refused() {
    let lab = Lab::new(|dir| {
        symlink("dir/inner", dir.join("alias")).unwrap();
        symlink(dir.join("dir/a.txt"), dir.join("absolute")).unwrap();
        symlink("../../app@1.0.0/dir", dir.join("dir/round")).unwrap();
    });
    let outside = lab.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a.txt"), "outside").unwrap();
    symlink(&outside, lab.version.join("out")).unwrap();
    symlink(outside.join("a.txt"), lab.version.join("dir/inner/leak")).unwrap();

    assert_eq!(lab.names("alias").await[0], "file b.txt 2");
    assert_eq!(lab.names("dir%2Fround%2Fround").await[0], "file a.txt 1");
    for (path, text) in [("absolute", "a"), ("alias%2Fb.txt", "bb")] {
        let uri = format!("files/download?version=1.0.0&path={path}");
        let (status, bytes) = lab.send("GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(bytes, text.as_bytes(), "{path}");
    }
    for route in ["files", "files/download"] {
        for path in ["out", "out%2Fa.txt", "alias%2Fleak"] {
            let uri = format!("{route}?version=1.0.0&path={path}");
            let (status, body) = lab.json("GET", &uri, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["code"], "FORBIDDEN", "{uri}");
        }
    }
    // The zip leaves every link out, and goes on after it.
    let (_, bytes) = lab
        .send("GET", "files/download?version=1.0.0&path=dir", None)
        .await;
    assert_eq!(zip_names(bytes), ["a.txt", "inner/", "inner/b.txt"]);
}

// A marker that is a link, inside or outside, or a FIFO is one that cannot be
// read: the load refuses the version, as it does for a directory there.
#[tokio::test]
async fn a_marker_that_is_a_link_or_a_fifo_cannot_be_read() {
    type Plant = fn(&Path);
    let plants: [(&str, Plant); 3] = [
        ("directory", |path| fs::create_dir(path).unwrap()),
        ("fifo", fifo),
        ("link", |path| symlink("target", path).unwrap()),
    ];
    for marker in [".edger-enabled", ".edger-revision"] {
        for (kind, plant) in plants {
            let lab = Lab::new(|_| {});
            let path = lab.version.join(marker);
            let _ = fs::remove_file(&path);
            fs::write(lab.version.join("target"), "enabled=false\n").unwrap();
            plant(&path);
            let error = load_manifests_from_dirs(&[lab.tmp.path().join("apps")]).unwrap_err();
            assert_eq!(error.code, "DEPLOY_IO", "{marker} {kind}");
        }
    }
}

// A toggle on a marker that links outside: neither read nor written through.
#[tokio::test]
async fn a_toggle_does_not_follow_a_marker_that_links_outside() {
    let lab = Lab::new(|_| {});
    let outside = lab.tmp.path().join("outside");
    fs::write(&outside, "enabled=false\n").unwrap();
    let marker = lab.version.join(".edger-enabled");
    symlink(&outside, &marker).unwrap();
    let (status, body) = lab.json("POST", "disable?version=1.0.0", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "DEPLOY_IO", "{body}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "enabled=false\n");
    // Control: with the link gone the toggle is written again.
    fs::remove_file(&marker).unwrap();
    let (status, _) = lab.json("POST", "disable?version=1.0.0", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "enabled=false\n");
}

// A link does not say that the release already ran, and the marker written
// after it takes the place of the link.
#[tokio::test]
async fn a_release_marker_that_is_a_link_is_not_a_release() {
    let lab = Lab::new(|_| {});
    // Loaded before the link is there: a load refuses it (EDG-106).
    let index = load_manifests_from_dirs(&[lab.tmp.path().join("apps")]).unwrap();
    let outside = lab.tmp.path().join("outside");
    fs::write(&outside, "keep").unwrap();
    let marker = lab.version.join(".edger-release");
    symlink(&outside, &marker).unwrap();
    let mut worker = index.worker_refs().remove(0);
    worker.config.release_command = Some("echo ran >> count".into());
    let events = edger_orchestrator::observability::OperationalStore::new(Default::default());
    for ran in [true, false] {
        let result =
            edger_orchestrator::deploy::run_worker_release_with_events(&worker, &events).await;
        assert_eq!(result.unwrap(), ran);
    }
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    assert!(!fs::symlink_metadata(&marker).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&marker).unwrap(), "released\n");
    let count = fs::read_to_string(lab.version.join("count")).unwrap();
    assert_eq!(count, "ran\n");
}
