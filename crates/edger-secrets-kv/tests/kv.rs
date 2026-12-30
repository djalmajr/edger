//! The client against a server that answers as the KV v2 engine does (EDG-69). The
//! real OpenBao is in `crates/edger-orchestrator/tests/external_secrets.rs`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use edger_core::{SecretProvider, SecretProviderError, SecretReference};
use edger_secrets_kv::{KvAuth, KvConfig, KvConfigError, KvSecrets};
use serde_json::{json, Value};

type Answers = dyn Fn(&str, &str) -> (u16, Value) + Send + Sync;

/// Each request: the method, the path as it arrived, and the token.
#[derive(Clone)]
struct Fake {
    seen: Arc<Mutex<Vec<(String, String, String)>>>,
    answers: Arc<Answers>,
}

async fn answer(
    State(fake): State<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let token = headers.get("x-vault-token").map(|t| t.to_str().unwrap());
    let (path, token) = (uri.to_string(), token.unwrap_or_default().to_owned());
    let (status, body) = (fake.answers)(&path, &token);
    fake.seen
        .lock()
        .unwrap()
        .push((method.to_string(), path, token));
    if status == 0 {
        std::future::pending::<()>().await;
    }
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

impl Fake {
    async fn start(
        answers: impl Fn(&str, &str) -> (u16, Value) + Send + Sync + 'static,
    ) -> (Self, String) {
        let fake = Self {
            seen: Arc::default(),
            answers: Arc::new(answers),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(answer)
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (fake, address)
    }

    fn paths(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, path, _)| path.clone())
            .collect()
    }
}

/// A file that goes away with the test.
struct Secret(PathBuf);

