//! EDG-147: the file of the vault replaced while it is open.

use super::*;
use crate::state_file::companion;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};

const KEY: u8 = 1;

fn key(byte: u8) -> Zeroizing<[u8; KEY_LEN]> {
    Zeroizing::new([byte; KEY_LEN])
}

struct Fixture {
    dir: tempfile::TempDir,
    vault: Arc<AppSecretVault>,
}

impl Fixture {
    /// A vault in use, with `TOKEN` = "old".
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("data")).unwrap();
        let vault = AppSecretVault::open(dir.path().join("data/vault.db"), key(KEY)).unwrap();
        vault.set("app", "TOKEN", "old").unwrap();
        Self {
            dir,
            vault: Arc::new(vault),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("data/vault.db")
    }

    /// A backup on the same volume, made as the state export makes it.
    fn backup(&self, value: &str) -> PathBuf {
        self.backup_with(value, KEY)
    }

    fn backup_with(&self, value: &str, master: u8) -> PathBuf {
        let made = self.dir.path().join("made.db");
        let backup = self.dir.path().join(format!("backup-{value}.db"));
        let source = AppSecretVault::open(&made, key(master)).unwrap();
        source.set("app", "TOKEN", value).unwrap();
        let _ = fs::remove_file(&backup);
        source.export_to(&backup).unwrap();
        drop(source);
        fs::remove_file(made).unwrap();
        backup
    }

    fn put(&self, backup: &Path) {
        fs::rename(backup, self.path()).unwrap();
    }

    fn token(&self) -> Option<String> {
        token(&self.vault)
    }

    /// What is in the file at the path, for somebody who opens it now.
    fn on_disk(&self) -> Option<String> {
        token(&AppSecretVault::open(self.path(), key(KEY)).unwrap())
    }

    #[track_caller]
    fn all_operations_fail(&self) {
        let failed = |result: Result<(), CoreError>| {
            assert_eq!(result.unwrap_err().code, "STORE_ERROR");
        };
        let vault = &self.vault;
        assert_eq!(self.token(), None);
        failed(vault.list("app").map(drop));
        failed(vault.set("app", "TOKEN", "lost"));
        failed(vault.compare_and_set("app", "NEW", None, "lost").map(drop));
        failed(vault.delete("app", "TOKEN").map(drop));
        failed(vault.store().write_marks().map(drop));
        failed(vault.export_to(&self.dir.path().join("export.db")));
        assert!(!self.dir.path().join("export.db").exists());
    }
}

fn token(vault: &AppSecretVault) -> Option<String> {
    vault.get("app", "TOKEN").map(|value| value.to_string())
}

fn set_journal_mode(path: &Path, mode: &str) {
    Connection::open(path)
        .unwrap()
        .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |_| Ok(()))
        .unwrap();
}

#[test]
fn every_operation_is_on_the_file_put_in_place() {
    type Operation = (&'static str, fn(&Fixture), Option<&'static str>);
    let operations: [Operation; 7] = [
        (
            "get",
            |f| assert_eq!(f.token().as_deref(), Some("backup")),
            Some("backup"),
        ),
        (
            "list",
            |f| assert_eq!(f.vault.list("app").unwrap().len(), 1),
            Some("backup"),
        ),
        (
            "set",
            |f| f.vault.set("app", "TOKEN", "new").unwrap(),
            Some("new"),
        ),
        (
            "compare_and_set",
            |f| {
                let swap = |from| f.vault.compare_and_set("app", "TOKEN", Some(from), "new");
                assert!(!swap("old").unwrap());
                assert!(swap("backup").unwrap());
            },
            Some("new"),
        ),
        (
            "delete",
            |f| assert!(f.vault.delete("app", "TOKEN").unwrap()),
            None,
        ),
        (
            "write_marks",
            |f| {
                let marks = f.vault.store().write_marks().unwrap();
                let other = AppSecretVault::open(f.path(), key(KEY)).unwrap();
                assert_eq!(marks, other.store().write_marks().unwrap());
            },
            Some("backup"),
        ),
        (
            "export_to",
            |f| {
                let copy = f.dir.path().join("copy.db");
                f.vault.export_to(&copy).unwrap();
                let copy = AppSecretVault::open(copy, key(KEY)).unwrap();
                assert_eq!(token(&copy).as_deref(), Some("backup"));
            },
            Some("backup"),
        ),
    ];
    for (name, operation, left) in operations {
        let fixture = Fixture::new();
        // The other names of the old file are not in the new one.
        fixture.vault.set("app", "OLD", "old").unwrap();
        let backup = fixture.backup("backup");
        fixture.put(&backup);
        operation(&fixture);
        assert_eq!(fixture.on_disk().as_deref(), left, "{name}");
        assert_eq!(fixture.token().as_deref(), left, "{name}");
    }
}

