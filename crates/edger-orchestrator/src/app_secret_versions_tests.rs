//! The versions of a secret in the vault (EDG-66), with files of an older EdgeR too.

use std::collections::BTreeSet;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use zeroize::Zeroizing;

use crate::app_secret_versions::MAX_SECRET_VERSIONS;
use crate::app_secrets::{encrypt, AppSecretVault, KEY_LEN};
use edger_core::AppSecretResolver;

struct Fixture {
    dir: tempfile::TempDir,
}

fn key(byte: u8) -> Zeroizing<[u8; KEY_LEN]> {
    Zeroizing::new([byte; KEY_LEN])
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("app-secrets.db")
    }

    fn vault(&self) -> AppSecretVault {
        AppSecretVault::open(self.path(), key(1)).unwrap()
    }

    fn sql(&self) -> Connection {
        Connection::open(self.path()).unwrap()
    }

    /// What an EdgeR from before the versions does with a write.
    fn old_write(&self, name: &str, value: &str) {
        let (nonce, ciphertext) = encrypt(&key(1), "app", name, value).unwrap();
        self.sql()
            .execute(
                "INSERT INTO app_secrets VALUES ('app', ?1, ?2, ?3, 10, 20) \
                 ON CONFLICT (worker, name) DO UPDATE SET \
                     nonce = excluded.nonce, ciphertext = excluded.ciphertext",
                params![name, &nonce[..], ciphertext],
            )
            .unwrap();
    }
}

async fn value(vault: &AppSecretVault, version: u32) -> Option<String> {
    vault.resolve_secret_version("app", "KEY", version).await
}

/// The version in use, and the ones that can be asked for.
fn numbers(vault: &AppSecretVault) -> (u32, Vec<u32>) {
    let secrets = vault.list("app").unwrap();
    let [secret] = secrets.as_slice() else {
        panic!("{secrets:?}");
    };
    let versions = secret.versions.iter().map(|it| it.version).collect();
    (secret.version, versions)
}

#[tokio::test]
async fn a_number_has_one_value_through_writes_and_starts() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    let none = BTreeSet::new();
    assert_eq!(vault.write("app", "KEY", "one", &none).unwrap(), 1);
    assert_eq!(vault.write("app", "KEY", "two", &none).unwrap(), 2);
    // Another secret, and the same name of another app, count by themselves.
    assert_eq!(vault.write("app2", "KEY", "x", &none).unwrap(), 1);
    drop(vault);

    let vault = fixture.vault();
    assert_eq!(numbers(&vault), (2, vec![2, 1]));
    assert_eq!(value(&vault, 1).await.as_deref(), Some("one"));
    assert_eq!(value(&vault, 2).await.as_deref(), Some("two"));
    assert_eq!(value(&vault, 3).await, None);
    assert_eq!(vault.get("app", "KEY").unwrap().as_str(), "two");
}

#[tokio::test]
async fn restoring_puts_an_old_value_in_use_under_a_new_number() {
    let vault = Fixture::new();
    let vault = vault.vault();
    let none = BTreeSet::new();
    for value in ["one", "two"] {
        vault.set("app", "KEY", value).unwrap();
    }
    assert_eq!(vault.restore("app", "KEY", 1, &none).unwrap(), Some(3));
    assert_eq!(vault.get("app", "KEY").unwrap().as_str(), "one");
    assert_eq!(value(&vault, 2).await.as_deref(), Some("two"));
    // The one in use is not written again, and what is not there changes nothing.
    assert_eq!(vault.restore("app", "KEY", 3, &none).unwrap(), Some(3));
    assert_eq!(vault.restore("app", "KEY", 9, &none).unwrap(), None);
    assert_eq!(vault.restore("app", "OTHER", 1, &none).unwrap(), None);
    assert_eq!(numbers(&vault), (3, vec![3, 2, 1]));
}

#[tokio::test]
async fn a_value_of_an_older_edger_has_the_number_that_it_keeps() {
    let fixture = Fixture::new();
    drop(fixture.vault());
    fixture.old_write("KEY", "old");
    let vault = fixture.vault();
    assert_eq!(numbers(&vault), (1, vec![1]));
    assert_eq!(value(&vault, 1).await.as_deref(), Some("old"));
    assert_eq!(value(&vault, 2).await, None);

    vault.set("app", "KEY", "new").unwrap();
    assert_eq!(numbers(&vault), (2, vec![2, 1]));
    assert_eq!(value(&vault, 1).await.as_deref(), Some("old"));

    // Back to the older one, which writes, and forward again.
    fixture.old_write("KEY", "old again");
    assert_eq!(numbers(&vault), (3, vec![3, 2, 1]));
    assert_eq!(
        vault.restore("app", "KEY", 2, &BTreeSet::new()).unwrap(),
        Some(4)
    );
    assert_eq!(value(&vault, 3).await.as_deref(), Some("old again"));
    assert_eq!(value(&vault, 4).await.as_deref(), Some("new"));
}

