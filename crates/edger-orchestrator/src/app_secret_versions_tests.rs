//! The versions of a secret in the vault (EDG-66), with files of an older EdgeR too.

use std::collections::BTreeSet;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use zeroize::Zeroizing;

use crate::app_secret_versions::MAX_SECRET_VERSIONS;
use crate::app_secrets::{decrypt, encrypt, AppSecretVault, KEY_LEN};
use edger_core::{AppSecretResolver, SecretProvider, SecretProviderError, SecretReference};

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
    vault
        .resolve_secret_version("app", "KEY", version)
        .await
        .unwrap()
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

/// An external vault with the versions 1 and 2 of the key `db`, for `app` only, and
/// how many times it was asked.
#[derive(Default)]
struct External {
    asked: std::sync::atomic::AtomicUsize,
    away: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl SecretProvider for External {
    async fn read(
        &self,
        worker: &str,
        reference: &SecretReference,
    ) -> Result<String, SecretProviderError> {
        use std::sync::atomic::Ordering::SeqCst;
        self.asked.fetch_add(1, SeqCst);
        if self.away.load(SeqCst) {
            return Err(SecretProviderError::Unavailable);
        }
        match (worker, reference.key.as_str(), reference.version) {
            ("app", "db", version @ 1..=2) => Ok(format!("external-value-{version}")),
            _ => Err(SecretProviderError::Missing),
        }
    }

    async fn newest(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<SecretReference, SecretProviderError> {
        unreachable!("only the routes ask it")
    }
}

fn reference(version: u32) -> SecretReference {
    SecretReference {
        key: "db".to_owned(),
        field: "password".to_owned(),
        version,
    }
}

#[tokio::test]
async fn a_version_may_be_a_reference_and_the_rest_works_as_for_a_value() {
    use std::sync::atomic::Ordering::SeqCst;
    let fixture = Fixture::new();
    let vault = fixture.vault();
    let external = std::sync::Arc::new(External::default());
    vault.set_provider(external.clone());
    let none = BTreeSet::new();
    vault.write("app", "KEY", "kept here", &none).unwrap();
    let bind =
        |version, instead_of| vault.bind("app", "KEY", &reference(version), instead_of, &none);
    assert_eq!(bind(1, None).unwrap(), (2, true));
    // The same one again is no change.
    assert_eq!(bind(1, None).unwrap(), (2, false));
    assert_eq!(bind(2, Some(2)).unwrap(), (3, true));
    let in_use = || async { vault.resolve_secret("app", "KEY").await };
    assert_eq!(in_use().await.unwrap().unwrap(), "external-value-2");
    assert_eq!(value(&vault, 2).await.unwrap(), "external-value-1");
    let asked = external.asked.load(SeqCst);
    assert_eq!(value(&vault, 1).await.unwrap(), "kept here");
    assert_eq!(
        external.asked.load(SeqCst),
        asked,
        "a value kept here asks nobody"
    );
    // Who does not ask the external vault has no value, and never the reference.
    assert!(vault.get("app", "KEY").is_none());

    // The list says where, for each version.
    let listed = vault.list("app").unwrap().remove(0);
    assert_eq!(listed.reference, Some(reference(2)));
    let of_each: Vec<_> = listed.versions.into_iter().map(|it| it.reference).collect();
    assert_eq!(of_each, [Some(reference(2)), Some(reference(1)), None]);

    // Somebody wrote in between.
    let refused = bind(1, Some(2)).unwrap_err();
    assert_eq!(refused.code, "SECRET_CHANGED");
    assert_eq!(numbers(&vault), (3, vec![3, 2, 1]));

    // Back to a reference, and to a value.
    assert_eq!(vault.restore("app", "KEY", 2, &none).unwrap(), Some(4));
    assert_eq!(in_use().await.unwrap().unwrap(), "external-value-1");
    assert_eq!(vault.restore("app", "KEY", 1, &none).unwrap(), Some(5));
    assert_eq!(in_use().await.unwrap().unwrap(), "kept here");
    assert_eq!(vault.list("app").unwrap()[0].reference, None);
}

#[tokio::test]
async fn a_reference_without_its_value_is_an_error_and_never_an_absent_secret() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    let none = BTreeSet::new();
    vault
        .bind("app", "KEY", &reference(1), None, &none)
        .unwrap();
    let in_use = || async { vault.resolve_secret("app", "KEY").await };
    // Nobody configured the external vault in this start.
    assert_eq!(in_use().await, Err(SecretProviderError::Unavailable));
    let external = std::sync::Arc::new(External::default());
    vault.set_provider(external.clone());
    assert!(in_use().await.is_ok());
    external
        .away
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(in_use().await, Err(SecretProviderError::Unavailable));
    external
        .away
        .store(false, std::sync::atomic::Ordering::SeqCst);
    vault
        .bind("app", "KEY", &reference(9), None, &none)
        .unwrap();
    assert_eq!(in_use().await, Err(SecretProviderError::Missing));
    // The folder is the one of the app that asks.
    vault
        .bind("app2", "KEY", &reference(1), None, &none)
        .unwrap();
    let other = vault.resolve_secret("app2", "KEY").await;
    assert_eq!(other, Err(SecretProviderError::Missing));
}

/// The previous release decrypts with the name alone: it must fail, and not give the
/// text of the reference to the app.
#[test]
fn an_older_edger_does_not_take_a_reference_for_a_value() {
    let fixture = Fixture::new();
    let vault = fixture.vault();
    vault
        .bind("app", "KEY", &reference(1), None, &BTreeSet::new())
        .unwrap();
    let rows = |sql: &str| -> (Vec<u8>, Vec<u8>) {
        let row = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?));
        fixture.sql().query_row(sql, [], row).unwrap()
    };
    let (nonce, sealed) = rows("SELECT nonce, ciphertext FROM app_secrets");
    assert!(decrypt(&key(1), "app", "KEY", &nonce, &sealed).is_err());
    let (nonce, sealed) = rows("SELECT nonce, ciphertext FROM app_secret_versions");
    assert!(decrypt(&key(1), "app", "KEY\u{0}1", &nonce, &sealed).is_err());
    // And that release goes on writing over it.
    fixture.old_write("KEY", "of the older one");
    assert_eq!(
        vault.get("app", "KEY").unwrap().as_str(),
        "of the older one"
    );
    assert_eq!(numbers(&vault), (2, vec![2, 1]));
}