/// [persist]: a pending `-wal` of the old file stays next to the new one.
#[test]
fn the_wal_of_the_old_file_is_never_applied_to_the_new_one() {
    for (backup_mode, seen) in [("DELETE", true), ("DELETE", false), ("WAL", true)] {
        let case = format!("{backup_mode} {seen}");
        let fixture = Fixture::new();
        let backup = fixture.backup("backup");
        set_journal_mode(&backup, backup_mode);
        // Another process put the vault in WAL mode, and died with this pending.
        let writer = Connection::open(fixture.path()).unwrap();
        writer
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        writer
            .execute("UPDATE app_secrets SET name = 'STOLEN'", [])
            .unwrap();
        writer
            .execute_batch("CREATE TABLE of_the_old_file (a)")
            .unwrap();
        if seen {
            assert_eq!(fixture.token(), None, "renamed in the old file");
        }

        // The premise: SQLite does apply it, when nothing prevents it.
        let mixed = fixture.dir.path().join("mixed.db");
        fs::copy(&backup, &mixed).unwrap();
        fs::copy(
            companion(&fixture.path(), "-wal"),
            companion(&mixed, "-wal"),
        )
        .unwrap();
        let control = AppSecretVault::open(&mixed, key(KEY)).ok();
        assert_ne!(
            control.and_then(|vault| token(&vault)).as_deref(),
            Some("backup"),
            "{case}: the -wal proves nothing"
        );

        fixture.put(&backup);
        assert_eq!(fixture.token().as_deref(), Some("backup"), "{case}");
        fixture.vault.set("app", "TOKEN", "after").unwrap();
        let fresh = Connection::open(fixture.path()).unwrap();
        let (check, tables): (String, i64) = fresh
            .query_row(
                "SELECT (SELECT integrity_check FROM pragma_integrity_check), \
                 (SELECT count(*) FROM sqlite_master WHERE type = 'table')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((check.as_str(), tables), ("ok", 1), "{case}");
        drop(fresh);
        assert_eq!(fixture.on_disk().as_deref(), Some("after"), "{case}");
        drop(writer);
        assert_eq!(fixture.on_disk().as_deref(), Some("after"), "{case}");
    }
}

/// Whose `-wal` it is cannot be known: neither file is touched.
#[test]
fn a_wal_that_may_be_of_either_file_is_refused_and_left_there() {
    let fixture = Fixture::new();
    let backup = fixture.backup("backup");
    set_journal_mode(&backup, "WAL");
    let writer = Connection::open(fixture.path()).unwrap();
    writer
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    writer
        .execute("UPDATE app_secrets SET name = 'STOLEN'", [])
        .unwrap();
    fixture.put(&backup);
    let wal = companion(&fixture.path(), "-wal");
    let before = (fs::read(fixture.path()).unwrap(), fs::read(&wal).unwrap());
    fixture.all_operations_fail();
    let after = (fs::read(fixture.path()).unwrap(), fs::read(&wal).unwrap());
    assert!(before == after);
    fs::remove_file(wal).unwrap();
    assert_eq!(fixture.token().as_deref(), Some("backup"));
}

/// A backup in WAL mode with its own `-wal`, over a vault that had another one.
#[test]
fn a_backup_with_its_own_wal_is_read_with_it() {
    let fixture = Fixture::new();
    set_journal_mode(&fixture.path(), "WAL");
    assert_eq!(fixture.token().as_deref(), Some("old"));
    let source = fixture.backup("before");
    let writer = AppSecretVault::open(&source, key(KEY)).unwrap();
    set_journal_mode(&source, "WAL");
    writer.set("app", "TOKEN", "in the wal").unwrap();
    fs::rename(&source, fixture.path()).unwrap();
    fs::rename(
        companion(&source, "-wal"),
        companion(&fixture.path(), "-wal"),
    )
    .unwrap();
    assert_eq!(fixture.token().as_deref(), Some("in the wal"));
    assert_eq!(fixture.on_disk().as_deref(), Some("in the wal"));
}

#[test]
fn a_file_that_is_not_a_vault_is_refused_as_it_is() {
    let fixture = Fixture::new();
    let make = |name: &str, sql: &str| {
        let path = fixture.dir.path().join(name);
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        path
    };
    let empty = fixture.dir.path().join("empty");
    fs::write(&empty, "").unwrap();
    let text = fixture.dir.path().join("text");
    fs::write(&text, "not a database, but longer than one header").unwrap();
    let cut = fixture.dir.path().join("cut");
    let whole = fs::read(fixture.backup("whole")).unwrap();
    fs::write(&cut, &whole[..whole.len() / 3]).unwrap();
    let files = [
        empty,
        text,
        cut,
        make("other", "CREATE TABLE other (a)"),
        make(
            "columns",
            "CREATE TABLE app_secrets (worker TEXT, name TEXT, nonce BLOB, ciphertext BLOB, \
             created_at INTEGER, PRIMARY KEY (worker, name))",
        ),
        make(
            "no-key",
            "CREATE TABLE app_secrets (worker TEXT, name TEXT, nonce BLOB, ciphertext BLOB, \
             created_at INTEGER, updated_at INTEGER)",
        ),
    ];
    for file in files {
        let bytes = fs::read(&file).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        fixture.put(&file);
        fixture.all_operations_fail();
        assert!(fs::read(fixture.path()).unwrap() == bytes, "{file:?}");
        let mode = fs::metadata(fixture.path()).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o640, "{file:?}");
    }
    // Then a good one, without another start.
    fixture.put(&fixture.backup("good"));
    assert_eq!(fixture.token().as_deref(), Some("good"));
}

