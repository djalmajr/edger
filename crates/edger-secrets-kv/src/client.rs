//! The calls: login, read, one limit of time for all of it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use edger_core::{SecretProvider, SecretProviderError, SecretReference};
use reqwest::header::HeaderValue;
use reqwest::{Certificate, Client, Method, StatusCode};
use serde_json::Value;
use tokio::time::Instant;
use url::Url;
use zeroize::Zeroizing;

use crate::config::{KvAuth, KvConfig, KvConfigError};
use crate::{FRESH, STALE};

/// The same cap that EdgeR has for a value of its own vault.
const MAX_VALUE_BYTES: usize = 16 * 1024;
/// More than an entry of the KV engine has (1 MiB by default), with its frame.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024 + 64 * 1024;
/// The waits before each repetition: three calls at most.
const RETRY_WAITS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(400)];
/// After a call without an answer nobody asks again for this long, nor for a value that
/// is not there: the visits of a WASM app do not each wait for the limit of time, nor
/// each log in again.
const REST: Duration = Duration::from_secs(5);
/// Values in memory. Above it the oldest one leaves.
const MAX_KEPT: usize = 1024;
/// For a token whose life the vault does not say.
const UNKNOWN_LIFE: Duration = Duration::from_secs(5 * 60);

type Outcome<T> = Result<T, SecretProviderError>;
use SecretProviderError::{Missing, Unavailable};

/// The worker and the reference.
type Place = (String, SecretReference);

struct Kept {
    /// `None` for one that is not there.
    value: Option<Zeroizing<String>>,
    read_at: Instant,
}

struct Session {
    token: HeaderValue,
    /// `None` for the token of a file, which is good until it is refused.
    until: Option<Instant>,
    number: u64,
}

pub struct KvSecrets {
    client: Client,
    address: Url,
    config: KvConfig,
    /// Told about each token and value before anybody has it, to keep it out of the log.
    register: fn(&str),
    session: tokio::sync::Mutex<Option<Session>>,
    kept: Mutex<HashMap<Place, Kept>>,
    resting_until: Mutex<Option<Instant>>,
}

/// What a status means for a read.
enum Answer {
    Body(Value),
    NotThere,
    Refused,
}

/// Worth another call.
struct Again;

impl KvSecrets {
    pub fn new(config: KvConfig, register: fn(&str)) -> Result<Self, KvConfigError> {
        let address = config.checked_address()?;
        let mut client = Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(config.timeout);
        if let Some(pem) = &config.ca_pem {
            let found = Certificate::from_pem_bundle(pem).map_err(|_| KvConfigError::Ca)?;
            if found.is_empty() {
                return Err(KvConfigError::Ca);
            }
            for certificate in found {
                client = client.add_root_certificate(certificate);
            }
        }
        Ok(Self {
            client: client.build().map_err(|_| KvConfigError::Client)?,
            address,
            config,
            register,
            session: tokio::sync::Mutex::new(None),
            kept: Mutex::default(),
            resting_until: Mutex::default(),
        })
    }

    /// `/v1/<mount>/data/<prefix>/<worker>/<key>`: each segment is encoded, and a
    /// worker of a namespace (`@team/app`) has two.
    fn data_url(&self, worker: &str, key: &str, version: Option<u32>) -> Outcome<Url> {
        edger_core::validate_reference_key(key).map_err(|_| Missing)?;
        // `name` or `@team/name`: the app `@team`, if there were one, would have the
        // folders of the apps of that team inside its own.
        let odd = |segment: &str| segment.is_empty() || segment.bytes().all(|b| b == b'.');
        let of_a_team = worker.starts_with('@');
        let parts = worker.split('/').count();
        if worker.split('/').any(odd) || parts != 1 + usize::from(of_a_team) {
            return Err(Missing);
        }
        let mut url = self.url(&[&self.config.mount, "data", &self.config.prefix, worker, key]);
        if let Some(version) = version {
            url.set_query(Some(&format!("version={version}")));
        }
        Ok(url)
    }

    fn url(&self, paths: &[&str]) -> Url {
        let mut url = self.address.clone();
        url.path_segments_mut()
            .expect("an http address has segments")
            .clear()
            .push("v1")
            .extend(paths.iter().flat_map(|path| path.split('/')));
        url
    }

