//! What another connection of the file does to each operation of the console
//! store. The other one stands for a second instance: SQLite locks a file
//! between two connections the same way as between two processes.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::*;
use crate::sqlite_store::testing::{while_another_reads, while_another_writes};

const HASH: &str = "not-a-real-hash";

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    store: SqliteConsoleStore,
    now: i64,
}

impl Fixture {
    /// A store with the user `op` and its session `ses-op`.
    fn new() -> (Self, i64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let store = SqliteConsoleStore::open(&path).unwrap();
        let fixture = Self {
            _dir: dir,
            path,
            store,
            now: now_epoch().unwrap() as i64,
        };
        let id = fixture.create("op").unwrap();
        fixture.session("ses-op", id, 600).unwrap();
        (fixture, id)
    }

    fn create(&self, username: &str) -> Result<i64, CoreError> {
        self.create_as(&root(), username, "operator")
    }

    fn create_as(
        &self,
        actor: &ConsoleActor,
        username: &str,
        role: &str,
    ) -> Result<i64, CoreError> {
        let request = ConsoleUserCreate {
            username: username.into(),
            password: String::new(),
            role: Some(role.into()),
            permissions: vec!["workers:read".into()],
            namespaces: vec!["*".into()],
            workers: vec!["*".into()],
        };
        self.store
            .create_user_record(actor, &request, HASH, self.now)
            .map(|user| user.id)
    }

    fn session(&self, token: &str, user: i64, lasts: i64) -> Result<(), CoreError> {
        let (now, end) = (self.now as u64, (self.now + lasts) as u64);
        self.store
            .issue_session_if_proof_still_valid(user, HASH, token, now, end)
    }
}

fn root() -> ConsoleActor {
    ConsoleActor {
        principal: edger_core::root_principal(),
        session_hash: None,
    }
}

#[test]
fn a_login_waits_for_the_other_writer() {
    let (fixture, id) = Fixture::new();
    while_another_writes(&fixture.path, || fixture.session("ses-new", id, 600)).unwrap();
    assert!(fixture.store.lookup_session("ses-new").unwrap().is_some());
}

#[test]
fn a_password_change_waits_for_the_other_writer() {
    let (fixture, _) = Fixture::new();
    while_another_writes(&fixture.path, || {
        let (store, now) = (&fixture.store, fixture.now);
        store.change_password_and_reissue("ses-op", HASH, "another", "ses-new", now)
    })
    .unwrap();
    assert!(fixture.store.lookup_session("ses-op").unwrap().is_none());
    assert!(fixture.store.lookup_session("ses-new").unwrap().is_some());
}

#[test]
fn a_revocation_waits_for_the_other_writer() {
    let (fixture, _) = Fixture::new();
    let (sessions, _) = fixture.store.list_sessions(&root(), fixture.now).unwrap();
    let id = sessions[0].id.clone();
    let outcome = while_another_writes(&fixture.path, || {
        fixture.store.revoke_session_by_id(&root(), &id)
    });
    assert_eq!(outcome.unwrap(), RevokeSessionOutcome::Revoked);
}

#[test]
fn an_expired_session_leaves_after_the_other_writer() {
    let (fixture, id) = Fixture::new();
    fixture.session("ses-old", id, -1).unwrap();
    let found = while_another_writes(&fixture.path, || {
        fixture
            .store
            .lookup_session("ses-old")
            .map(|it| it.is_some())
    });
    assert!(!found.unwrap());
}

#[test]
fn a_new_user_waits_for_the_other_writer() {
    let (fixture, _) = Fixture::new();
    // An admin with a session: its grants are read before the user is written.
    let id = fixture.create_as(&root(), "admin", "admin").unwrap();
    let chosen = "UPDATE console_users SET must_change_password = 0";
    let conn = fixture.store.conn.lock().unwrap();
    conn.execute(chosen, []).unwrap();
    drop(conn);
    fixture.session("ses-admin", id, 600).unwrap();
    let admin = ConsoleActor {
        principal: user_principal(&fixture.store.user_by_id(id).unwrap().unwrap()),
        session_hash: Some(hash_token("ses-admin")),
    };
    while_another_writes(&fixture.path, || {
        fixture.create_as(&admin, "second", "operator")
    })
    .unwrap();
}

#[test]
fn a_change_of_a_user_waits_for_the_other_writer() {
    let (fixture, id) = Fixture::new();
    let patch = ConsoleUserPatch {
        role: None,
        disabled: Some(true),
        permissions: None,
        namespaces: None,
        workers: None,
    };
    let (store, now) = (&fixture.store, fixture.now);
    let changed = while_another_writes(&fixture.path, || {
        store.update_user_tx(&root(), id, &patch, now)
    });
    assert!(!changed.unwrap().active);
}

#[test]
fn a_password_reset_waits_for_the_other_writer() {
    let (fixture, id) = Fixture::new();
    let (store, now) = (&fixture.store, fixture.now);
    while_another_writes(&fixture.path, || {
        store.reset_user_password_tx(&root(), id, "another", now)
    })
    .unwrap();
    assert!(store.lookup_session("ses-op").unwrap().is_none());
}

#[test]
fn a_removal_of_a_user_waits_for_the_other_writer() {
    let (fixture, id) = Fixture::new();
    let store = &fixture.store;
    while_another_writes(&fixture.path, || store.delete_user_tx(&root(), id)).unwrap();
    assert!(store.user_by_id(id).unwrap().is_none());
}

#[test]
fn a_change_waits_for_a_reader_to_end() {
    let (fixture, id) = Fixture::new();
    while_another_reads(&fixture.path, "console_users", || {
        fixture.session("ses-new", id, 600)
    })
    .unwrap();
}

/// Verifying a password takes long, and nothing else waits for it.
#[test]
fn a_password_is_verified_without_the_connection() {
    let (fixture, id) = Fixture::new();
    let store = &fixture.store;
    let hash = hash_password("a password").unwrap();
    store
        .reset_user_password_tx(&root(), id, &hash, fixture.now)
        .unwrap();
    store
        .issue_session_if_proof_still_valid(id, &hash, "ses-op", 0, fixture.now as u64 + 600)
        .unwrap();
    let mut others = Vec::new();
    std::thread::scope(|scope| {
        let proof = scope.spawn(|| {
            let started = Instant::now();
            let proof = store.prove_session_user_password("ses-op", "a password");
            (started, started.elapsed(), proof)
        });
        while !proof.is_finished() {
            store.user_by_id(id).unwrap();
            others.push(Instant::now());
        }
        let (started, took, proof) = proof.join().unwrap();
        assert_eq!(proof.unwrap(), Some(hash));
        let middle = started + took / 4..started + took * 3 / 4;
        assert!(others.iter().any(|at| middle.contains(at)), "{took:?}");
    });
}

/// A list reads while another instance has a change open, and does not keep the
/// file for itself.
#[test]
fn a_list_does_not_wait_for_a_writer() {
    let (fixture, _) = Fixture::new();
    let other = Connection::open(&fixture.path).unwrap();
    other.busy_timeout(Duration::ZERO).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    assert_eq!(fixture.store.list_users(&root()).unwrap().len(), 1);
    assert_eq!(
        fixture
            .store
            .list_sessions(&root(), fixture.now)
            .unwrap()
            .0
            .len(),
        1
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    other
        .execute_batch("COMMIT; BEGIN EXCLUSIVE; COMMIT")
        .unwrap();
}
