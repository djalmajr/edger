//! EDG-98: when the default version of an app changes, only the new default
//! and the version that was the default right before stay enabled. Everything
//! goes through the real admin routes (promote and install); the choice of
//! the set is also enumerated on the pure function.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use edger_isolation::MockIsolate;
use edger_orchestrator::observability::{OperationalEvent, OperationalEventQuery};
use edger_orchestrator::{
    build_pipeline, load_manifests_from_dirs, load_manifests_from_roots, parse_routing_policy,
    persist_routing_policy, prewarm_min_process_workers, versions_to_retire, ControlAuth,
    ManifestIndex, OrchestratorState, RetentionCandidate, ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::ServiceExt;

const ROOT_KEY: &str = "test-root";

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        Box::new(MockIsolate::new())
    }
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!(
        "name: \"{name}\"\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\nttl: 30s\nminProcesses: 1\nmaxProcesses: 1\n{extra}"
    )
}

/// The version dir of an app, in the layout the loader scans.
fn dir_of(root: &Path, name: &str, version: &str) -> std::path::PathBuf {
    root.join(format!(
        "{}@{version}",
        name.trim_start_matches('@').replace('/', "-")
    ))
}

fn write_version(root: &Path, name: &str, version: &str, extra: &str) {
    let dir = dir_of(root, name, version);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.yaml"), manifest(name, version, extra)).unwrap();
    fs::write(
        dir.join("index.ts"),
        "Deno.serve(() => new Response('ok'));",
    )
    .unwrap();
}

fn state_with(
    index: ManifestIndex,
    auto_disable: Option<bool>,
) -> (OrchestratorState, axum::Router) {
    let server = ServerState::new_unready();
    if let Some(enabled) = auto_disable {
        server.set_auto_disable_old_versions(enabled);
    }
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
    server.mark_ready(pool.clone());
    let state = OrchestratorState {
        server,
        pool,
        index,
        auth: ControlAuth::with_static_key(ROOT_KEY),
    };
    (state.clone(), build_pipeline(state))
}

fn load(root: &Path) -> ManifestIndex {
    load_manifests_from_dirs(&[root.to_path_buf()]).unwrap()
}

fn app_with(root: &Path, name: &str, versions: &[&str]) -> (OrchestratorState, axum::Router) {
    for version in versions {
        write_version(root, name, version, "");
    }
    state_with(load(root), None)
}