    /// One call. An error is worth another one.
    async fn call(
        &self,
        method: Method,
        url: Url,
        token: Option<&HeaderValue>,
        body: Option<&Value>,
    ) -> Result<Answer, Again> {
        let mut request = self.client.request(method, url);
        if let Some(token) = token {
            request = request.header("x-vault-token", token.clone());
        }
        if let Some(namespace) = &self.config.namespace {
            request = request.header("x-vault-namespace", namespace);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let mut response = request.send().await.map_err(|_| Again)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(Answer::NotThere),
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST => {
                return Ok(Answer::Refused)
            }
            // Sealed, on standby, too many requests, a redirection, a proxy in between.
            _ => return Err(Again),
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| Again)? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Again);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map(Answer::Body)
            .map_err(|_| Again)
    }

    async fn repeated(
        &self,
        method: Method,
        url: Url,
        token: Option<&HeaderValue>,
        body: Option<&Value>,
    ) -> Outcome<Answer> {
        for wait in RETRY_WAITS.into_iter().map(Some).chain([None]) {
            let call = self.call(method.clone(), url.clone(), token, body);
            if let Ok(answer) = call.await {
                return Ok(answer);
            }
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
        }
        Err(Unavailable)
    }

    /// The token in use and its number, or a new one when it is over or when
    /// `refused` is its number. Who comes meanwhile waits and has the same one.
    async fn session(&self, refused: Option<u64>) -> Outcome<(HeaderValue, u64)> {
        let mut session = self.session.lock().await;
        let number = session.as_ref().map_or(0, |session| session.number);
        if let Some(open) = &*session {
            let over = open.until.is_some_and(|until| Instant::now() >= until);
            if !over && refused != Some(open.number) {
                return Ok((open.token.clone(), open.number));
            }
        }
        *session = None;
        let (token, until) = self.log_in().await?;
        (self.register)(&token);
        let mut header = HeaderValue::from_str(&token).map_err(|_| Unavailable)?;
        header.set_sensitive(true);
        *session = Some(Session {
            token: header.clone(),
            until,
            number: number + 1,
        });
        Ok((header, number + 1))
    }

    async fn log_in(&self) -> Outcome<(Zeroizing<String>, Option<Instant>)> {
        let read = |path: std::path::PathBuf| async move {
            let text = Zeroizing::new(tokio::fs::read_to_string(&path).await.unwrap_or_default());
            let text = Zeroizing::new(text.trim().to_owned());
            if text.is_empty() {
                tracing::warn!(
                    "the credential file of the external secrets vault is missing or empty"
                );
                return Err(Unavailable);
            }
            Ok(text)
        };
        let (mount, role, jwt_file) = match &self.config.auth {
            KvAuth::TokenFile(path) => return Ok((read(path.clone()).await?, None)),
            KvAuth::Jwt {
                mount,
                role,
                jwt_file,
            } => (mount, role, jwt_file),
        };
        let jwt = read(jwt_file.clone()).await?;
        (self.register)(&jwt);
        let body = serde_json::json!({ "role": role, "jwt": &*jwt });
        let url = self.url(&["auth", mount, "login"]);
        let answer = self.repeated(Method::POST, url, None, Some(&body)).await?;
        let Answer::Body(mut answer) = answer else {
            tracing::warn!("the external secrets vault refused the login of EdgeR");
            return Err(Unavailable);
        };
        let life = answer["auth"]["lease_duration"].as_u64().unwrap_or(0);
        let Value::String(token) = answer["auth"]["client_token"].take() else {
            return Err(Unavailable);
        };
        let life = match life {
            0 => UNKNOWN_LIFE,
            // Before it is over, so that a call in progress does not lose it.
            seconds => Duration::from_secs(seconds).mul_f32(0.75),
        };
        Ok((Zeroizing::new(token), Some(Instant::now() + life)))
    }

    /// The data and the version of an entry.
    async fn entry(&self, url: Url) -> Outcome<(Value, u32)> {
        let mut refused = None;
        loop {
            let (token, number) = self.session(refused).await?;
            let read = self.repeated(Method::GET, url.clone(), Some(&token), None);
            let mut body = match read.await? {
                Answer::Body(body) => body,
                Answer::NotThere => return Err(Missing),
                // The token may have ended before its time: once with a new one.
                Answer::Refused if refused.is_none() => {
                    refused = Some(number);
                    continue;
                }
                Answer::Refused => return Err(Missing),
            };
            let version = body["data"]["metadata"]["version"]
                .as_u64()
                .and_then(|version| u32::try_from(version).ok())
                .filter(|version| *version > 0);
            // Not the answer of the KV v2 engine.
            let version = version.ok_or(Unavailable)?;
            return Ok((body["data"]["data"].take(), version));
        }
    }

    async fn within<T>(&self, work: impl std::future::Future<Output = Outcome<T>>) -> Outcome<T> {
        if self.is_resting() {
            return Err(Unavailable);
        }
        let done = tokio::time::timeout(self.config.timeout, work)
            .await
            .unwrap_or(Err(Unavailable));
        if matches!(done, Err(Unavailable)) {
            let mut resting = self.resting_until.lock().unwrap_or_else(|e| e.into_inner());
            *resting = Some(Instant::now() + REST);
        }
        done
    }

    fn is_resting(&self) -> bool {
        let resting = self.resting_until.lock().unwrap_or_else(|e| e.into_inner());
        resting.is_some_and(|until| Instant::now() < until)
    }

    fn kept(&self, place: &Place, for_at_most: Duration) -> Option<Outcome<String>> {
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let found = kept.get(place)?;
        let age = found.read_at.elapsed();
        match &found.value {
            Some(value) => (age < for_at_most).then(|| Ok(value.to_string())),
            None => (age < REST).then_some(Err(Missing)),
        }
    }

    fn keep(&self, place: Place, value: Option<&str>) {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|_, kept| kept.read_at.elapsed() < STALE);
        if kept.len() >= MAX_KEPT && !kept.contains_key(&place) {
            let oldest = kept.iter().min_by_key(|(_, kept)| kept.read_at);
            if let Some(oldest) = oldest.map(|(place, _)| place.clone()) {
                kept.remove(&oldest);
            }
        }
        let value = value.map(|value| Zeroizing::new(value.to_owned()));
        let read_at = Instant::now();
        kept.insert(place, Kept { value, read_at });
    }
}

