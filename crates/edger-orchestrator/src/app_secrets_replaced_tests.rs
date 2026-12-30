//! EDG-147: the file of the vault replaced while it is open.

use super::*;
use crate::state_file::companion;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

    /// Why the last operation did not use the file at the path.
    fn refusal(&self) -> String {
        let slot = self.vault.store().slot.lock().unwrap();
        slot.file.as_ref().unwrap().refusal().to_owned()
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

/// The names, the inodes and the contents of the directory of the vault.
fn directory(fixture: &Fixture) -> Vec<(std::ffi::OsString, u64, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(fixture.dir.path().join("data"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let ino = entry.metadata().unwrap().ino();
            (entry.file_name(), ino, fs::read(entry.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// A vault in WAL mode, as only somebody else makes it, with "pending" in the
/// `-wal` alone. The answer keeps it there.
fn pending_in_the_wal(fixture: &Fixture) -> Connection {
    let writer = Connection::open(fixture.path()).unwrap();
    writer
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    fixture.vault.set("app", "TOKEN", "pending").unwrap();
    assert_eq!(fixture.token().as_deref(), Some("pending"));
    writer
}

/// [persist], [boundary]: refused as it is, by every operation and by the end of
/// the last connection. The reason says what to do.
#[test]
fn a_file_that_may_need_another_one_is_refused_and_nothing_is_touched() {
    type Case = (&'static str, fn(&Fixture, &Path), &'static str);
    let cases: [Case; 5] = [
        (
            "wal mode",
            |_, new| set_journal_mode(new, "WAL"),
            "WAL mode",
        ),
        (
            "wal, one byte",
            |f, _| fs::write(companion(&f.path(), "-wal"), "x").unwrap(),
            "a -wal next",
        ),
        (
            "empty wal in use",
            |f, _| {
                fs::write(companion(&f.path(), "-wal"), "").unwrap();
                fs::write(companion(&f.path(), "-shm"), "x").unwrap();
            },
            "a -wal next",
        ),
        (
            "journal, one byte",
            |f, _| fs::write(companion(&f.path(), "-journal"), "x").unwrap(),
            "a -journal next",
        ),
        (
            "ended journal",
            |f, _| fs::write(companion(&f.path(), "-journal"), [0; 512]).unwrap(),
            "a -journal next",
        ),
    ];
    for (name, prepare, reason) in cases {
        let fixture = Fixture::new();
        let backup = fixture.backup("backup");
        // Before the companions: the vault is still in its old file, unused.
        let away = fixture.dir.path().join("away.db");
        fs::rename(fixture.path(), &away).unwrap();
        prepare(&fixture, &backup);
        fixture.put(&backup);
        let before = directory(&fixture);
        fixture.all_operations_fail();
        let refusal = fixture.refusal();
        assert!(refusal.contains(reason), "{name}: {refusal}");
        assert!(refusal.contains("VACUUM INTO"), "{name}: {refusal}");
        assert!(directory(&fixture) == before, "{name}");

        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(companion(&fixture.path(), suffix));
        }
        if name != "wal mode" {
            assert_eq!(fixture.token().as_deref(), Some("backup"), "{name}");
        }
        fixture.put(&fixture.backup("good"));
        assert_eq!(fixture.token().as_deref(), Some("good"), "{name}");
    }
}

/// F1: the same vault in another file, with its own `-wal` pending. Nobody can
/// tell that it is its own, and it is still there for who can.
#[test]
fn a_vault_copied_over_itself_keeps_its_pending_wal() {
    for mode in ["WAL", "DELETE"] {
        let fixture = Fixture::new();
        let writer = pending_in_the_wal(&fixture);
        let (away, copy) = (
            fixture.dir.path().join("away.db"),
            fixture.dir.path().join("copy.db"),
        );
        if mode == "WAL" {
            fs::copy(fixture.path(), &copy).unwrap();
        } else {
            fs::rename(fixture.backup("backup"), &copy).unwrap();
        }
        fs::rename(fixture.path(), &away).unwrap();
        fixture.put(&copy);
        let before = directory(&fixture);
        assert!(before.iter().any(|(name, _, bytes)| {
            name.to_str() == Some("vault.db-wal") && !bytes.is_empty()
        }));
        fixture.all_operations_fail();
        assert!(directory(&fixture) == before, "{mode}");

        // The file that left comes back, and is whole.
        fixture.put(&away);
        assert_eq!(fixture.token().as_deref(), Some("pending"), "{mode}");

        // The end of every connection, with the other file in place again.
        fs::rename(fixture.path(), &away).unwrap();
        fs::copy(&away, &copy).unwrap();
        fixture.put(&copy);
        fixture.all_operations_fail();
        let before = directory(&fixture);
        let Fixture { dir, vault } = fixture;
        drop(vault);
        drop(writer);
        let fixture = Fixture {
            dir,
            vault: Arc::new(AppSecretVault::unavailable()),
        };
        assert!(directory(&fixture) == before, "{mode}: at the close");
    }
}

/// F1: the file first and its `-wal` later. No change is accepted in between.
#[test]
fn a_backup_in_wal_mode_moved_in_two_steps_is_refused_at_both() {
    let fixture = Fixture::new();
    let source = fixture.backup("before");
    let writer = AppSecretVault::open(&source, key(KEY)).unwrap();
    set_journal_mode(&source, "WAL");
    writer.set("app", "TOKEN", "in the wal").unwrap();
    fixture.put(&source);
    fixture.all_operations_fail();
    let wal = companion(&fixture.path(), "-wal");
    fs::rename(companion(&source, "-wal"), &wal).unwrap();
    let before = directory(&fixture);
    fixture.all_operations_fail();
    assert!(directory(&fixture) == before);
    assert_eq!(fixture.on_disk().as_deref(), Some("in the wal"));
}

/// [boundary]
#[test]
fn an_empty_companion_does_not_refuse_a_file() {
    for suffix in ["-wal", "-journal"] {
        let fixture = Fixture::new();
        fixture.put(&fixture.backup("backup"));
        fs::write(companion(&fixture.path(), suffix), "").unwrap();
        assert_eq!(fixture.token().as_deref(), Some("backup"), "{suffix}");
        fixture.vault.set("app", "TOKEN", "after").unwrap();
        assert_eq!(fixture.on_disk().as_deref(), Some("after"), "{suffix}");
        assert_eq!(fixture.token().as_deref(), Some("after"), "{suffix}");
    }
}

/// A vault that somebody put in WAL mode and nobody replaced: as before EDG-147.
#[test]
fn a_vault_in_wal_mode_that_stays_in_place_goes_on_in_it() {
    let fixture = Fixture::new();
    let writer = pending_in_the_wal(&fixture);
    let inodes = || -> Vec<_> {
        let files = directory(&fixture).into_iter();
        files.map(|(name, ino, _)| (name, ino)).collect()
    };
    let before = inodes();
    assert_eq!(before.len(), 3);
    for turn in 0..20 {
        let value = turn.to_string();
        fixture.vault.set("app", "TOKEN", &value).unwrap();
        assert_eq!(fixture.token(), Some(value));
    }
    fixture.vault.delete("app", "NONE").unwrap();
    assert_eq!(inodes(), before);
    let mode: String = writer
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    assert_eq!(fixture.on_disk().as_deref(), Some("19"));
}

/// [concurrency]: a refusal closes no descriptor of a file in use, which would
/// release the POSIX locks of its connection.
#[cfg(target_os = "linux")]
#[test]
fn a_refusal_keeps_the_locks_of_the_connection_in_use() {
    let fixture = Fixture::new();
    set_journal_mode(&fixture.path(), "WAL");
    assert_eq!(fixture.token().as_deref(), Some("old"));
    // By descriptor: `/proc/locks` is of the whole machine and changes while it
    // is read.
    let locks = || -> std::collections::BTreeSet<String> {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter(|fd| {
                fs::read_link(fd.path()).is_ok_and(|file| file.starts_with(fixture.dir.path()))
            })
            .filter_map(|fd| {
                fs::read_to_string(Path::new("/proc/self/fdinfo").join(fd.file_name())).ok()
            })
            .flat_map(|info| {
                let locks = info.lines().filter(|line| line.contains("POSIX"));
                locks.map(str::to_owned).collect::<Vec<_>>()
            })
            .collect()
    };
    let before = locks();
    for suffix in ["", "-shm"] {
        let ino = fs::metadata(companion(&fixture.path(), suffix))
            .unwrap()
            .ino();
        let of_file = format!(":{ino} ");
        assert!(
            before.iter().any(|lock| lock.contains(&of_file)),
            "{suffix}: {before:?}"
        );
    }
    fs::rename(fixture.path(), fixture.dir.path().join("away.db")).unwrap();
    fixture.put(&fixture.backup("backup"));
    fixture.all_operations_fail();
    assert!(fixture.refusal().contains("-wal"));
    assert_eq!(locks(), before);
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
        if mode == "WAL" {
            // Left by the previous file.
            assert_eq!(fixture.token(), None);
            for suffix in ["-wal", "-shm"] {
                fs::remove_file(companion(&fixture.path(), suffix)).unwrap();
            }
        }
        assert_eq!(fixture.token().as_deref(), Some("backup"), "{mode}");
        assert_eq!(fixture.on_disk().as_deref(), Some("backup"), "{mode}");
        let again = fixture
            .vault
            .compare_and_set("app", "TOKEN", Some("backup"), "renewed");
        assert!(again.unwrap(), "{mode}");
        assert_eq!(fixture.on_disk().as_deref(), Some("renewed"), "{mode}");
    }
}

/// [lifetime]: the old connection is closed, and so is what was refused.
#[cfg(target_os = "linux")]
#[test]
fn a_hundred_replacements_or_refusals_leave_no_descriptor() {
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
        fixture.put(&fixture.backup(&value));
        assert_eq!(fixture.token(), Some(value));
    }
    assert_eq!(open(), before);
    let journal = companion(&fixture.path(), "-journal");
    for mode in ["DELETE", "WAL"] {
        let backup = fixture.backup("refused");
        set_journal_mode(&backup, mode);
        fixture.put(&backup);
        fs::write(&journal, "x").unwrap();
        for _ in 0..100 {
            assert_eq!(fixture.token(), None);
        }
        assert_eq!(open(), before);
        fs::remove_file(&journal).unwrap();
    }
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
                if let Some(value) = vault.resolve_secret("app", "TOKEN").await.unwrap() {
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