async fn send(
    app: &axum::Router,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {ROOT_KEY}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn promote(app: &axum::Router, name: &str, version: &str) -> Value {
    let name = name.replace('@', "%40").replace('/', "%2F");
    let (status, json) = send(
        app,
        &format!("/api/admin/workers/{name}/promote?version={version}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    json
}

fn package(name: &str, version: &str, extra: &str) -> Vec<u8> {
    use std::io::Write;
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    let options = zip::write::SimpleFileOptions::default();
    writer.start_file("manifest.yaml", options).unwrap();
    writer
        .write_all(manifest(name, version, extra).as_bytes())
        .unwrap();
    writer.start_file("index.ts", options).unwrap();
    writer
        .write_all(b"Deno.serve(() => new Response('ok'));")
        .unwrap();
    writer.finish().unwrap();
    cursor.into_inner()
}

async fn install(app: &axum::Router, name: &str, version: &str, query: &str) -> Value {
    let (status, json) = send(
        app,
        &format!("/api/admin/workers/install{query}"),
        &[],
        package(name, version, ""),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    json
}

fn enabled(index: &ManifestIndex, name: &str) -> BTreeSet<String> {
    index
        .worker_refs()
        .into_iter()
        .filter(|worker| worker.name == name && worker.config.enabled)
        .map(|worker| worker.version)
        .collect()
}

fn set(versions: &[&str]) -> BTreeSet<String> {
    versions.iter().map(|version| version.to_string()).collect()
}

fn marker(root: &Path, name: &str, version: &str) -> Option<String> {
    fs::read_to_string(dir_of(root, name, version).join(".edger-enabled")).ok()
}

fn retired_events(state: &OrchestratorState) -> Vec<OperationalEvent> {
    let mut events = state
        .server
        .operational_events()
        .query(OperationalEventQuery {
            kind: Some("worker.version_retired".into()),
            limit: Some(100),
            ..Default::default()
        })
        .events;
    events.sort_by_key(|event| event.id);
    events
}

async fn prewarm(state: &OrchestratorState, name: &str, version: &str) {
    let worker = state.index.resolve_worker(name, Some(version)).unwrap();
    state.pool.prewarm_worker(&worker).await.unwrap();
}

/// The versions of `name` with a live process in the pool.
fn live(state: &OrchestratorState, name: &str) -> BTreeSet<String> {
    state
        .pool
        .worker_stats()
        .into_iter()
        .filter(|stat| stat.name == name)
        .map(|stat| stat.version)
        .collect()
}

async fn wait_live(state: &OrchestratorState, name: &str, expected: &[&str]) {
    let expected = set(expected);
    for _ in 0..500 {
        if live(state, name) == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(live(state, name), expected);
}

// Every bucket of up to 4 versions, each one on or off and with no protection,
// with exactly one of them or with all, for every (current, previous) pair.
#[test]
fn the_retired_set_keeps_the_two_defaults_and_the_protected_versions() {
    const VERSIONS: [&str; 4] = ["1.9.0", "1.10.0", "2.0.0-rc.1", "2.0.0"];
    const ALL: usize = 5;
    const STATES: usize = 2 * (ALL + 1);
    let mut cases = 0u32;
    for count in 1..=VERSIONS.len() {
        for combination in 0..STATES.pow(count as u32) {
            // Reversed: the output order must not come from the input order.
            let candidates: Vec<RetentionCandidate<'_>> = (0..count)
                .rev()
                .map(|slot| {
                    let state = combination / STATES.pow(slot as u32) % STATES;
                    let protection = state / 2;
                    RetentionCandidate {
                        version: VERSIONS[slot],
                        enabled: state % 2 == 1,
                        staged: protection == 1 || protection == ALL,
                        weighted: protection == 2 || protection == ALL,
                        internal: protection == 3 || protection == ALL,
                        bundled: protection == 4 || protection == ALL,
                    }
                })
                .collect();
            for current in &VERSIONS[..count] {
                for previous in &VERSIONS[..count] {
                    cases += 1;
                    let retired = versions_to_retire(&candidates, current, previous);
                    let context = || format!("{candidates:?} {current} {previous} -> {retired:?}");
                    for candidate in &candidates {
                        let leaves = retired.iter().any(|version| version == candidate.version);
                        if candidate.version == *current || candidate.version == *previous {
                            assert!(!leaves, "a default left: {}", context());
                        } else if candidate.staged
                            || candidate.weighted
                            || candidate.internal
                            || candidate.bundled
                        {
                            assert!(!leaves, "a protected version left: {}", context());
                        } else {
                            assert_eq!(leaves, candidate.enabled, "{}", context());
                        }
                    }
                    // VERSIONS is written in semver order.
                    let positions: Vec<usize> = retired
                        .iter()
                        .map(|version| VERSIONS.iter().position(|v| v == version).unwrap())
                        .collect();
                    assert!(
                        positions.windows(2).all(|pair| pair[0] < pair[1]),
                        "{}",
                        context()
                    );
                }
            }
        }
    }
    assert_eq!(cases, 12 + 4 * 144 + 9 * 1728 + 16 * 20736);
}

// [E1] [E7] [E8] [identity]
#[tokio::test]
async fn promote_keeps_the_new_and_the_previous_default_and_releases_the_rest() {
    let root = tempfile::tempdir().unwrap();
    for other in ["hello-2", "@acme/hello"] {
        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            write_version(root.path(), other, version, "");
        }
    }
    let (state, app) = app_with(root.path(), "hello", &["1.9.0", "1.10.0", "2.0.0", "3.0.0"]);
    for version in ["1.9.0", "1.10.0", "2.0.0", "3.0.0"] {
        prewarm(&state, "hello", version).await;
    }
    prewarm(&state, "hello-2", "1.0.0").await;

    // 3.0.0 is the default by semver; the promote moves it to 2.0.0.
    let json = promote(&app, "hello", "2.0.0").await;
    assert_eq!(json["retired"], json!(["1.9.0", "1.10.0"]));
    assert!(json.get("retireError").is_none(), "{json}");
    assert_eq!(enabled(&state.index, "hello"), set(&["2.0.0", "3.0.0"]));
    for version in ["1.9.0", "1.10.0"] {
        assert_eq!(
            marker(root.path(), "hello", version).as_deref(),
            Some("enabled=false\n")
        );
        assert!(dir_of(root.path(), "hello", version)
            .join("index.ts")
            .exists());
    }
    wait_live(&state, "hello", &["2.0.0", "3.0.0"]).await;

    let events = retired_events(&state);
    let seen: Vec<_> = events
        .iter()
        .map(|event| {
            (
                event.worker.as_deref().unwrap(),
                event.version.as_deref().unwrap(),
                serde_json::to_value(event.level).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("hello", "1.9.0", json!("info")),
            ("hello", "1.10.0", json!("info"))
        ]
    );

    // Other apps, similar names included, are not touched.
    for other in ["hello-2", "@acme/hello"] {
        assert_eq!(
            enabled(&state.index, other),
            set(&["1.0.0", "2.0.0", "3.0.0"])
        );
        for version in ["1.0.0", "2.0.0", "3.0.0"] {
            assert_eq!(marker(root.path(), other, version), None);
        }
    }
    assert_eq!(live(&state, "hello-2"), set(&["1.0.0"]));

    // A scoped app follows the same rule, with its namespace in the event.
    let json = promote(&app, "@acme/hello", "2.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0"]));
    let event = retired_events(&state).pop().unwrap();
    assert_eq!(event.worker.as_deref(), Some("@acme/hello"));
    assert_eq!(event.namespace.as_deref(), Some("@acme"));
}

// [E2] The previous version is the previous default, not the semver neighbor.
#[tokio::test]
async fn going_back_keeps_the_version_that_was_the_default() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(
        root.path(),
        "hello",
        &["1.0.0", "2.0.0", "3.0.0", "4.0.0", "5.0.0"],
    );
    let json = promote(&app, "hello", "4.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0", "2.0.0", "3.0.0"]));
    assert_eq!(enabled(&state.index, "hello"), set(&["4.0.0", "5.0.0"]));
}

