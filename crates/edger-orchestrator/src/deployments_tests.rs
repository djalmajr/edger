//! The deployments store (EDG-221): the file is made at the first write, the
//! cap of rows is per app, the cursor never repeats or skips a row, and a
//! replaced file fails closed instead of answering the empty history.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use edger_core::ApiKeyPrincipal;

use crate::deployments::{
    actor_of, breaks_one_line, hide_names_from_keys, via_of, ActorKind, DeployAction,
    DeploymentRecord, DeploymentStore, RecordedActor, RecordedDeployment, StoreFailure,
    RETAINED_ROWS_PER_APP,
};

fn record(app: &str, version: &str) -> DeploymentRecord {
    DeploymentRecord {
        app: app.into(),
        version: Some(version.into()),
        previous_default: None,
        default: Some(version.into()),
        action: DeployAction::Published,
        actor_kind: ActorKind::Key,
        actor_name: "ci".into(),
        actor_key_id: Some(7),
        via: "api".into(),
        note: None,
    }
}

fn fixture() -> (tempfile::TempDir, Arc<DeploymentStore>, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".edger/deployments.db");
    let store = DeploymentStore::new_at(path.clone());
    (dir, store, path)
}

#[tokio::test]
async fn a_read_before_any_write_sees_no_history_and_makes_no_file() {
    let (_dir, store, path) = fixture();
    assert_eq!(store.page("app", 20, None).await.unwrap(), None);
    assert!(!store.has_rows("app").await.unwrap());
    assert!(store.recorded_versions("app").await.unwrap().is_empty());
    assert!(
        !path.exists(),
        "a store that only read must not create the file: {}",
        path.display()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_first_write_makes_the_file_private_and_the_directory_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, store, path) = fixture();
    store.record(record("app", "1.0.0")).await.unwrap();
    let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_already_exists_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    // `.edger` of a shared volume may carry the group of the volume: the
    // store may chmod only a directory IT makes (adjustment 8).
    let (_dir, store, path) = fixture();
    let parent = path.parent().unwrap();
    std::fs::create_dir(parent).unwrap();
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o2770)).unwrap();
    store.record(record("app", "1.0.0")).await.unwrap();
    let mode = std::fs::symlink_metadata(parent)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o2770, "an existing .edger keeps its mode");
    assert_eq!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
}

#[tokio::test]
async fn the_cap_is_per_app_never_shared() {
    let (_dir, store, _path) = fixture();
    for index in 0..RETAINED_ROWS_PER_APP {
        store
            .record(record("held", &format!("0.{index}.0")))
            .await
            .unwrap();
    }
    // A write of another app must not touch what `held` keeps.
    store.record(record("other", "1.0.0")).await.unwrap();
    let held = store.page("held", 1000, None).await.unwrap().unwrap();
    assert_eq!(held.len() as i64, RETAINED_ROWS_PER_APP);
    let other = store.page("other", 1000, None).await.unwrap().unwrap();
    assert_eq!(other.len(), 1);
}

#[tokio::test]
async fn the_oldest_rows_of_the_app_leave_first() {
    let (_dir, store, _path) = fixture();
    for index in 0..RETAINED_ROWS_PER_APP + 3 {
        store
            .record(record("app", &format!("0.{index}.0")))
            .await
            .unwrap();
    }
    let page = store.page("app", 1000, None).await.unwrap().unwrap();
    assert_eq!(page.len() as i64, RETAINED_ROWS_PER_APP);
    // The ids grow: the three first writes are gone, the newest stays first.
    assert_eq!(page.first().unwrap().version.as_deref(), Some("0.502.0"));
    assert_eq!(page.last().unwrap().version.as_deref(), Some("0.3.0"));
}

