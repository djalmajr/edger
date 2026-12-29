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
            .map(drop)
    }
}

fn root() -> ConsoleActor {
    ConsoleActor {
        principal: edger_core::root_principal(),
        session_hash: None,
    }
}

fn lives(store: &SqliteConsoleStore, token: &str) -> bool {
    matches!(store.session_user(token).unwrap(), SessionUser::Live(_))
}

#[test]
fn a_login_waits_for_the_other_writer() {
    let (fixture, id) = Fixture::new();
    while_another_writes(&fixture.path, || fixture.session("ses-new", id, 600)).unwrap();
    assert!(lives(&fixture.store, "ses-new"));
}

#[test]
fn a_password_change_waits_for_the_other_writer() {
    let (fixture, _) = Fixture::new();
    while_another_writes(&fixture.path, || {
        let (store, now) = (&fixture.store, fixture.now);
        store.change_password_and_reissue("ses-op", HASH, "another", "ses-new", now)
    })
    .unwrap();
    assert!(!lives(&fixture.store, "ses-op"));
    assert!(lives(&fixture.store, "ses-new"));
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
fn a_session_is_removed_after_the_other_writer() {
    let (fixture, _) = Fixture::new();
    let removed = while_another_writes(&fixture.path, || fixture.store.delete_session("ses-op"));
    assert!(removed.unwrap());
    assert!(!lives(&fixture.store, "ses-op"));
}

#[test]
fn a_new_user_waits_for_the_other_writer() {
    let (fixture, _) = Fixture::new();
    // An admin with a session: its grants are read before the user is written.
    let id = fixture.create_as(&root(), "admin", "admin").unwrap();
    let chosen = "UPDATE console_users SET must_change_password = 0";
    let conn = fixture.store.conn.write().unwrap();
    conn.execute(chosen, []).unwrap();
    drop(conn);
    fixture.session("ses-admin", id, 600).unwrap();
    let admin = ConsoleActor {
        principal: user_principal(
            &fixture.store.user_by_id(id).unwrap().unwrap(),
            &fixture.store.root_username,
        ),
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
    assert!(!lives(store, "ses-op"));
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

fn service(fixture: &Fixture) -> Arc<ConsoleAuthService> {
    Arc::new(ConsoleAuthService::open(&fixture.path).unwrap())
}

/// Reads and writes use different connections: a session that was closed is
/// refused by the next request, even with others reading it all the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_session_is_refused_by_the_next_request() {
    let (fixture, id) = Fixture::new();
    let service = service(&fixture);
    for round in 0..30 {
        let token = format!("ses-{round}");
        fixture.session(&token, id, 600).unwrap();
        let found = service.authenticate_session_async(&token).await;
        assert!(found.unwrap().is_some());
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (service, token) = (Arc::clone(&service), token.clone());
                tokio::spawn(async move {
                    while let Ok(Some(_)) = service.authenticate_session_async(&token).await {}
                })
            })
            .collect();
        let closed = token.clone();
        service
            .writing(move |console| console.logout(&closed))
            .await
            .unwrap();
        let found = service.authenticate_session_async(&token).await;
        assert!(found.unwrap().is_none());
        for reader in readers {
            reader.await.unwrap();
        }
    }
}