// [E3] A repeated promote does not change the default.
#[tokio::test]
async fn promoting_the_current_default_again_disables_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0"]);
    // First promote names the version that already answered.
    for _ in 0..2 {
        let json = promote(&app, "hello", "3.0.0").await;
        assert_eq!(json["retired"], json!([]));
        assert!(json.get("retireError").is_none(), "{json}");
    }
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "2.0.0", "3.0.0"])
    );
    assert!(retired_events(&state).is_empty());
}

// [E3] No default before (every other version is off or staged).
#[tokio::test]
async fn an_app_without_a_previous_default_disables_nothing() {
    let root = tempfile::tempdir().unwrap();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        write_version(root.path(), "hello", version, "");
        fs::write(
            dir_of(root.path(), "hello", version).join(".edger-revision"),
            "rev\nstaged=true\n",
        )
        .unwrap();
    }
    let (state, app) = state_with(load(root.path()), None);
    assert_eq!(state.index.resolve_default_version("hello"), None);
    let json = promote(&app, "hello", "2.0.0").await;
    assert_eq!(json["retired"], json!([]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "2.0.0", "3.0.0"])
    );
}

// [boundary] one version, two versions, and three with the other one off.
#[tokio::test]
async fn small_apps_have_nothing_to_disable() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "one", &["1.0.0"]);
    assert_eq!(promote(&app, "one", "1.0.0").await["retired"], json!([]));
    assert_eq!(enabled(&state.index, "one"), set(&["1.0.0"]));

    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "two", &["1.0.0", "2.0.0"]);
    assert_eq!(promote(&app, "two", "1.0.0").await["retired"], json!([]));
    assert_eq!(enabled(&state.index, "two"), set(&["1.0.0", "2.0.0"]));

    let root = tempfile::tempdir().unwrap();
    write_version(root.path(), "three", "0.9.0", "enabled: false\n");
    let (state, app) = app_with(root.path(), "three", &["1.0.0", "2.0.0"]);
    assert_eq!(promote(&app, "three", "1.0.0").await["retired"], json!([]));
    assert_eq!(enabled(&state.index, "three"), set(&["1.0.0", "2.0.0"]));
    assert_eq!(marker(root.path(), "three", "0.9.0"), None);
    assert!(retired_events(&state).is_empty());
}