#[tokio::test]
async fn a_removed_secret_leaves_no_value_and_never_repeats_a_number() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    vault.set("app", "KEY", "one").unwrap();
    vault.set("app", "KEY", "two").unwrap();
    assert!(vault.delete("app", "KEY").unwrap());
    assert!(!vault.delete("app", "KEY").unwrap());
    assert!(vault.list("app").unwrap().is_empty());
    let with_value = "SELECT COUNT(*) FROM app_secret_versions \
                      WHERE nonce IS NOT NULL OR ciphertext IS NOT NULL";
    let left: i64 = fixture
        .sql()
        .query_row(with_value, [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);

    let version = vault.write("app", "KEY", "three", &BTreeSet::new());
    assert_eq!(version.unwrap(), 3);
    assert_eq!(numbers(&vault), (3, vec![3]));
    for gone in [1, 2] {
        assert_eq!(value(&vault, gone).await, None, "{gone}");
    }

    // The same for the value of an older EdgeR, which had only a next number.
    fixture.old_write("KEY", "four");
    assert!(vault.delete("app", "KEY").unwrap());
    let version = vault.write("app", "KEY", "five", &BTreeSet::new());
    assert_eq!(version.unwrap(), 5);
}

#[tokio::test]
async fn the_oldest_versions_leave_but_not_the_ones_that_an_app_asks_for() {
    let vault = Fixture::new();
    let vault = vault.vault();
    let keep = BTreeSet::from([2]);
    let writes = MAX_SECRET_VERSIONS as u32 + 5;
    for write in 1..=writes {
        vault
            .write("app", "KEY", &format!("value {write}"), &keep)
            .unwrap();
    }
    let (in_use, versions) = numbers(&vault);
    assert_eq!(in_use, writes);
    let mut expected: Vec<u32> = (6..=writes).rev().collect();
    expected.push(2);
    assert_eq!(versions, expected);
    assert_eq!(value(&vault, 2).await.as_deref(), Some("value 2"));
    assert_eq!(value(&vault, 5).await, None);
}

#[tokio::test]
async fn the_value_of_one_number_does_not_pass_for_another() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    for value in ["one", "two", "three"] {
        vault.set("app", "KEY", value).unwrap();
    }
    fixture
        .sql()
        .execute_batch(
            "UPDATE app_secret_versions SET (nonce, ciphertext) = \
                 (SELECT nonce, ciphertext FROM app_secret_versions WHERE version = 1) \
             WHERE version = 2",
        )
        .unwrap();
    assert_eq!(value(&vault, 1).await.as_deref(), Some("one"));
    assert_eq!(value(&vault, 2).await, None);
}

#[tokio::test]
async fn a_value_of_another_master_key_only_leaves_its_number() {
    let fixture = Fixture::new();
    drop(fixture.vault());
    fixture.old_write("KEY", "old");
    let vault = AppSecretVault::open(fixture.path(), key(2)).unwrap();
    assert_eq!(
        vault.write("app", "KEY", "new", &BTreeSet::new()).unwrap(),
        2
    );
    assert_eq!(numbers(&vault), (2, vec![2]));
    assert_eq!(value(&vault, 1).await, None);
}

#[tokio::test]
async fn a_vault_from_before_the_versions_can_take_the_place_of_the_file() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    vault.set("app", "KEY", "one").unwrap();
    let copy = fixture.dir.path().join("copy.db");
    vault.export_to(&copy).unwrap();
    Connection::open(&copy)
        .unwrap()
        .execute_batch("DROP TABLE app_secret_versions")
        .unwrap();
    std::fs::rename(&copy, fixture.path()).unwrap();
    assert_eq!(numbers(&vault), (1, vec![1]));
    vault.set("app", "KEY", "two").unwrap();
    assert_eq!(numbers(&vault), (2, vec![2, 1]));
    assert_eq!(value(&vault, 1).await.as_deref(), Some("one"));
}

#[tokio::test]
async fn a_compared_write_has_a_number_too() {
    let vault = Fixture::new();
    let vault = vault.vault();
    assert!(vault.compare_and_set("app", "KEY", None, "one").unwrap());
    assert!(!vault
        .compare_and_set("app", "KEY", Some("x"), "two")
        .unwrap());
    assert!(vault
        .compare_and_set("app", "KEY", Some("one"), "two")
        .unwrap());
    assert_eq!(numbers(&vault), (2, vec![2, 1]));
    assert_eq!(value(&vault, 1).await.as_deref(), Some("one"));
}