/// An expired session is refused at once, without waiting for the other writer,
/// and leaves the file when nobody writes.
#[tokio::test]
async fn an_expired_session_is_refused_without_a_wait() {
    let (fixture, id) = Fixture::new();
    fixture.session("ses-old", id, -1).unwrap();
    let service = service(&fixture);
    let other = Connection::open(&fixture.path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let asked = Instant::now();
    assert!(service
        .authenticate_session_async("ses-old")
        .await
        .unwrap()
        .is_none());
    assert!(asked.elapsed() < Duration::from_secs(1));
    other.execute_batch("COMMIT").unwrap();
    let count = || {
        let sql = "SELECT count(*) FROM console_sessions";
        other.query_row(sql, [], |row| row.get::<_, i64>(0))
    };
    while count().unwrap() == 2 {
        assert!(asked.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A wrong password has nothing to write: it is refused and counted while the
/// other one keeps the file, and the limit of attempts still holds.
#[tokio::test]
async fn a_wrong_password_is_refused_and_counted_without_a_wait() {
    let (fixture, _) = Fixture::new();
    let service = service(&fixture);
    let other = Connection::open(&fixture.path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let _queue = service.store.conn.write_turn().await.unwrap();
    let ip = IpAddr::from([10, 0, 0, 1]);
    for _ in 0..LOGIN_MAX_FAILURES {
        let refused = service.login_async(ip, "op", "wrong").await.unwrap_err();
        let expected = matches!(refused, ConsoleAuthError::InvalidCredentials);
        assert!(expected, "{refused:?}");
    }
    let limited = service.login_async(ip, "op", "wrong").await.unwrap_err();
    let expected = matches!(limited, ConsoleAuthError::RateLimited(_));
    assert!(expected, "{limited:?}");
}

/// One damage for each read that decides an access: with it, only that read
/// fails, and the ones before it work. A lock would stop the first one.
#[test]
fn a_read_that_fails_is_never_a_refusal() {
    const UNREADABLE: &str = "CONSOLE_STORE_UNAVAILABLE";
    const STORE: &str = "STORE_ERROR";
    type Work = fn(&Fixture, i64) -> Result<(), CoreError>;
    fn admin(fixture: &Fixture) -> ConsoleActor {
        let id = fixture.store.user_by_username("admin").unwrap().unwrap().0;
        ConsoleActor {
            principal: ApiKeyPrincipal {
                role: "admin".into(),
                id: id as u64,
                ..edger_core::root_principal()
            },
            session_hash: Some(hash_token("ses-admin")),
        }
    }
    let change: Work = |fixture, _| {
        let (store, now) = (&fixture.store, fixture.now);
        store.change_password_and_reissue("ses-op", HASH, "another", "ses-new", now)
    };
    let users = "ALTER TABLE console_users RENAME TO away";
    let sessions = "ALTER TABLE console_sessions RENAME TO away";
    let cases: [(&str, &str, &str, Work); 9] = [
        ("the user of a login", users, STORE, |fixture, id| {
            fixture.session("ses-new", id, 600)
        }),
        ("the session of a password change", sessions, STORE, change),
        ("the user of a password change", users, STORE, change),
        ("the current password", users, STORE, |fixture, _| {
            fixture.store.session_password("ses-op").map(drop)
        }),
        ("a user", users, STORE, |fixture, id| {
            fixture.store.user_by_id(id).map(drop)
        }),
        (
            "the session of who manages",
            sessions,
            UNREADABLE,
            |fixture, _| {
                let admin = admin(fixture);
                let conn = fixture.store.conn.read()?;
                SqliteConsoleStore::revalidate_actor(&conn, &admin, &fixture.store.root_username)
                    .map(drop)
            },
        ),
        (
            "the user who manages",
            "UPDATE console_users SET permissions = '?' WHERE username = 'admin'",
            UNREADABLE,
            |fixture, _| {
                let admin = admin(fixture);
                let conn = fixture.store.conn.read()?;
                SqliteConsoleStore::revalidate_actor(&conn, &admin, &fixture.store.root_username)
                    .map(drop)
            },
        ),
        ("the user to manage", users, UNREADABLE, |fixture, id| {
            fixture.store.delete_user_tx(&root(), id).map(drop)
        }),
        (
            "the user of a session to close",
            users,
            UNREADABLE,
            |fixture, _| {
                let conn = fixture.store.conn.read()?;
                let sql = "SELECT id FROM console_sessions WHERE token_hash = ?1";
                let id: String = conn
                    .query_row(sql, [hash_token("ses-op")], |row| row.get(0))
                    .unwrap();
                drop(conn);
                fixture.store.revoke_session_by_id(&root(), &id).map(drop)
            },
        ),
    ];
    for (what, damage, code, work) in cases {
        let (fixture, id) = Fixture::new();
        let admin = fixture.create_as(&root(), "admin", "admin").unwrap();
        fixture.session("ses-admin", admin, 600).unwrap();
        let other = Connection::open(&fixture.path).unwrap();
        // The references of the other tables stay as they are.
        other
            .execute_batch("PRAGMA legacy_alter_table = ON")
            .unwrap();
        other.execute_batch(damage).unwrap();
        let failed = work(&fixture, id).unwrap_err();
        assert_eq!(failed.code, code, "{what}: {}", failed.message);
        // Nothing changed: put back, the same credentials work.
        if let Some(table) = damage.strip_prefix("ALTER TABLE ") {
            let table = table.split(' ').next().unwrap();
            let back = format!("ALTER TABLE away RENAME TO {table}");
            other.execute_batch(&back).unwrap();
            let password = fixture.store.session_password("ses-op").unwrap();
            assert_eq!(password.as_deref(), Some(HASH), "{what}");
        }
    }
}

/// With the wait of the start, and not only with the usual one of the library.
#[test]
fn the_check_of_the_chosen_root_waits_for_the_other_connection() {
    let (fixture, _) = Fixture::new();
    let other = Connection::open(&fixture.path).unwrap();
    other.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        other.execute_batch("COMMIT").unwrap();
    });
    let wait = crate::boot_wait::BootWait::new(Duration::from_secs(20));
    wait.on("console", || {
        SqliteConsoleStore::check_root_account(&fixture.path, "op")
    })
    .unwrap();
    holder.join().unwrap();
    assert!(wait.waited() > Duration::ZERO);
}

/// What a process killed in the middle of a write leaves next to the database.
#[test]
fn a_write_that_was_cut_does_not_stop_the_chosen_root() {
    let (fixture, _) = Fixture::new();
    let killed = fixture._dir.path().join("killed.db");
    let journal = |path: &std::path::Path| {
        let mut name = path.as_os_str().to_owned();
        name.push("-journal");
        PathBuf::from(name)
    };
    let other = Connection::open(&fixture.path).unwrap();
    other
        .execute_batch(
            "PRAGMA cache_size = 1; PRAGMA cache_spill = 1; BEGIN IMMEDIATE;
             UPDATE console_users SET active = 0;
             CREATE TABLE big (v);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
             INSERT INTO big SELECT randomblob(4000) FROM n;",
        )
        .unwrap();
    std::fs::copy(&fixture.path, &killed).unwrap();
    std::fs::copy(journal(&fixture.path), journal(&killed)).unwrap();
    other.execute_batch("ROLLBACK").unwrap();

    let store = SqliteConsoleStore::open_with_root(&killed, "op").unwrap();
    let conn = store.conn.read().unwrap();
    SqliteConsoleStore::require_active_root(&conn, "op").unwrap();
}

/// Another instance can disable the account after the first check.
#[test]
fn the_chosen_root_is_checked_again_with_the_write() {
    let (fixture, id) = Fixture::new();
    let mut other = Connection::open(&fixture.path).unwrap();
    other
        .execute("UPDATE console_users SET active = 0 WHERE id = ?1", [id])
        .unwrap();
    let refused = SqliteConsoleStore::apply_root_display(&mut other, "op", true).unwrap_err();
    assert!(refused.message.contains("is inactive"), "{refused:?}");
    let shown: bool = other
        .query_row(
            "SELECT is_root FROM console_users WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!shown);
}