// [E1] [E3] The install that becomes the default retires; the ones that do
// not (older version, staged) do not. The promote of the staged one does.
#[tokio::test]
async fn install_retires_only_when_it_becomes_the_default() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0"]);
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        prewarm(&state, "hello", version).await;
    }

    for (version, query) in [("0.5.0", ""), ("4.0.0", "?staged=true")] {
        let json = install(&app, "hello", version, query).await;
        assert_eq!(json["retired"], json!([]), "{version}");
        assert!(json.get("retireError").is_none(), "{json}");
    }
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["0.5.0", "1.0.0", "2.0.0", "3.0.0", "4.0.0"])
    );

    let json = install(&app, "hello", "3.1.0", "").await;
    assert_eq!(json["defaultVersion"], "3.1.0");
    assert_eq!(json["retired"], json!(["0.5.0", "1.0.0", "2.0.0"]));
    // [E4] the staged 4.0.0 stays.
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["3.0.0", "3.1.0", "4.0.0"])
    );
    wait_live(&state, "hello", &["3.0.0", "3.1.0", "4.0.0"]).await;

    let json = promote(&app, "hello", "4.0.0").await;
    assert_eq!(json["retired"], json!(["3.0.0"]));
    assert_eq!(enabled(&state.index, "hello"), set(&["3.1.0", "4.0.0"]));
}

// [E2] [E3] An internal draft with the highest semver is not the default: its
// install and force reinstall disable nothing, the previous default is the
// public version that was answering, and the draft itself stays enabled.
#[tokio::test]
async fn internal_drafts_neither_move_the_default_nor_are_disabled() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0"]);
    let uri = "/api/admin/workers/install";
    let zip = package("hello", "9.0.0", "visibility: internal\n");
    let (status, draft) = send(&app, uri, &[], zip.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["defaultVersion"], "3.0.0");
    assert_eq!(draft["retired"], json!([]));
    let (status, again) = send(
        &app,
        &format!("{uri}?force=true"),
        &[(
            "x-edger-expected-revision",
            draft["revision"].as_str().unwrap(),
        )],
        zip,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["retired"], json!([]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "2.0.0", "3.0.0", "9.0.0"])
    );

    let json = promote(&app, "hello", "2.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0"]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["2.0.0", "3.0.0", "9.0.0"])
    );
}

// [E4] staged
#[tokio::test]
async fn a_staged_version_is_never_disabled() {
    let root = tempfile::tempdir().unwrap();
    write_version(root.path(), "hello", "4.0.0", "");
    fs::write(
        dir_of(root.path(), "hello", "4.0.0").join(".edger-revision"),
        "rev\nstaged=true\n",
    )
    .unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0"]);
    let json = promote(&app, "hello", "2.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0"]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["2.0.0", "3.0.0", "4.0.0"])
    );
}

// [E4] weight in the routing policy
#[tokio::test]
async fn a_version_with_weight_in_the_routing_policy_is_never_disabled() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0", "4.0.0"]);
    let policy = parse_routing_policy(
        json!({
            "name": "hello",
            "tenantAccess": {"mode": "public"},
            "traffic": {"versions": [
                {"version": "4.0.0", "weight": 90},
                {"version": "1.0.0", "weight": 10},
            ]},
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    persist_routing_policy(&state.index, &policy).unwrap();
    let json = promote(&app, "hello", "3.0.0").await;
    assert_eq!(json["retired"], json!(["2.0.0"]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "3.0.0", "4.0.0"])
    );
}

// [E4] cPanel: its own mutual disable already ran; the retention adds no
// marker, no event and no name to the response.
#[tokio::test]
async fn the_cpanel_is_left_to_its_own_rule() {
    let root = tempfile::tempdir().unwrap();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        write_version(root.path(), "cpanel", version, "");
    }
    fs::write(
        dir_of(root.path(), "cpanel", "1.0.0").join(".edger-enabled"),
        "enabled=false\n",
    )
    .unwrap();
    let index = load_manifests_from_roots(&[], Some(&root.path().to_path_buf()), &[]).unwrap();
    let (state, app) = state_with(index, None);
    let json = promote(&app, "cpanel", "1.0.0").await;
    assert_eq!(json["retired"], json!([]));
    assert!(json.get("retireError").is_none(), "{json}");
    assert_eq!(enabled(&state.index, "cpanel"), set(&["1.0.0"]));
    assert_eq!(
        marker(root.path(), "cpanel", "1.0.0").as_deref(),
        Some("enabled=false\n"),
        "the promote of the cPanel writes no marker"
    );
    for version in ["2.0.0", "3.0.0"] {
        assert_eq!(marker(root.path(), "cpanel", version), None);
    }
    assert!(retired_events(&state).is_empty());
}

