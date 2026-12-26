//! EDG-147: the file of the registry replaced while it is open.

use super::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 256 * MIB;
const QUOTA: u64 = 16 * MIB;
const MASTER: u8 = 7;

const APP: SqldRegistryOwner<'static> = SqldRegistryOwner {
    worker: "app",
    rbac_namespace: None,
};
const OTHER: SqldRegistryOwner<'static> = SqldRegistryOwner {
    worker: "other",
    rbac_namespace: None,
};

struct Fixture {
    dir: tempfile::TempDir,
    registry: SqldProvisionRegistry,
}

fn private(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn open(path: &Path) -> SqldProvisionRegistry {
    SqldProvisionRegistry::open(path, Zeroizing::new([MASTER; 32]), BUDGET).unwrap()
}

impl Fixture {
    /// A registry in use that knows `app`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["ledger", "made"] {
            private(&dir.path().join(name));
        }
        let registry = open(&dir.path().join("ledger/registry.db"));
        registry.ensure_intent(&APP, QUOTA).unwrap();
        Self { dir, registry }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("ledger/registry.db")
    }

    /// Another registry of the same configuration, that knows `other` only.
    fn backup(&self) -> PathBuf {
        self.backup_with(MASTER, BUDGET)
    }

    fn backup_with(&self, master: u8, budget: u64) -> PathBuf {
        let path = self.dir.path().join("made/registry.db");
        let _ = fs::remove_file(&path);
        let made =
            SqldProvisionRegistry::open(&path, Zeroizing::new([master; 32]), budget).unwrap();
        made.ensure_intent(&OTHER, QUOTA).unwrap();
        path
    }

    fn put(&self, backup: &Path) {
        fs::rename(backup, self.path()).unwrap();
    }

    #[track_caller]
    fn all_operations_fail(&self) {
        let failed = |result: Result<(), SqldRegistryError>| {
            assert_eq!(result.unwrap_err(), SqldRegistryError::Storage);
        };
        let registry = &self.registry;
        failed(registry.get(&APP).map(drop));
        failed(registry.has_worker_name("app").map(drop));
        failed(registry.ensure_intent(&APP, QUOTA).map(drop));
        failed(registry.mark_proven(&APP, [0; 32]).map(drop));
        failed(registry.mark_conflict(&APP).map(drop));
        failed(registry.mark_ready(&APP).map(drop));
        failed(registry.sign_scoped_token(&APP, 1, 60).map(drop));
    }
}

#[test]
fn every_operation_is_on_the_file_put_in_place() {
    let replaced = || {
        let fixture = Fixture::new();
        fixture.put(&fixture.backup());
        fixture
    };
    let fixture = replaced();
    assert!(fixture.registry.get(&OTHER).unwrap().is_some());
    assert!(fixture.registry.get(&APP).unwrap().is_none());
    let fixture = replaced();
    assert!(fixture.registry.has_worker_name("other").unwrap());
    let fixture = replaced();
    let made = fixture.registry.ensure_intent(&APP, 2 * QUOTA).unwrap();
    assert_eq!(open(&fixture.path()).get(&APP).unwrap(), Some(made));
    let fixture = replaced();
    let key = open(&fixture.path())
        .get(&OTHER)
        .unwrap()
        .unwrap()
        .public_key;
    fixture.registry.mark_proven(&OTHER, key).unwrap();
    fixture.put(&{
        let copy = fixture.dir.path().join("made/copy.db");
        fs::copy(fixture.path(), &copy).unwrap();
        copy
    });
    fixture.registry.mark_ready(&OTHER).unwrap();
    let there = open(&fixture.path()).get(&OTHER).unwrap().unwrap();
    assert_eq!(there.state, SqldRegistryState::Ready);
    assert!(fixture.registry.sign_scoped_token(&OTHER, 1, 60).is_ok());
    let fixture = replaced();
    fixture.registry.mark_conflict(&OTHER).unwrap();
    let there = open(&fixture.path()).get(&OTHER).unwrap().unwrap();
    assert_eq!(there.state, SqldRegistryState::Conflict);
}

#[test]
fn a_file_that_a_boot_would_refuse_is_refused_as_it_is() {
    let fixture = Fixture::new();
    let made = |name: &str| fixture.dir.path().join("made").join(name);
    let private_file = |path: &Path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let empty = made("empty");
    fs::write(&empty, "").unwrap();
    let foreign = made("foreign");
    rusqlite::Connection::open(&foreign)
        .unwrap()
        .execute_batch("CREATE TABLE other (a)")
        .unwrap();
    for file in [&empty, &foreign] {
        private_file(file);
    }
    let keep = |from: PathBuf, name: &str| {
        let to = made(name);
        fs::rename(from, &to).unwrap();
        to
    };
    let master = keep(fixture.backup_with(9, BUDGET), "master");
    let budget = keep(fixture.backup_with(MASTER, 2 * BUDGET), "budget");
    let readable = keep(fixture.backup(), "readable");
    fs::set_permissions(&readable, fs::Permissions::from_mode(0o644)).unwrap();
    for file in [empty, foreign, master, budget, readable] {
        let bytes = fs::read(&file).unwrap();
        fixture.put(&file);
        fixture.all_operations_fail();
        assert!(fs::read(fixture.path()).unwrap() == bytes, "{file:?}");
    }

    // [identity]
    let elsewhere = keep(fixture.backup(), "elsewhere");
    fs::remove_file(fixture.path()).unwrap();
    symlink(&elsewhere, fixture.path()).unwrap();
    fixture.all_operations_fail();
}