/// The text of a field. Another type, or a value that EdgeR would not take in its own
/// vault, is no value.
fn field_of(mut data: Value, field: &str) -> Outcome<Zeroizing<String>> {
    match data.get_mut(field).map(Value::take) {
        Some(Value::String(value)) if (1..=MAX_VALUE_BYTES).contains(&value.len()) => {
            Ok(Zeroizing::new(value))
        }
        _ => Err(Missing),
    }
}

#[async_trait]
impl SecretProvider for KvSecrets {
    async fn read(&self, worker: &str, reference: &SecretReference) -> Outcome<String> {
        let place = (worker.to_owned(), reference.clone());
        if let Some(known) = self.kept(&place, FRESH) {
            return known;
        }
        let url = self.data_url(worker, &reference.key, Some(reference.version))?;
        let read = async {
            let (data, version) = self.entry(url).await?;
            if version != reference.version {
                return Err(Unavailable);
            }
            field_of(data, &reference.field)
        };
        match self.within(read).await {
            Ok(value) => {
                (self.register)(&value);
                self.keep(place, Some(&value));
                Ok(value.to_string())
            }
            Err(Unavailable) => self.kept(&place, STALE).unwrap_or(Err(Unavailable)),
            Err(Missing) => {
                self.keep(place, None);
                Err(Missing)
            }
        }
    }

    async fn newest(&self, worker: &str, key: &str, field: &str) -> Outcome<SecretReference> {
        let url = self.data_url(worker, key, None)?;
        let read = async {
            let (data, version) = self.entry(url).await?;
            let value = field_of(data, field)?;
            (self.register)(&value);
            Ok((value, version))
        };
        let (value, version) = self.within(read).await?;
        let reference = SecretReference {
            key: key.to_owned(),
            field: field.to_owned(),
            version,
        };
        self.keep((worker.to_owned(), reference.clone()), Some(&value));
        Ok(reference)
    }
}