/// The core app of the image: `1.0.0` bundled, later versions in the overlay.
fn bundled_webide(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let (bundled, overlay) = (root.join("bundled"), root.join("overlay"));
    write_version(&bundled, "webide", "1.0.0", "");
    fs::create_dir_all(&overlay).unwrap();
    (bundled, overlay)
}

// The bundled version is read-only in the image: it stays enabled and gets no
// marker, and the versions of the overlay follow the rule around it, whether
// it is neither default, the default, or the previous one.
#[cfg(unix)]
#[tokio::test]
async fn a_read_only_bundled_version_is_kept_and_does_not_fail_the_retention() {
    use std::os::unix::fs::PermissionsExt;
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let root = tempfile::tempdir().unwrap();
    let (bundled, overlay) = bundled_webide(root.path());
    let shipped = dir_of(&bundled, "webide", "1.0.0");
    let _restore = Restore(shipped.clone());
    fs::set_permissions(&shipped, fs::Permissions::from_mode(0o555)).unwrap();
    let load =
        || load_manifests_from_roots(std::slice::from_ref(&bundled), Some(&overlay), &[]).unwrap();
    let (state, app) = state_with(load(), None);

    let installs: [(&str, Value, &[&str]); 3] = [
        ("2.0.0", json!([]), &["1.0.0", "2.0.0"]),
        ("3.0.0", json!([]), &["1.0.0", "2.0.0", "3.0.0"]),
        ("4.0.0", json!(["2.0.0"]), &["1.0.0", "3.0.0", "4.0.0"]),
    ];
    for (version, retired, expected) in installs {
        let json = install(&app, "webide", version, "").await;
        assert_eq!(json["retired"], retired, "{version}");
        assert!(json.get("retireError").is_none(), "{json}");
        assert_eq!(enabled(&state.index, "webide"), set(expected));
    }
    // The bundled version as the default, then as the previous default.
    let promotes: [(&str, Value, &[&str]); 2] = [
        ("1.0.0", json!(["3.0.0"]), &["1.0.0", "4.0.0"]),
        ("3.0.0", json!(["4.0.0"]), &["1.0.0", "3.0.0"]),
    ];
    for (version, retired, expected) in promotes {
        let json = promote(&app, "webide", version).await;
        assert_eq!(json["retired"], retired, "{version}");
        assert!(json.get("retireError").is_none(), "{json}");
        assert_eq!(enabled(&state.index, "webide"), set(expected));
    }
    assert_eq!(marker(&bundled, "webide", "1.0.0"), None);
    assert_eq!(enabled(&load(), "webide"), set(&["1.0.0", "3.0.0"]));
}

// The retention writes nothing in a bundled version, not even the correction
// of a marker that contradicts the promoted state.
#[tokio::test]
async fn the_marker_of_a_bundled_version_is_never_rewritten() {
    let root = tempfile::tempdir().unwrap();
    let (bundled, overlay) = bundled_webide(root.path());
    fs::write(
        dir_of(&bundled, "webide", "1.0.0").join(".edger-enabled"),
        "enabled=false\n",
    )
    .unwrap();
    for version in ["2.0.0", "3.0.0"] {
        write_version(&overlay, "webide", version, "");
    }
    let index =
        load_manifests_from_roots(std::slice::from_ref(&bundled), Some(&overlay), &[]).unwrap();
    let (state, app) = state_with(index, None);
    let json = promote(&app, "webide", "1.0.0").await;
    assert_eq!(json["retired"], json!(["2.0.0"]));
    assert_eq!(enabled(&state.index, "webide"), set(&["1.0.0", "3.0.0"]));
    assert_eq!(
        marker(&bundled, "webide", "1.0.0").as_deref(),
        Some("enabled=false\n")
    );
}