impl Secret {
    fn new(name: &str, text: &str) -> Self {
        let path = std::env::temp_dir().join(format!("edger-kv-{}-{name}", std::process::id()));
        std::fs::write(&path, text).unwrap();
        Self(path)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn config(address: &str, auth: KvAuth) -> KvConfig {
    KvConfig {
        address: address.to_owned(),
        namespace: None,
        mount: "secret".to_owned(),
        prefix: "edger/apps".to_owned(),
        auth,
        ca_pem: None,
        timeout: Duration::from_millis(1500),
        allow_http: false,
    }
}

fn entry(version: u32, data: Value) -> (u16, Value) {
    (
        200,
        json!({"data": {"data": data, "metadata": {"version": version}}}),
    )
}

fn reference(key: &str, version: u32) -> SecretReference {
    SecretReference {
        key: key.to_owned(),
        field: "password".to_owned(),
        version,
    }
}

static REGISTERED: Mutex<Vec<String>> = Mutex::new(Vec::new());
fn register(value: &str) {
    REGISTERED.lock().unwrap().push(value.to_owned());
}

#[tokio::test]
async fn a_value_is_read_from_the_folder_of_the_app_in_its_version_and_kept() {
    let (fake, address) = Fake::start(|_, _| entry(3, json!({"password": "value-of-three"}))).await;
    let file = Secret::new("folder", "token-of-a-file\n");
    let kv = KvSecrets::new(
        config(&address, KvAuth::TokenFile(file.0.clone())),
        register,
    )
    .unwrap();
    let wanted = reference("db/main", 3);
    for _ in 0..3 {
        assert_eq!(kv.read("shop", &wanted).await.unwrap(), "value-of-three");
    }
    assert_eq!(
        kv.read("@team/shop", &wanted).await.unwrap(),
        "value-of-three"
    );
    let seen = fake.seen.lock().unwrap().clone();
    let get = |path: &str| {
        (
            "GET".to_owned(),
            path.to_owned(),
            "token-of-a-file".to_owned(),
        )
    };
    assert_eq!(
        seen,
        [
            get("/v1/secret/data/edger/apps/shop/db/main?version=3"),
            get("/v1/secret/data/edger/apps/@team/shop/db/main?version=3"),
        ]
    );
    let registered = REGISTERED.lock().unwrap();
    for text in ["token-of-a-file", "value-of-three"] {
        assert!(
            registered.iter().any(|known| known == text),
            "{text} is known"
        );
    }
}

#[tokio::test]
async fn no_key_and_no_worker_reaches_another_folder() {
    let (fake, address) = Fake::start(|_, _| entry(1, json!({"password": "x"}))).await;
    let file = Secret::new("escape", "token");
    let kv = KvSecrets::new(config(&address, KvAuth::TokenFile(file.0.clone())), |_| {}).unwrap();
    for key in [
        "../other/db",
        "a/../../other",
        "..",
        "/etc",
        "a//b",
        "a%2f..%2fb",
    ] {
        assert_eq!(
            kv.read("shop", &reference(key, 1)).await,
            Err(SecretProviderError::Missing)
        );
        assert_eq!(
            kv.newest("shop", key, "password").await,
            Err(SecretProviderError::Missing)
        );
    }
    for worker in [
        "..",
        ".",
        "",
        "a/..",
        "../b",
        "a/b",
        "@team",
        "@team/a/b",
        "@team/..",
    ] {
        assert_eq!(
            kv.read(worker, &reference("db", 1)).await,
            Err(SecretProviderError::Missing)
        );
    }
    assert_eq!(fake.paths(), [""; 0], "nothing was asked");
    // What is odd in a name is encoded, never a separator.
    kv.read("a?b#c%2f..", &reference("db", 1)).await.unwrap();
    assert_eq!(
        fake.paths(),
        ["/v1/secret/data/edger/apps/a%3Fb%23c%252f../db?version=1"]
    );
}

#[tokio::test]
async fn the_newest_version_is_the_one_that_the_vault_says() {
    let (fake, address) = Fake::start(|path, _| match path.contains("empty") {
        true => entry(2, json!({"other": "x"})),
        false => entry(7, json!({"password": "new"})),
    })
    .await;
    let file = Secret::new("newest", "token");
    let kv = KvSecrets::new(config(&address, KvAuth::TokenFile(file.0.clone())), |_| {}).unwrap();
    let newest = kv.newest("shop", "db", "password").await.unwrap();
    assert_eq!(newest, reference("db", 7));
    assert_eq!(kv.read("shop", &newest).await.unwrap(), "new");
    assert_eq!(fake.paths().len(), 1, "the value came with the version");
    let without_the_field = kv.newest("shop", "empty", "password").await;
    assert_eq!(without_the_field, Err(SecretProviderError::Missing));
}

#[tokio::test]
async fn what_the_vault_does_not_have_is_missing_and_what_it_does_not_say_is_unavailable() {
    use SecretProviderError::{Missing, Unavailable};
    let long = "v".repeat(16 * 1024 + 1);
    let cases: Vec<(&str, (u16, Value), _, usize)> = vec![
        (
            "deleted",
            (404, json!({"data": {"data": null}})),
            Missing,
            1,
        ),
        // Once more, with the token of the file read again.
        (
            "denied",
            (403, json!({"errors": ["1 error: permission denied"]})),
            Missing,
            2,
        ),
        ("number", entry(1, json!({"password": 12})), Missing, 1),
        ("empty", entry(1, json!({"password": ""})), Missing, 1),
        ("long", entry(1, json!({"password": long})), Missing, 1),
        (
            "sealed",
            (503, json!({"errors": ["Vault is sealed"]})),
            Unavailable,
            3,
        ),
        ("moved", (307, json!({})), Unavailable, 3),
        (
            "not-kv",
            (200, json!({"data": {"password": "v1 engine"}})),
            Unavailable,
            1,
        ),
        (
            "another-version",
            entry(9, json!({"password": "x"})),
            Unavailable,
            1,
        ),
    ];
    for (name, answer, error, calls) in cases {
        let (fake, address) = Fake::start(move |_, _| answer.clone()).await;
        let file = Secret::new(name, "token");
        let kv =
            KvSecrets::new(config(&address, KvAuth::TokenFile(file.0.clone())), |_| {}).unwrap();
        for _ in 0..2 {
            assert_eq!(
                kv.read("shop", &reference("db", 1)).await,
                Err(error),
                "{name}"
            );
        }
        assert_eq!(
            fake.paths().len(),
            calls,
            "{name}: the second read does not ask"
        );
    }
}

#[tokio::test]
async fn a_vault_that_hangs_holds_a_read_for_the_limit_and_no_other_one() {
    let (_, address) = Fake::start(|_, _| (0, Value::Null)).await;
    let file = Secret::new("hang", "token");
    let mut config = config(&address, KvAuth::TokenFile(file.0.clone()));
    config.timeout = Duration::from_millis(300);
    let kv = KvSecrets::new(config, |_| {}).unwrap();
    let started = std::time::Instant::now();
    for key in ["a", "b", "c", "d"] {
        let read = kv.read("shop", &reference(key, 1)).await;
        assert_eq!(read, Err(SecretProviderError::Unavailable));
    }
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(300) && took < Duration::from_millis(600),
        "{took:?}"
    );
}

#[tokio::test]
async fn a_short_failure_is_repeated() {
    let calls = Arc::new(Mutex::new(0));
    let (_, address) = Fake::start(move |_, _| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls < 3 {
            (502, json!({}))
        } else {
            entry(1, json!({"password": "third"}))
        }
    })
    .await;
    let file = Secret::new("repeat", "token");
    let kv = KvSecrets::new(config(&address, KvAuth::TokenFile(file.0.clone())), |_| {}).unwrap();
    assert_eq!(kv.read("shop", &reference("db", 1)).await.unwrap(), "third");
}