#[tokio::test]
async fn the_cursor_never_repeats_or_skips_a_row() {
    let (_dir, store, _path) = fixture();
    for index in 1..=5 {
        store
            .record(record("app", &format!("1.{index}.0")))
            .await
            .unwrap();
    }
    let newest = store.page("app", 2, None).await.unwrap().unwrap();
    let ids: Vec<i64> = newest.iter().map(|row| row.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids[0] > ids[1], "newest first: {ids:?}");
    let next = store.page("app", 2, Some(ids[1])).await.unwrap().unwrap();
    let next_ids: Vec<i64> = next.iter().map(|row| row.id).collect();
    assert_eq!(next_ids.len(), 2);
    // No overlap, no hole: the walk covers the ids without a gap.
    assert!(
        next_ids[0] < ids[1],
        "no repeat: {next_ids:?} after {ids:?}"
    );
    let last = store
        .page("app", 2, Some(next_ids[1]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.len(), 1);
    assert!(last[0].id < next_ids[1]);
    let all = store.page("app", 100, None).await.unwrap().unwrap();
    assert_eq!(all.len(), 5);
}

#[tokio::test]
async fn a_version_touched_by_any_action_counts_as_recorded() {
    // Adjustment 3: `unrecorded` judges ANY row, not only a publish: a
    // version that only ever received a `switched` row is recorded.
    let (_dir, store, _path) = fixture();
    let mut switched = record("app", "1.1.0");
    switched.action = DeployAction::Switched;
    store.record(switched).await.unwrap();
    let recorded = store.recorded_versions("app").await.unwrap();
    assert_eq!(recorded, vec!["1.1.0".to_string()]);
}

#[tokio::test]
async fn a_replaced_file_fails_closed_and_never_answers_the_empty_history() {
    let (_dir, store, path) = fixture();
    store.record(record("app", "1.0.0")).await.unwrap();
    let original = std::fs::read(&path).unwrap();
    // Another file LANDS on the path (rename: a different file, not the same
    // bytes rewritten in place): not an EdgeR history, and not the file the
    // connection of this process has open.
    std::fs::write(
        path.with_extension("foreign"),
        b"not an EdgeR deployments file",
    )
    .unwrap();
    std::fs::rename(path.with_extension("foreign"), &path).unwrap();
    let failure = store.page("app", 20, None).await.unwrap_err();
    assert_eq!(failure.reason, "replaced");
    assert!(matches!(
        store.record(record("app", "2.0.0")).await,
        Err(StoreFailure { reason: "replaced" })
    ));
    // A file carrying the original bytes back passes every check, so the
    // store is simply in use again: the rows are there.
    std::fs::write(path.with_extension("restored"), &original).unwrap();
    std::fs::rename(path.with_extension("restored"), &path).unwrap();
    let page = store.page("app", 20, None).await;
    assert!(page.is_ok(), "refusal: {}", store.refusal());
    let page = page.unwrap().unwrap();
    assert_eq!(page.len(), 1);
}

#[tokio::test]
async fn a_file_made_by_another_tool_without_the_table_is_refused() {
    let (_dir, store, path) = fixture();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let foreign = rusqlite::Connection::open(&path).unwrap();
    foreign
        .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)")
        .unwrap();
    drop(foreign);
    let failure = store.page("app", 20, None).await.unwrap_err();
    assert_eq!(failure.reason, "replaced");
    assert!(store.record(record("app", "1.0.0")).await.is_err());
}

fn principal(prefix: &str, name: &str, id: u64, is_root: bool) -> ApiKeyPrincipal {
    ApiKeyPrincipal {
        id,
        name: name.into(),
        key_prefix: prefix.into(),
        role: "admin".into(),
        permissions: vec!["*".into()],
        namespaces: vec!["*".into()],
        workers: vec!["*".into()],
        hosts: None,
        is_root,
        expires_at: None,
        rate_limit: None,
    }
}

fn row(actor_kind: &str, name: &str, key_id: Option<i64>) -> RecordedDeployment {
    RecordedDeployment {
        id: 1,
        version: None,
        previous_default: None,
        default: None,
        action: "published".into(),
        at: "1970-01-01T00:00:00Z".into(),
        actor: RecordedActor {
            kind: actor_kind.into(),
            name: Some(name.into()),
        },
        via: "api".into(),
        note: None,
        installed: false,
        key_id,
    }
}

#[test]
fn a_session_goes_by_console_whatever_the_account_says() {
    // Adjustment 6: the session is the credential, not the principal. The
    // root of the console carries the root principal and must still read
    // `console`, with kind `root` and the account name.
    let root_session = principal("root", "root", 0, true);
    assert_eq!(actor_of(&root_session, true), ActorKind::Root);
    assert_eq!(via_of(true, false), "console");

    let session = principal("ses", "operador", 4, false);
    assert_eq!(actor_of(&session, true), ActorKind::User);
    assert_eq!(via_of(true, false), "console");

    let key = principal("egk_scoped", "ci", 1, false);
    assert_eq!(actor_of(&key, false), ActorKind::Key);
    assert_eq!(via_of(false, false), "api");
    assert_eq!(via_of(false, true), "mcp", "the MCP mark comes first");
    assert_eq!(via_of(true, true), "mcp", "even over a session");

    let root = principal("root", "root", 0, true);
    assert_eq!(actor_of(&root, false), ActorKind::Root);
    assert_eq!(via_of(false, false), "api", "the root token is api");
}