// [E6] A marker that cannot be written: everything goes back, the promote
// stands, and the failure is visible.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_retention_rolls_back_and_keeps_the_promote() {
    use std::os::unix::fs::PermissionsExt;
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0", "4.0.0"]);
    for version in ["1.0.0", "2.0.0"] {
        prewarm(&state, "hello", version).await;
    }
    // 1.0.0 is written first, 2.0.0 fails.
    let blocked = dir_of(root.path(), "hello", "2.0.0");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o555)).unwrap();
    let restore = Restore(blocked.clone());
    if fs::write(blocked.join(".probe"), b"x").is_ok() {
        eprintln!("skipping: running with write-through permissions (root)");
        return;
    }
    let json = promote(&app, "hello", "3.0.0").await;
    drop(restore);
    assert_eq!(json["status"], "promoted");
    assert_eq!(json["retired"], json!([]));
    assert_eq!(json["retireError"], "DEPLOY_IO");
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "2.0.0", "3.0.0", "4.0.0"])
    );
    for version in ["1.0.0", "2.0.0"] {
        assert_eq!(marker(root.path(), "hello", version), None, "{version}");
    }
    let events = retired_events(&state);
    assert_eq!(events.len(), 1);
    assert_eq!(serde_json::to_value(events[0].level).unwrap(), "warn");
    assert_eq!(events[0].outcome.as_deref(), Some("failed"));
    assert_eq!(events[0].worker.as_deref(), Some("hello"));
    assert_eq!(events[0].code.as_deref(), Some("DEPLOY_IO"));
    // The promote warms 3.0.0 in the background, and no old version is recycled.
    let kept = ["1.0.0", "2.0.0", "3.0.0"];
    wait_live(&state, "hello", &kept).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(live(&state, "hello"), set(&kept));
    // The promote survives a restart, with the same enabled set.
    let reloaded = load(root.path());
    assert_eq!(
        reloaded.resolve_default_version("hello").as_deref(),
        Some("3.0.0")
    );
    assert_eq!(enabled(&reloaded, "hello"), enabled(&state.index, "hello"));

    // The next default change converges.
    let json = promote(&app, "hello", "4.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0", "2.0.0"]));
}

// [E7] [lifetime] The response does not wait for the drain, and the drain
// holds no mutation slot. 1.0.0 is busy, so the drain stops there while the
// process of 2.0.0 is still alive: an enable of 2.0.0 lands in that window,
// finds its floor complete, and must get it back after the late drain.
#[tokio::test]
async fn the_drain_runs_in_the_background_without_a_mutation_slot() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0", "4.0.0"]);
    let mut instances = Vec::new();
    for version in ["1.0.0", "2.0.0"] {
        prewarm(&state, "hello", version).await;
        let worker = state.index.resolve_worker("hello", Some(version)).unwrap();
        let group = state.pool.worker_group(&worker).unwrap();
        instances.push(group.instances_snapshot()[0].clone());
    }
    let dispatch = instances[0].dispatch_lock().lock_owned().await;

    let json = tokio::time::timeout(Duration::from_secs(5), promote(&app, "hello", "3.0.0"))
        .await
        .expect("the response must not wait for the drain");
    assert_eq!(json["retired"], json!(["1.0.0", "2.0.0"]));
    tokio::time::sleep(Duration::from_millis(50)).await;
    for instance in &instances {
        assert_ne!(instance.state(), edger_worker::WorkerState::Terminated);
    }

    // The slots are free while the drain is stuck: a toggle of the app works.
    let (status, json) = tokio::time::timeout(
        Duration::from_secs(5),
        send(
            &app,
            "/api/admin/workers/hello/enable?version=2.0.0",
            &[],
            Vec::new(),
        ),
    )
    .await
    .expect("the drain must not hold a slot");
    assert_eq!(status, StatusCode::OK, "{json}");
    tokio::time::sleep(Duration::from_millis(50)).await;

    drop(dispatch);
    for _ in 0..500 {
        let back = state
            .pool
            .worker_stats()
            .into_iter()
            .any(|stat| stat.version == "2.0.0" && stat.worker_id != instances[1].id());
        let drained = instances
            .iter()
            .all(|instance| instance.state() == edger_worker::WorkerState::Terminated);
        if back && drained {
            // 3.0.0 is there because the promote prewarms the new default.
            assert_eq!(live(&state, "hello"), set(&["2.0.0", "3.0.0"]));
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the enabled version did not get its floor back after the late drain");
}

// [E9] The switch the boot reads into the server state.
#[tokio::test]
async fn switched_off_disables_nothing() {
    let root = tempfile::tempdir().unwrap();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        write_version(root.path(), "hello", version, "");
    }
    let (state, app) = state_with(load(root.path()), Some(false));
    let json = promote(&app, "hello", "2.0.0").await;
    assert_eq!(json["retired"], json!([]));
    let json = install(&app, "hello", "4.0.0", "").await;
    assert_eq!(json["retired"], json!([]));
    assert_eq!(
        enabled(&state.index, "hello"),
        set(&["1.0.0", "2.0.0", "3.0.0", "4.0.0"])
    );
    assert!(retired_events(&state).is_empty());
}