/// The account token changes on disk, and the one of the vault ends: a new login, with
/// the file of now, and one for everybody who waits.
#[tokio::test]
async fn a_login_uses_the_file_of_now_and_is_done_again_when_the_token_ends() {
    let logins = Arc::new(Mutex::new(0));
    let counted = logins.clone();
    let (fake, address) = Fake::start(move |path, token| {
        if path == "/v1/auth/kubernetes/prd/login" {
            *counted.lock().unwrap() += 1;
            let token = format!("session-{}", counted.lock().unwrap());
            return (
                200,
                json!({"auth": {"client_token": token, "lease_duration": 3600}}),
            );
        }
        match token == "session-2" {
            true => entry(1, json!({"password": "after the second login"})),
            false => (403, json!({})),
        }
    })
    .await;
    let file = Secret::new("jwt", "account");
    let auth = KvAuth::Jwt {
        mount: "kubernetes/prd".to_owned(),
        role: "edger".to_owned(),
        jwt_file: file.0.clone(),
    };
    let kv = KvSecrets::new(config(&address, auth), |_| {}).unwrap();
    let (one, other) = (reference("a", 1), reference("b", 1));
    let (one, other) = tokio::join!(kv.read("shop", &one), kv.read("shop", &other));
    assert_eq!(one.unwrap(), "after the second login");
    assert_eq!(other.unwrap(), "after the second login");
    assert_eq!(*logins.lock().unwrap(), 2);
    let posts = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _, _)| m == "POST")
        .count();
    assert_eq!(posts, 2);
}

#[test]
fn a_setting_that_is_not_safe_is_refused_by_name() {
    let auth = || KvAuth::TokenFile("/run/token".into());
    let refused = |change: &dyn Fn(&mut KvConfig)| {
        let mut config = config("https://vault.example:8200", auth());
        change(&mut config);
        KvSecrets::new(config, |_| {}).err()
    };
    assert_eq!(refused(&|_| {}), None);
    assert_eq!(
        refused(&|c| c.address = "https://vault.example/".into()),
        None
    );
    for address in [
        "vault.example",
        "ftp://vault.example",
        "https://u:p@vault.example",
        "https://vault.example/v1",
        "https://vault.example?x",
        "https://vault.example#x",
        "",
    ] {
        let error = refused(&|c| c.address = address.into());
        assert_eq!(error, Some(KvConfigError::Address), "{address}");
    }
    let http = |c: &mut KvConfig| c.address = "http://vault.example".into();
    assert_eq!(refused(&http), Some(KvConfigError::PlainHttp));
    assert_eq!(
        refused(&|c| {
            http(c);
            c.allow_http = true
        }),
        None
    );
    for path in ["", "/", "a//b", "../secret", "a b"] {
        assert_eq!(
            refused(&|c| c.mount = path.into()),
            Some(KvConfigError::Mount),
            "{path}"
        );
        assert_eq!(
            refused(&|c| c.prefix = path.into()),
            Some(KvConfigError::Prefix),
            "{path}"
        );
    }
    assert_eq!(
        refused(&|c| c.namespace = Some("a\nb".into())),
        Some(KvConfigError::Namespace)
    );
    assert_eq!(
        refused(&|c| c.ca_pem = Some(b"nothing".to_vec())),
        Some(KvConfigError::Ca)
    );
    assert_eq!(
        refused(&|c| c.timeout = Duration::ZERO),
        Some(KvConfigError::Timeout)
    );
    assert_eq!(
        refused(&|c| c.timeout = Duration::from_secs(31)),
        Some(KvConfigError::Timeout)
    );
    let no_role = |c: &mut KvConfig| {
        c.auth = KvAuth::Jwt {
            mount: "kubernetes".into(),
            role: " ".into(),
            jwt_file: "/x".into(),
        }
    };
    assert_eq!(refused(&no_role), Some(KvConfigError::Auth));
}