#[test]
fn an_absent_file_is_an_error_and_is_not_created() {
    let fixture = Fixture::new();
    let away = fixture.dir.path().join("away.db");
    fs::rename(fixture.path(), &away).unwrap();
    fixture.all_operations_fail();
    let left = fs::read_dir(fixture.dir.path().join("data")).unwrap();
    assert_eq!(left.count(), 0);
    // The same file again, and then another one.
    fixture.put(&away);
    assert_eq!(fixture.token().as_deref(), Some("old"));
    fs::remove_file(fixture.path()).unwrap();
    fixture.all_operations_fail();
    fixture.put(&fixture.backup("backup"));
    assert_eq!(fixture.token().as_deref(), Some("backup"));
}

#[test]
fn the_new_file_is_private_as_after_a_boot() {
    let fixture = Fixture::new();
    let backup = fixture.backup("backup");
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();
    fixture.put(&backup);
    assert_eq!(fixture.token().as_deref(), Some("backup"));
    let mode = fs::metadata(fixture.path()).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

/// [identity]
#[test]
fn a_link_out_of_the_directory_is_refused() {
    let fixture = Fixture::new();
    let backup = fixture.backup("elsewhere");
    let bytes = fs::read(&backup).unwrap();
    fs::remove_file(fixture.path()).unwrap();
    symlink(&backup, fixture.path()).unwrap();
    fixture.all_operations_fail();
    assert!(fs::read(&backup).unwrap() == bytes);
    fs::remove_file(fixture.path()).unwrap();
    fs::create_dir(fixture.path()).unwrap();
    fixture.all_operations_fail();
    fs::remove_dir(fixture.path()).unwrap();
    // One that stays inside is what a boot would open too.
    let inside = fixture.dir.path().join("data/inside.db");
    fs::rename(fixture.backup("inside"), &inside).unwrap();
    symlink(&inside, fixture.path()).unwrap();
    assert_eq!(fixture.token().as_deref(), Some("inside"));
}

/// An unfinished transaction next to the new file would be undone in it.
#[test]
fn a_journal_left_next_to_the_new_file_is_refused() {
    let fixture = Fixture::new();
    let backup = fixture.backup("backup");
    let journal = companion(&fixture.path(), "-journal");
    fixture.put(&backup);
    fs::write(&journal, "left by a dead process").unwrap();
    assert_eq!(fixture.token(), None);
    assert!(journal.exists());
    // One that ended has a header of zeros.
    fs::write(&journal, [0; 512]).unwrap();
    assert_eq!(fixture.token().as_deref(), Some("backup"));
}

#[test]
fn a_backup_written_into_the_same_file_goes_on_working() {
    let fixture = Fixture::new();
    let backup = fixture.backup("backup");
    let before = fs::metadata(fixture.path()).unwrap().ino();
    fs::write(fixture.path(), fs::read(backup).unwrap()).unwrap();
    assert_eq!(fs::metadata(fixture.path()).unwrap().ino(), before);
    assert_eq!(fixture.token().as_deref(), Some("backup"));
    fixture.vault.set("app", "TOKEN", "new").unwrap();
    assert_eq!(fixture.on_disk().as_deref(), Some("new"));
}

#[test]
fn a_backup_of_another_key_fails_closed() {
    let fixture = Fixture::new();
    fixture.put(&fixture.backup_with("backup", 9));
    assert_eq!(fixture.token(), None);
    let refused = fixture
        .vault
        .compare_and_set("app", "TOKEN", Some("backup"), "new");
    assert_eq!(refused.unwrap_err().code, "SECRETS_DECRYPT_FAILED");
    let other = AppSecretVault::open(fixture.path(), key(9)).unwrap();
    assert_eq!(token(&other).as_deref(), Some("backup"));
}

/// [E3]: the comparison was made in the old file, so nothing is written to the
/// new one. In WAL mode SQLite does not notice the replacement by itself.
#[test]
fn a_file_put_in_place_between_the_comparison_and_the_write_is_not_written() {
    for mode in ["DELETE", "WAL"] {
        let fixture = Fixture::new();
        set_journal_mode(&fixture.path(), mode);
        assert_eq!(fixture.token().as_deref(), Some("old"));
        let (backup, path) = (fixture.backup("backup"), fixture.path());
        CAS_WINDOW_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || fs::rename(backup, path).unwrap()));
        });
        let swapped = fixture
            .vault
            .compare_and_set("app", "TOKEN", Some("old"), "renewed");
        assert_eq!(swapped.unwrap_err().code, "STORE_ERROR", "{mode}");
        assert_eq!(fixture.token().as_deref(), Some("backup"), "{mode}");
        assert_eq!(fixture.on_disk().as_deref(), Some("backup"), "{mode}");
        let again = fixture
            .vault
            .compare_and_set("app", "TOKEN", Some("backup"), "renewed");
        assert!(again.unwrap(), "{mode}");
        assert_eq!(fixture.on_disk().as_deref(), Some("renewed"), "{mode}");
    }
}