// [E10] The round trip: marker written by the retention, index rebuilt by
// `load_manifests_from_dirs`, prewarm of the boot. The second step promotes a
// version the first one disabled and then moves on, so it stays only as the
// previous default: its own marker must say enabled.
#[tokio::test]
async fn a_restart_loads_the_same_enabled_set_and_prewarms_only_it() {
    let root = tempfile::tempdir().unwrap();
    let (state, app) = app_with(root.path(), "hello", &["1.0.0", "2.0.0", "3.0.0", "4.0.0"]);
    let steps: [(&str, &[&str]); 3] = [
        ("3.0.0", &["3.0.0", "4.0.0"]),
        ("1.0.0", &["1.0.0", "3.0.0"]),
        ("4.0.0", &["1.0.0", "4.0.0"]),
    ];
    for (version, expected) in steps {
        promote(&app, "hello", version).await;
        assert_eq!(enabled(&state.index, "hello"), set(expected));
        let (restarted, _) = state_with(load(root.path()), None);
        assert_eq!(enabled(&restarted.index, "hello"), set(expected));
        assert_eq!(
            restarted.index.resolve_default_version("hello").as_deref(),
            Some(version)
        );
        prewarm_min_process_workers(&restarted.index, &restarted.pool)
            .await
            .unwrap();
        assert_eq!(live(&restarted, "hello"), set(expected));
    }
}

// The root app (`base: /`) is registered by the last inserted version. The
// retention may disable exactly that one: `/` keeps answering with the
// version the app serves, right away and after a restart.
#[tokio::test]
async fn a_root_app_keeps_its_homepage_when_the_registered_version_is_disabled() {
    let root = tempfile::tempdir().unwrap();
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        write_version(root.path(), "home", version, "base: /\n");
    }
    // An internal draft never takes over the public homepage.
    let draft = "base: /\nvisibility: internal\n";
    write_version(root.path(), "home", "2.5.0", draft);
    let (state, app) = state_with(load(root.path()), None);
    assert_eq!(state.index.homepage().unwrap().version, "3.0.0");
    promote(&app, "home", "1.0.0").await;
    let json = promote(&app, "home", "2.0.0").await;
    assert_eq!(json["retired"], json!(["3.0.0"]));
    for index in [state.index.clone(), load(root.path())] {
        assert_eq!(index.homepage().unwrap().version, "2.0.0");
        assert_eq!(index.shell().unwrap().version, "2.0.0");
    }
}

// Only a version that declares `base: /` may answer `/`: when the retention
// disables the one that did, the current default does not inherit the root.
#[tokio::test]
async fn the_homepage_does_not_fall_to_a_version_without_the_root_base() {
    let root = tempfile::tempdir().unwrap();
    write_version(root.path(), "home", "1.0.0", "base: /\n");
    let (state, app) = app_with(root.path(), "home", &["2.0.0", "3.0.0"]);
    // Control: while it is the default, 1.0.0 answers the root.
    promote(&app, "home", "1.0.0").await;
    assert_eq!(state.index.homepage().unwrap().version, "1.0.0");
    // Still enabled, as the previous default (EDG-101).
    promote(&app, "home", "2.0.0").await;
    assert!(enabled(&state.index, "home").contains("1.0.0"));
    assert!(state.index.homepage().is_none());
    let json = promote(&app, "home", "3.0.0").await;
    assert_eq!(json["retired"], json!(["1.0.0"]));
    for index in [state.index.clone(), load(root.path())] {
        assert!(index.homepage().is_none());
        assert!(index.shell().is_none());
    }
}