#[test]
fn an_oidc_identity_is_a_person() {
    // Adjustment 7: OIDC is a person, not a key.
    let oidc = principal("oidc", "oidc", 0, false);
    assert_eq!(actor_of(&oidc, false), ActorKind::User);
    assert_eq!(via_of(false, false), "api");
}

#[test]
fn an_api_key_reader_only_sees_its_own_key_by_its_number() {
    // Adjustment 9: the number decides, not the name: a key renamed after
    // the change keeps its own history, and a foreign key that took the same
    // name does not read it.
    let mut rows = vec![
        row("user", "operador", None),
        row("key", "ci", Some(4)),
        row("key", "ci", Some(9)),
        row("root", "root", None),
    ];
    let reader = principal("egk_scoped", "ci", 4, false);
    hide_names_from_keys(&reader, false, &mut rows);
    assert_eq!(rows[0].actor.name, None, "a person is not for a key");
    assert_eq!(
        rows[1].actor.name.as_deref(),
        Some("ci"),
        "its own number stays, even renamed away"
    );
    assert_eq!(
        rows[2].actor.name, None,
        "another key with the same name leaves"
    );
    assert_eq!(rows[3].actor.name, None, "another actor leaves");

    let mut rows = vec![row("user", "operador", None)];
    hide_names_from_keys(&principal("ses", "x", 4, false), true, &mut rows);
    assert_eq!(rows[0].actor.name.as_deref(), Some("operador"));
    let mut rows = vec![row("user", "operador", None)];
    hide_names_from_keys(&principal("root", "root", 0, true), true, &mut rows);
    assert_eq!(
        rows[0].actor.name.as_deref(),
        Some("operador"),
        "a root console session sees the people"
    );
    let mut rows = vec![row("user", "operador", None)];
    hide_names_from_keys(&principal("oidc", "oidc", 0, false), false, &mut rows);
    assert_eq!(
        rows[0].actor.name.as_deref(),
        Some("operador"),
        "a person reader sees the people"
    );
}

#[test]
fn the_one_line_rule_refuses_every_invisible_break() {
    // (EDG-221 F1) Each of these must be refused by the ONE rule: controls,
    // the invisible direction and format characters, and the line and
    // paragraph separators. U+202E (the review's mutant) is among them.
    for ch in [
        '\u{0000}',
        '\u{0007}',
        '\u{000D}',
        '\u{0085}',
        '\u{00AD}',
        '\u{061C}',
        '\u{180E}',
        '\u{200B}',
        '\u{200E}',
        '\u{2028}',
        '\u{2029}',
        '\u{202E}',
        '\u{2060}',
        '\u{2064}',
        '\u{2066}',
        '\u{206F}',
        '\u{FEFF}',
        '\u{FFF9}',
        '\u{FFFB}',
        '\u{E0000}',
        '\u{E007F}',
    ] {
        assert!(
            breaks_one_line(ch),
            "U+{:04X} must break one line",
            ch as u32
        );
    }
}

#[test]
fn the_one_line_rule_keeps_the_joiners() {
    // (EDG-221 F1) U+200C and U+200D are letters and emoji parts, not
    // invisible breaks: an ordinary name or a joined emoji must pass.
    for ch in ['\u{200C}', '\u{200D}'] {
        assert!(!breaks_one_line(ch), "U+{:04X} must pass", ch as u32);
    }
    for ch in ['a', ' ', 'é', '~', '/'] {
        assert!(!breaks_one_line(ch), "{ch:?} must pass");
    }
}

#[tokio::test]
async fn a_switched_row_survives_with_no_version_and_no_default() {
    // (EDG-221 F2) A disable of the last defaulting version: the row names
    // the version that left, with no default after it. The store round-trips
    // the row with `default` None and `version` present.
    let (_dir, store, _path) = fixture();
    let mut row = record("app", "1.0.0");
    row.action = DeployAction::Switched;
    row.previous_default = Some("1.0.0".into());
    row.default = None;
    store.record(row).await.unwrap();
    let page = store.page("app", 20, None).await.unwrap().unwrap();
    assert_eq!(page.len(), 1);
    let left = &page[0];
    assert_eq!(left.action, "switched");
    assert_eq!(left.version.as_deref(), Some("1.0.0"));
    assert_eq!(left.previous_default.as_deref(), Some("1.0.0"));
    assert!(left.default.is_none(), "the default left with the version");
}