/// The rule of the vault, and the reason tells it from the checks of a boot.
#[test]
fn a_file_that_may_need_another_one_is_refused_and_nothing_is_touched() {
    let fixture = Fixture::new();
    let directory = || {
        let mut files: Vec<_> = fs::read_dir(fixture.dir.path().join("ledger"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (path.clone(), FileId::at(&path), fs::read(path).unwrap())
            })
            .collect();
        files.sort_by(|one, other| one.0.cmp(&other.0));
        files
    };
    let refused = |reason: &str| {
        let before = directory();
        fixture.all_operations_fail();
        let open = fixture.registry.open.lock().unwrap();
        let refusal = open.as_ref().unwrap().log.reason();
        assert!(refusal.contains(reason), "{reason}: {refusal}");
        assert!(refusal.contains("VACUUM INTO"), "{refusal}");
        drop(open);
        assert!(directory() == before, "{reason}");
    };
    let backup = fixture.backup();
    rusqlite::Connection::open(&backup)
        .unwrap()
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    fixture.put(&backup);
    refused("WAL mode");
    fixture.put(&fixture.backup());
    for suffix in ["-wal", "-journal"] {
        let left = crate::state_file::companion(&fixture.path(), suffix);
        fs::write(&left, "x").unwrap();
        fs::set_permissions(&left, fs::Permissions::from_mode(0o600)).unwrap();
        refused(&format!("a {suffix} next"));
        fs::write(&left, "").unwrap();
        // An empty `-wal` is refused too, by the rule of the boot.
        let empty = fixture.registry.get(&OTHER);
        assert_eq!(empty.is_ok(), suffix == "-journal", "{suffix}");
        let _ = fs::remove_file(left);
    }
    assert!(fixture.registry.get(&OTHER).unwrap().is_some());
}

#[test]
fn an_absent_file_is_an_error_and_is_not_created() {
    let fixture = Fixture::new();
    let away = fixture.dir.path().join("made/away.db");
    fs::rename(fixture.path(), &away).unwrap();
    fixture.all_operations_fail();
    let left = fs::read_dir(fixture.dir.path().join("ledger")).unwrap();
    assert_eq!(left.count(), 0);
    fixture.put(&away);
    assert!(fixture.registry.get(&APP).unwrap().is_some());
}

/// [E3]: a change that was running when the file was replaced is not in the new
/// one, and does not say that it is.
#[test]
fn a_file_put_in_place_inside_a_transaction_is_not_written() {
    let fixture = Fixture::new();
    let backup = fixture.backup();
    let id = |tx: &Transaction<'_>| {
        tx.query_row("SELECT id FROM sqld_registry", [], |row| row.get(0))
            .map_err(storage)
    };
    let done = fixture.registry.with_tx(|tx| {
        set_state(tx, id(tx)?, SqldRegistryState::Conflict)?;
        fixture.put(&backup);
        Ok(())
    });
    assert_eq!(done.unwrap_err(), SqldRegistryError::Storage);
    let there = fixture.registry.get(&OTHER).unwrap().unwrap();
    assert_eq!(there.state, SqldRegistryState::Intent);
}

/// [E3]: a sequence that began in one ledger writes nothing to another one.
#[test]
fn a_sequence_of_another_ledger_stops_before_it_writes() {
    let fixture = Fixture::new();
    let (began, _) = fixture.registry.get_in(None, &OTHER).unwrap();
    let still = fixture.registry.get_in(Some(began), &APP).unwrap();
    assert!(still.1.is_some(), "the same ledger goes on");
    fixture.put(&fixture.backup());
    let key = open(&fixture.path())
        .get(&OTHER)
        .unwrap()
        .unwrap()
        .public_key;
    let ledger = Some(began);
    let registry = &fixture.registry;
    let stopped = [
        registry.get_in(ledger, &OTHER).map(drop),
        registry.ensure_intent_in(ledger, &APP, QUOTA).map(drop),
        registry.mark_proven_in(ledger, &OTHER, key).map(drop),
        registry.mark_ready_in(ledger, &OTHER).map(drop),
        registry.mark_conflict_in(ledger, &OTHER).map(drop),
        registry
            .sign_scoped_token_in(ledger, &OTHER, 1, 60)
            .map(drop),
    ];
    assert!(stopped
        .iter()
        .all(|result| *result == Err(SqldRegistryError::Storage)));
    assert!(registry.get(&APP).unwrap().is_none());
    let (now, there) = registry.get_in(None, &OTHER).unwrap();
    assert_eq!(there.unwrap().state, SqldRegistryState::Intent);
    registry.mark_conflict_in(Some(now), &OTHER).unwrap();
}

/// [lifetime]
#[cfg(target_os = "linux")]
#[test]
fn a_hundred_replacements_or_refusals_leave_no_descriptor() {
    let fixture = Fixture::new();
    let copy = fixture.dir.path().join("made/copy.db");
    let open = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter(|target| target.starts_with(fixture.dir.path()))
            .count()
    };
    let before = open();
    assert!(before > 0);
    for _ in 0..100 {
        fs::copy(fixture.path(), &copy).unwrap();
        fixture.put(&copy);
        assert!(fixture.registry.get(&APP).unwrap().is_some());
    }
    assert_eq!(open(), before);
    fixture.put(&fixture.backup_with(9, BUDGET));
    for _ in 0..100 {
        assert!(fixture.registry.get(&APP).is_err());
    }
    assert_eq!(open(), before);
}