/// [lifetime]: the old connection is closed.
#[cfg(target_os = "linux")]
#[test]
fn a_hundred_replacements_leave_no_descriptor() {
    let fixture = Fixture::new();
    let root = fixture.dir.path().to_owned();
    let open = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter(|target| target.starts_with(&root))
            .count()
    };
    let before = open();
    assert!(before > 0);
    for turn in 0..100 {
        let value = turn.to_string();
        let backup = fixture.backup(&value);
        set_journal_mode(&backup, if turn % 2 == 0 { "WAL" } else { "DELETE" });
        fixture.put(&backup);
        assert_eq!(fixture.token(), Some(value));
    }
    assert_eq!(open(), before);
}

/// [concurrency]: visits and changes during the replacements.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_during_the_replacements_see_one_file_or_the_other() {
    let fixture = Fixture::new();
    let end = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let (vault, end) = (Arc::clone(&fixture.vault), Arc::clone(&end));
        readers.push(tokio::spawn(async move {
            let mut reads = 0;
            while !end.load(Ordering::SeqCst) {
                // None: a second replacement during the first one.
                if let Some(value) = vault.resolve_secret("app", "TOKEN").await {
                    assert!(value == "old" || value.starts_with("file-"), "{value}");
                    reads += 1;
                }
            }
            reads
        }));
    }
    let (vault, stop) = (Arc::clone(&fixture.vault), Arc::clone(&end));
    let writer = std::thread::spawn(move || {
        let mut written = 0;
        while !stop.load(Ordering::SeqCst) {
            // Refused when it meets a replacement; never anything else.
            match vault.set("app", "OTHER", "x") {
                Ok(()) => written += 1,
                Err(error) => assert_eq!(error.code, "STORE_ERROR"),
            }
        }
        written
    });
    for turn in 0..40 {
        let backup = fixture.backup(&format!("file-{turn}"));
        fixture.put(&backup);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    end.store(true, Ordering::SeqCst);
    for reader in readers {
        assert!(reader.await.unwrap() > 0);
    }
    assert!(writer.join().unwrap() > 0);
    assert_eq!(fixture.token().as_deref(), Some("file-39"));
    assert_eq!(fixture.on_disk().as_deref(), Some("file-39"));
}
