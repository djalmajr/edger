//! Autenticação por senha do plano de controle: usuário `root` semeado uma
//! vez, usuários adicionais criados pelo root ou admin (sem papel
//! root delegável) e sessões opacas `ses-` persistentes.
//!
//! O store vive no MESMO arquivo SQLite das api-keys persistentes
//! (`EDGER_API_KEYS_DB`), em tabelas próprias (`console_users`,
//! `console_sessions`), com conexão separada e `busy_timeout` — o
//! `edger-core` continua sem I/O.
//!
//! Postura (falha fechada):
//! - Senha em Argon2id (m 19456 KiB, t 2, p 1 — parâmetros OWASP, os
//!   defaults do crate) com salt aleatório. O root token NUNCA é usado como
//!   senha e não existe senha default: o root só é semeado quando o usuário
//!   `root` NÃO EXISTE e `EDGER_ROOT_PASSWORD_FILE` aponta para arquivo
//!   legível com senha válida — operadores criados antes (pelo root token)
//!   não bloqueiam a semente, e o hash de um root existente nunca é
//!   sobrescrito. Usuários adicionais usam a mesma política de
//!   senha forte e só as permissões/escopos gravados (validados pelo mesmo
//!   catálogo de `validate_key_grant` das api-keys; `"*"` nunca é
//!   permissão atribuível). O username `root` é reservado e imutável.
//! - Sessão: token opaco de 32 bytes (`ses-` + base64url), persistido SOMENTE
//!   como SHA-256, TTL fixo de 7 dias na criação, revogação TERMINAL (a linha
//!   é removida — logout, troca de senha, desativação, redução de escopo,
//!   reset e exclusão revogam na mesma transação e nunca ressuscitam a
//!   sessão em restart). O principal da sessão é resolvido do estado ATUAL
//!   do usuário em cada request (sem cache): desativação e redução valem na
//!   hora.
//! - Os cálculos Argon2 (login, troca de senha, criação/reset de usuário)
//!   rodam na pool de blocking (`spawn_blocking`) sob um limite COMPARTILHADO
//!   de slots: cada hash reserva ~19 MiB, então nunca há fila ilimitada;
//!   sem slot no tempo do timeout a operação é negada (503), nunca
//!   autentica.
//! - Falha de consulta/escrita no store NUNCA autentica: a resposta é negação.
//! - Senha e token nunca são registrados em log.
//! - Falha de login (usuário inexistente, senha errada, usuário inativo)
//!   tem a MESMA resposta e o MESMO tempo (uma verificação Argon2, real ou
//!   dummy) — o oráculo de timing não revela qual usuário existe.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use edger_core::root_principal;
use edger_core::security::{
    console_actor_can_manage, console_actor_is_manager, validate_console_grant,
    validate_console_role,
};
use edger_core::{validate_scope_entries, ApiKeyPrincipal, CoreError, ScopeKind};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::boot_wait::set_wait;
use crate::sqlite_store::{StoreConnection, WAIT};

/// Prefixo discriminante da sessão: disjunto de `egk_` (api-keys) e de JWT
/// (base64url de um JWT começa sempre com `eyJ`), então o dispatch por
/// prefixo no `ControlAuth` é ambiguo-zero.
pub const SESSION_PREFIX: &str = "ses-";

/// TTL fixo da sessão: 7 dias a partir da criação (não deslizante).
pub const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Budget de tentativas de senha por IP REAL da conexão (`ConnectInfo` do
/// listener) — `X-Forwarded-For`/`X-Real-IP` do cliente nunca entram na chave
/// (forjáveis: girar o header não rotaciona o bucket). Janela deslizante de
/// 20 falhas em 15 min por IP, com teto de memória e sweep (buckets vazios
/// somem; estourado o teto, evicta o menos recente).
pub(crate) const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
pub(crate) const LOGIN_MAX_FAILURES: usize = 20;
const MAX_LIMITER_BUCKETS: usize = 10_000;

const USERNAME_MAX_LEN: usize = 64;
/// Política de senha: intervalo de tamanho (fonte única — o validador e o
/// endpoint de configurações leem daqui, nunca de literal espalhado).
pub(crate) const PASSWORD_MIN_LEN: usize = 12;
pub(crate) const PASSWORD_MAX_LEN: usize = 128;
const USERNAME_MIN_LEN: usize = 2;
const USERNAME_ALLOWED_LEN: usize = 32;

/// Teto da listagem de sessões do admin API: lê `LIMIT + 1` e sinaliza
/// `truncated` sem carregar o banco inteiro.
pub(crate) const SESSION_LIST_LIMIT: usize = 1000;

/// Limite compartilhado de cálculos Argon2 simultâneos (login, troca de
/// senha, criação/reset de usuário): cada hash reserva ~19 MiB (m=19456
/// KiB), então o teto também é teto de MEMÓRIA — não existe fila ilimitada
/// de hashes. Quem não pega slot no tempo do timeout é negado (503).
const HASH_CONCURRENCY: usize = 4;
const HASH_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

pub const ROOT_USERNAME: &str = "root";

/// Metadados de um usuário da console — SEM hash/senha: é o que o admin API
/// devolve (`{user:{...}}` / `{users:[...]}`) e o que a UI confia.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleUserInfo {
    pub id: i64,
    pub username: String,
    /// `admin` ou `operator`; o root reservado continua imutável.
    pub role: String,
    pub is_root: bool,
    pub active: bool,
    pub must_change_password: bool,
    pub manageable: bool,
    pub permissions: Vec<String>,
    pub namespaces: Vec<String>,
    pub workers: Vec<String>,
    /// Epoch em segundos (contrato dos stores e do vocabulário do core).
    pub created_at: i64,
    pub updated_at: i64,
}

/// PATCH de usuário: campos opcionais — ausente (`None`) = mantém o atual.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsoleUserPatch {
    pub role: Option<String>,
    pub disabled: Option<bool>,
    pub permissions: Option<Vec<String>>,
    pub namespaces: Option<Vec<String>>,
    pub workers: Option<Vec<String>>,
}

/// Body of a console-user creation (EDG-221): `password` is optional. Absent
/// => EdgeR generates a temporary password and returns it ONCE next to
/// `user` as `temporaryPassword`; present => everything as before. `null` and
/// `""` are NOT "absent": 400 `VALIDATION_ERROR`, as today. The `Debug` impl
/// masks the value, so a printed request never leaks the password into a log.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleUserCreate {
    pub username: String,
    #[serde(default, deserialize_with = "deserialize_password_field")]
    pub password: Option<String>,
    pub role: Option<String>,
    pub permissions: Vec<String>,
    pub namespaces: Vec<String>,
    pub workers: Vec<String>,
}

impl std::fmt::Debug for ConsoleUserCreate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleUserCreate")
            .field("username", &self.username)
            .field(
                "password",
                &match &self.password {
                    Some(_) => "[set]",
                    None => "[absent]",
                },
            )
            .field("role", &self.role)
            .field("permissions", &self.permissions)
            .field("namespaces", &self.namespaces)
            .field("workers", &self.workers)
            .finish()
    }
}

/// Optional `password` field of the user bodies (create and reset): a string
/// enters as `Some`; `null` and any other JSON type is a body error (the
/// caller said something that is not a password) — never "absent", which is
/// the `default`. The refusal names the shape, never the value, so a wrong
/// type can not echo a password back into a log or a response.
pub(crate) fn deserialize_password_field<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    const EXPECTED: &str = "a string password, or the field absent";
    match Option::<String>::deserialize(deserializer) {
        Ok(Some(password)) => Ok(Some(password)),
        // `null`: the caller wrote a value that is not a password.
        Ok(None) => Err(serde::de::Error::invalid_type(
            serde::de::Unexpected::Unit,
            &EXPECTED,
        )),
        Err(_) => Err(serde::de::Error::invalid_type(
            serde::de::Unexpected::Other("not a string"),
            &EXPECTED,
        )),
    }
}

/// Outcome of a creation or reset: the metadata and, when EdgeR generated the
/// password, the value to show ONCE next to the `user`. It goes to no log,
/// event, error or store (the store keeps only the hash, through
/// `hash_password_limited`).
pub struct IssuedConsoleUser {
    pub user: ConsoleUserInfo,
    pub temporary_password: Option<String>,
}

impl std::fmt::Debug for IssuedConsoleUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedConsoleUser")
            .field("user", &self.user)
            .field(
                "temporary_password",
                &self.temporary_password.as_ref().map(|_| "[set]"),
            )
            .finish()
    }
}

/// Ator autenticado pelo controle HTTP; a sessão e o usuário são relidos
/// em cada transação, inclusive depois do cálculo assíncrono da senha.
#[derive(Debug, Clone)]
pub struct ConsoleActor {
    principal: ApiKeyPrincipal,
    session_hash: Option<String>,
}

/// Metadados de uma sessão viva para o admin API (root-only) — SEM token/
/// hash: o `id` é o id SQL opaco existente (Uuid simple) e `current` marca a
/// sessão da credencial do chamador quando esta é uma sessão (a comparação é
/// por hash DENTRO do store; token root estático não tem sessão corrente).
/// `role` segue a semântica dos usuários: `admin` para o root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub user_id: i64,
    pub username: String,
    pub role: String,
    pub is_root: bool,
    /// Epoch em segundos.
    pub created_at: i64,
    /// Epoch em segundos.
    pub expires_at: i64,
    pub current: bool,
    pub revocable: bool,
}

/// Resultado da revogação de sessão por id (sem segredos). A proteção contra
/// self-revoke vive no predicado SQL atômico por `token_hash`, não num
/// pré-check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeSessionOutcome {
    /// Sessão alheia viva revogada: a autenticação do token morre na hora.
    Revoked,
    /// Id inexistente (ou removida em paralelo entre a leitura e o DELETE).
    NotFound,
    /// Era a própria sessão da credencial do chamador: sai pelo logout.
    OwnSession,
}

/// Janela deslizante de falhas de senha POR IP REAL (ver `LOGIN_WINDOW`).
/// A chave é o `IpAddr` da conexão (listener), nunca header do cliente.
#[derive(Debug)]
pub struct LoginLimiter {
    buckets: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
    window: Duration,
    max_failures: usize,
    max_buckets: usize,
}

impl LoginLimiter {
    pub fn new(window: Duration, max_failures: usize) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            window,
            max_failures,
            max_buckets: MAX_LIMITER_BUCKETS,
        }
    }

    fn default_policy() -> Self {
        Self::new(LOGIN_WINDOW, LOGIN_MAX_FAILURES)
    }

    /// `Some(retry_after)` quando o budget do IP já está esgotado.
    pub fn check(&self, ip: IpAddr) -> Option<Duration> {
        let mut buckets = self.lock();
        let now = Instant::now();
        // Sem bucket (IP nunca falhou): nunca cria aqui — o teto de memória
        // não pode ser estourado por quem só checa.
        let bucket = buckets.get_mut(&ip)?;
        while bucket
            .front()
            .is_some_and(|at| now.duration_since(*at) > self.window)
        {
            bucket.pop_front();
        }
        if bucket.len() < self.max_failures {
            return None;
        }
        let oldest = *bucket.front().expect("budget cheio tem front");
        let retry = self.window - now.duration_since(oldest);
        Some(retry.max(Duration::from_secs(1)))
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let mut buckets = self.lock();
        let now = Instant::now();
        let bucket = buckets.entry(ip).or_default();
        while bucket
            .front()
            .is_some_and(|at| now.duration_since(*at) > self.window)
        {
            bucket.pop_front();
        }
        bucket.push_back(now);
        if buckets.len() >= self.max_buckets {
            self.sweep_locked(&mut buckets);
        }
    }

    /// Teto de memória: remove buckets vazios (sem falha na janela) e, ainda
    /// assim acima do teto, evicta os menos recentes (por última falha).
    fn sweep_locked(&self, buckets: &mut HashMap<IpAddr, VecDeque<Instant>>) {
        let now = Instant::now();
        buckets.retain(|_, bucket| {
            while bucket
                .front()
                .is_some_and(|at| now.duration_since(*at) > self.window)
            {
                bucket.pop_front();
            }
            !bucket.is_empty()
        });
        if buckets.len() <= self.max_buckets {
            return;
        }
        let excess = buckets.len() - self.max_buckets;
        let mut last_seen: Vec<(Instant, IpAddr)> = buckets
            .iter()
            .filter_map(|(ip, bucket)| bucket.back().map(|at| (*at, *ip)))
            .collect();
        last_seen.sort_by_key(|(at, _)| *at);
        for (_, ip) in last_seen.into_iter().take(excess) {
            buckets.remove(&ip);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, VecDeque<Instant>>> {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Política de senha forte (semente, troca e usuários adicionais): 12–128
/// runes, pelo menos uma letra, um dígito e um símbolo (nada
/// alfanumérico/espaço). Mesma política da referência Apigate; a semente do
/// boot, a nova senha da troca e a senha de um usuário criado/resetado
/// passam por ela — "inválida" significa fora dessa política.
pub fn validate_password_policy(password: &str) -> Result<(), CoreError> {
    let len = password.chars().count();
    if !(PASSWORD_MIN_LEN..=PASSWORD_MAX_LEN).contains(&len) {
        return Err(policy_error());
    }
    let has_letter = password.chars().any(|c| c.is_alphabetic());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    let has_symbol = password
        .chars()
        .any(|c| !c.is_alphanumeric() && !c.is_whitespace());
    if has_letter && has_digit && has_symbol {
        Ok(())
    } else {
        Err(policy_error())
    }
}

fn policy_error() -> CoreError {
    CoreError::new(
        "VALIDATION_ERROR",
        format!(
            "password must be {PASSWORD_MIN_LEN}-{PASSWORD_MAX_LEN} characters and include a letter, a digit, and a symbol"
        ),
    )
}

/// Username da console: `[a-z0-9._-]`, 2–32 caracteres, início alfanumérico
/// (sem pontuação inicial) e `root` reservado (case-insensitive). A
/// unicidade é case-insensitive no banco (COLLATE NOCASE); por isso a
/// validação só aceita minúsculas — `Alice` é entrada inválida, não um
/// alias de `alice`.
pub fn validate_username(username: &str) -> Result<(), CoreError> {
    let len = username.chars().count();
    if !(USERNAME_MIN_LEN..=USERNAME_ALLOWED_LEN).contains(&len) {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!("username must be {USERNAME_MIN_LEN}-{USERNAME_ALLOWED_LEN} characters"),
        ));
    }
    if username
        .chars()
        .any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')))
    {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "username must use only [a-z0-9._-]",
        ));
    }
    let first = username.chars().next().expect("username com 2+ caracteres");
    if !first.is_ascii_alphanumeric() {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "username must start with a letter or digit",
        ));
    }
    if username.eq_ignore_ascii_case(ROOT_USERNAME) {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "username 'root' is reserved",
        ));
    }
    Ok(())
}

/// Shape of the configured root account (`EDGER_ROOT_USERNAME`): the same
/// shape as a user name, but case is free — the stored user names are
/// lowercase and the comparison is case-insensitive. The reserved-name rule
/// does not apply: `root` itself is the default.
pub fn validate_root_username(username: &str) -> Result<(), CoreError> {
    let len = username.chars().count();
    if !(USERNAME_MIN_LEN..=USERNAME_ALLOWED_LEN).contains(&len) {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            format!(
                "EDGER_ROOT_USERNAME must be {USERNAME_MIN_LEN}-{USERNAME_ALLOWED_LEN} characters"
            ),
        ));
    }
    if username
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "EDGER_ROOT_USERNAME must use only [A-Za-z0-9._-]",
        ));
    }
    let first = username
        .chars()
        .next()
        .expect("username with 2+ characters");
    if !first.is_ascii_alphanumeric() {
        return Err(CoreError::new(
            "VALIDATION_ERROR",
            "EDGER_ROOT_USERNAME must start with a letter or digit",
        ));
    }
    Ok(())
}

fn root_account_err(root_username: &str, reason: &str) -> CoreError {
    CoreError::new(
        "VALIDATION_ERROR",
        format!("EDGER_ROOT_USERNAME: account '{root_username}' {reason}"),
    )
}

fn is_default_root_name(username: &str) -> bool {
    username.eq_ignore_ascii_case(ROOT_USERNAME)
}

/// Validação server-side do grant de um usuário adicional (antes de
/// gastar hash ou tocar no banco): username normalizado e não reservado,
/// entradas de escopo sem vazio/espaços nas pontas e permissões/escopos
/// pelo MESMO catálogo da criação de keys (`validate_key_grant` com
/// ator real) — `"*"` como PERMISSÃO é rejeitado lá (fora do catálogo),
/// enquanto `"*"` segue sendo escopo legítimo de namespaces/workers.
pub fn validate_user_grant(
    actor: &ApiKeyPrincipal,
    username: &str,
    permissions: &[String],
    namespaces: &[String],
    workers: &[String],
) -> Result<(), CoreError> {
    validate_username(username)?;
    validate_user_scopes(actor, permissions, namespaces, workers)?;
    validate_scope_entries(ScopeKind::Namespace, namespaces, &[])?;
    validate_scope_entries(ScopeKind::Worker, workers, &[])
}

fn validate_user_scopes(
    actor: &ApiKeyPrincipal,
    permissions: &[String],
    namespaces: &[String],
    workers: &[String],
) -> Result<(), CoreError> {
    for list in [permissions, namespaces, workers] {
        for entry in list {
            if entry.is_empty() || entry != entry.trim() {
                return Err(CoreError::new(
                    "VALIDATION_ERROR",
                    "scope entries must be non-empty without surrounding whitespace",
                ));
            }
        }
    }
    validate_console_grant(actor, permissions, namespaces, workers)
}

/// Lê a senha inicial no boot: arquivo inexistente/ilegível, vazio após trim
/// ou fora da política de força FALHA (o caller decide como falhar no boot).
/// Configurar `EDGER_ROOT_PASSWORD_FILE` sem arquivo válido não pode deixar a
/// instância subir sem senha usável.
pub fn load_seed_password(path: &Path) -> Result<Option<String>, CoreError> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        CoreError::new(
            "STORE_ERROR",
            format!("cannot read root password file {}: {err}", path.display()),
        )
    })?;
    let seed = raw.trim().to_string();
    if seed.is_empty() {
        return Err(CoreError::new("STORE_ERROR", "root password file is empty"));
    }
    validate_password_policy(&seed)?;
    Ok(Some(seed))
}

/// `true` quando o conjunto novo PERDEU algo do antigo (redução): deixar a
/// sessão viva com o principal antigo seria privilégio em cache.
fn shrink_contains(old: &[String], new: &[String]) -> bool {
    old.iter()
        .any(|entry| !new.iter().any(|candidate| candidate == entry))
}

/// Falhas de `login`/`change_password`. `InvalidCredentials` é GENÉRICA de
/// propósito (mesma resposta para usuário inexistente, senha errada e root
/// inativo) — as respostas não podem revelar se `root` existe.
#[derive(Debug)]
pub enum ConsoleAuthError {
    InvalidCredentials,
    /// Corpo/parâmetros fora do contrato (ex.: nova senha fraca).
    InvalidRequest(String),
    /// Budget de tentativas esgotado; carrega o `Retry-After`.
    RateLimited(Duration),
    /// Limite de cálculos de senha simultâneos esgotado (sem slot no tempo
    /// do timeout): o cálculo não anda — falha fechada (503 no handler).
    Busy,
    /// Falha de store — falha fechada (503 no handler; nunca autentica).
    Store(CoreError),
}

enum SessionUser {
    Live(Box<UserRecord>),
    Expired,
    None,
}

struct UserRecord {
    id: i64,
    username: String,
    active: bool,
    must_change_password: bool,
    role: String,
    permissions: Vec<String>,
    namespaces: Vec<String>,
    workers: Vec<String>,
    created_at: i64,
    updated_at: i64,
}

/// `root` keeps the `"*"` that its row has when another account is the root. The
/// catalog has no such permission: for an account that is not the root it is
/// every permission by name, which can be shown, changed and granted.
fn explicit_permissions(stored: &[String]) -> Vec<String> {
    if stored.iter().any(|permission| permission == "*") {
        let all = edger_core::security::PERMISSION_CATALOG;
        return all.iter().map(|name| name.to_string()).collect();
    }
    stored.to_vec()
}

/// Metadados públicos a partir do registro (NUNCA hash/senha). O `role` do
/// root é sempre `admin` (o restante do fluxo depende dele). A autoridade é
/// o nome configurado (case-insensitive), nunca a coluna `is_root`.
fn user_principal(record: &UserRecord, root_username: &str) -> ApiKeyPrincipal {
    if record.username.eq_ignore_ascii_case(root_username) {
        // The root principal is the synthetic one (id 0, key_prefix `root`),
        // with only the account name changed: it must never be confused
        // with a key or a user row of the same number.
        let mut principal = root_principal();
        principal.name = record.username.clone();
        return principal;
    }
    ApiKeyPrincipal {
        id: record.id as u64,
        name: record.username.clone(),
        key_prefix: "ses".into(),
        role: record.role.clone(),
        permissions: explicit_permissions(&record.permissions),
        namespaces: record.namespaces.clone(),
        workers: record.workers.clone(),
        hosts: None,
        is_root: false,
        expires_at: None,
        rate_limit: None,
    }
}

fn user_info(record: &UserRecord, actor: &ApiKeyPrincipal, root_username: &str) -> ConsoleUserInfo {
    let is_root = record.username.eq_ignore_ascii_case(root_username);
    ConsoleUserInfo {
        id: record.id,
        username: record.username.clone(),
        role: if is_root {
            "admin".to_string()
        } else {
            record.role.clone()
        },
        is_root,
        active: record.active,
        must_change_password: record.must_change_password,
        manageable: console_actor_can_manage(actor, &user_principal(record, root_username)),
        permissions: if is_root {
            record.permissions.clone()
        } else {
            explicit_permissions(&record.permissions)
        },
        namespaces: record.namespaces.clone(),
        workers: record.workers.clone(),
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

/// Argon2id nos parâmetros OWASP (m 19456 KiB, t 2, p 1, saída 32 B) — os
/// defaults do crate; declarados aqui para a intenção estar no lugar.
fn argon2() -> Argon2<'static> {
    Argon2::default()
}

fn hash_password(password: &str) -> Result<String, CoreError> {
    argon2()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|err| store_err(err.to_string()))
}

fn verify_password(password: &str, stored: &str) -> bool {
    match PasswordHash::new(stored) {
        Ok(hash) => argon2().verify_password(password.as_bytes(), &hash).is_ok(),
        Err(_) => false,
    }
}

/// Verificação dummy para igualar o tempo quando NÃO dá para (ou não deve)
/// comparar com a senha real: login de 401 leva o mesmo tempo com ou sem
/// root no banco (o oráculo de timing não revela existência de `root`).
fn dummy_verify(password: &str) {
    static DUMMY_HASH: OnceLock<String> = OnceLock::new();
    let dummy = DUMMY_HASH.get_or_init(|| {
        argon2()
            .hash_password(b"edger-dummy-password-verify")
            .map(|hash| hash.to_string())
            .expect("dummy hash")
    });
    let _ = verify_password(password, dummy);
}

/// Hash de token de sessão (mesmo contrato de `api_keys`, namespace próprio):
/// só o hash chega ao SQLite; o token bruto nunca é persistido.
fn hash_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"edger-console-v1:");
    hasher.update(raw_token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Token opaco: `ses-` + 32 bytes de CSPRNG em base64url (256 bits).
fn new_session_token() -> Result<String, CoreError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| store_err(err.to_string()))?;
    Ok(format!("{SESSION_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

/// Alphabet of the generated temporary password (EDG-221): letters and digits
/// without the characters that blur on screen (`0 O 1 l I`), so the value the
/// dialog shows can be typed. 24 uppercase + 25 lowercase + 8 digits = 57.
const TEMPORARY_PASSWORD_ALPHABET: &[u8] =
    b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

/// Largest multiple of the alphabet size that fits in a byte: above it the
/// byte is drawn again (unbiased rejection — never `byte % 57`).
const TEMPORARY_PASSWORD_REJECT_LIMIT: u8 = (256 - (256 % TEMPORARY_PASSWORD_ALPHABET.len())) as u8;

/// Hard bound on whole-password redraws. With the real alphabet the redraw
/// branch fires when all 15 characters land on letters (about one draw in
/// seven — digits-only is negligible), so 100 in a row is on the order of
/// 10^-82: never reached. The bound exists so a broken RNG or alphabet ENDS
/// with a request error instead of drawing forever.
const TEMPORARY_PASSWORD_MAX_REDRAWS: usize = 100;

/// Temporary password EdgeR generates and shows ONCE (EDG-221 decision 2):
/// three groups of five characters separated by `-` (e.g. `k7Hqm-2vRtx-Wp9Ld`),
/// drawn uniformly from the CSPRNG, redrawn whole until it carries one letter
/// and one digit, then passed through the SAME `validate_password_policy` that
/// governs a hand-chosen password (the `-` is the required symbol). A
/// `getrandom` failure is a request error — never a weak password instead,
/// and so is exhausting the redraw bound: the loop always ENDS.
fn generate_temporary_password() -> Result<String, CoreError> {
    let mut bytes = [0u8; 32];
    let mut next = bytes.len();
    let mut draw = || -> Result<char, CoreError> {
        loop {
            if next == bytes.len() {
                getrandom::fill(&mut bytes).map_err(|err| store_err(err.to_string()))?;
                next = 0;
            }
            let byte = bytes[next];
            next += 1;
            if byte < TEMPORARY_PASSWORD_REJECT_LIMIT {
                // 228 = 4×57: every accepted byte maps to exactly four raw
                // values, so the modulo is unbiased.
                return Ok(TEMPORARY_PASSWORD_ALPHABET
                    [byte as usize % TEMPORARY_PASSWORD_ALPHABET.len()]
                    as char);
            }
        }
    };
    for _ in 0..TEMPORARY_PASSWORD_MAX_REDRAWS {
        let mut password = String::with_capacity(17);
        for group in 0..3 {
            if group > 0 {
                password.push('-');
            }
            for _ in 0..5 {
                password.push(draw()?);
            }
        }
        // The draw can land on letters only or digits only; the whole value is
        // redrawn until it satisfies the policy, never patched afterwards.
        let has_letter = password.chars().any(char::is_alphabetic);
        let has_digit = password.chars().any(|c| c.is_ascii_digit());
        if has_letter && has_digit {
            validate_password_policy(&password)?;
            return Ok(password);
        }
    }
    Err(store_err("temporary password generation did not settle"))
}

/// The password a creation/reset goes on with: the caller's (validated by the
/// policy, as before) or a fresh generated one — decided after the actor,
/// grant and target refusals (decision 4), and before any hash is spent.
/// The flag says EdgeR generated it.
fn password_for_request(given: Option<&str>) -> Result<(String, bool), CoreError> {
    match given {
        Some(password) => {
            validate_password_policy(password)?;
            Ok((password.to_string(), false))
        }
        None => Ok((generate_temporary_password()?, true)),
    }
}

pub struct SqliteConsoleStore {
    conn: StoreConnection,
    /// Configured root account name (`EDGER_ROOT_USERNAME`, default `root`).
    /// Authority is this name, compared case-insensitively — never the
    /// `is_root` column, which only carries what is shown.
    root_username: String,
}

impl SqliteConsoleStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        Self::open_with_root(path, ROOT_USERNAME)
    }

    pub fn open_with_root(path: impl AsRef<Path>, root_username: &str) -> Result<Self, CoreError> {
        // Validate the shape before touching the file: a bad name must fail
        // without writing anything.
        validate_root_username(root_username)?;
        let path = path.as_ref();
        let custom = !is_default_root_name(root_username);
        if custom {
            Self::check_root_account(path, root_username)?;
        }
        let mut conn = Connection::open(path).map_err(store_err)?;
        // Dois stores escrevem no mesmo arquivo (api-keys + console): sem
        // busy timeout, uma escrita concorrente vira "database is locked".
        // Depois de aberto, quem cuida da espera é `StoreConnection`.
        set_wait(&mut conn, WAIT).map_err(store_err)?;
        Self::init_schema(&mut conn)?;
        // The check is repeated inside the display transaction, so a change
        // by another instance between the read-only check and the write
        // cannot promote an account that left.
        Self::apply_root_display(&mut conn, root_username, custom)?;
        Self::purge_expired(&mut conn)?;
        Ok(Self {
            conn: StoreConnection::with_reader(conn, path).map_err(store_err)?,
            root_username: root_username.to_string(),
        })
    }

    /// Refuse a chosen root before anything is written: the file is neither
    /// created nor changed. The connection is not read-only, because SQLite
    /// refuses to read through one what a process killed in the middle of a
    /// write left to roll back, and the start would fail for ever.
    fn check_root_account(path: &Path, root_username: &str) -> Result<(), CoreError> {
        if !path.try_exists().map_err(store_err)? {
            return Err(root_account_err(root_username, "does not exist"));
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags).map_err(store_err)?;
        set_wait(&mut conn, WAIT).map_err(store_err)?;
        let table: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'console_users')",
                [],
                |row| row.get(0),
            )
            .map_err(store_err)?;
        if !table {
            return Err(root_account_err(root_username, "does not exist"));
        }
        Self::require_active_root(&conn, root_username)
    }

    /// The chosen root is an active account of the store.
    fn require_active_root(conn: &Connection, root_username: &str) -> Result<(), CoreError> {
        let active: Option<bool> = conn
            .query_row(
                "SELECT active FROM console_users WHERE username = ?1 COLLATE NOCASE",
                params![root_username],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_err)?;
        match active {
            Some(true) => Ok(()),
            Some(false) => Err(root_account_err(root_username, "is inactive")),
            None => Err(root_account_err(root_username, "does not exist")),
        }
    }

    /// The displayed root flag in ONE transaction, and repeatable:
    /// reopening with the same name writes the same state, and switching
    /// names moves only the flag. Only `is_root` moves on a chosen root:
    /// its stored role and scopes are never written, because `user_info`
    /// and `user_principal` already answer by the name. The legacy `root`
    /// row keeps the full root state the old migration wrote (role,
    /// `is_root`, `"*"` scopes).
    fn apply_root_display(
        conn: &mut Connection,
        root_username: &str,
        require_active: bool,
    ) -> Result<(), CoreError> {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(store_err)?;
        if require_active {
            Self::require_active_root(&tx, root_username)?;
        }
        tx.execute(
            "UPDATE console_users SET is_root = 0
             WHERE is_root <> 0 AND username <> ?1 COLLATE NOCASE",
            params![root_username],
        )
        .map_err(store_err)?;
        if is_default_root_name(root_username) {
            tx.execute(
                "UPDATE console_users
                 SET role = 'admin', is_root = 1, permissions = '[\"*\"]',
                     namespaces = '[\"*\"]', workers = '[\"*\"]', updated_at = created_at
                 WHERE username = ?1 COLLATE NOCASE",
                params![root_username],
            )
            .map_err(store_err)?;
        } else {
            tx.execute(
                "UPDATE console_users SET is_root = 1
                 WHERE username = ?1 COLLATE NOCASE",
                params![root_username],
            )
            .map_err(store_err)?;
        }
        tx.commit().map_err(store_err)
    }

    pub fn in_memory() -> Result<Self, CoreError> {
        Self::in_memory_with_root(ROOT_USERNAME)
    }

    pub fn in_memory_with_root(root_username: &str) -> Result<Self, CoreError> {
        validate_root_username(root_username)?;
        let mut conn = Connection::open_in_memory().map_err(store_err)?;
        Self::init_schema(&mut conn)?;
        Ok(Self {
            conn: StoreConnection::in_memory(conn),
            root_username: root_username.to_string(),
        })
    }

    fn init_schema(conn: &mut Connection) -> Result<(), CoreError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS console_users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                must_change_password INTEGER NOT NULL DEFAULT 0,
                role TEXT NOT NULL DEFAULT 'operator',
                is_root INTEGER NOT NULL DEFAULT 0,
                permissions TEXT NOT NULL DEFAULT '[]',
                namespaces TEXT NOT NULL DEFAULT '["*"]',
                workers TEXT NOT NULL DEFAULT '["*"]',
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                password_changed_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );
            CREATE TABLE IF NOT EXISTS console_sessions (
                id TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES console_users(id),
                token_hash TEXT NOT NULL UNIQUE,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            "#,
        )
        .map_err(store_err)?;
        Self::migrate_users(conn)?;
        Ok(())
    }

    /// Migração idempotente dos bancos da fatia root (26.01): `CREATE TABLE
    /// IF NOT EXISTS` NÃO recria a tabela existente, então as colunas novas
    /// (papel/permissões/escopos/timestamp) entram por `ALTER TABLE` quando
    /// ausentes — sem recriar tabela, sem perder root/sessões. Defaults
    /// seguros: `role='operator'`, `is_root=0`, `permissions='[]'` (nenhuma
    /// capacidade). O estado exibido da root configurada é escrito depois,
    /// em `apply_root_display`, só depois da validação do nome.
    ///
    /// Uma transação de escrita cobre a leitura das colunas e o `ALTER`, para
    /// que duas instâncias abrindo o mesmo arquivo não adicionem a mesma
    /// coluna (EDG-115).
    fn migrate_users(conn: &mut Connection) -> Result<(), CoreError> {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(store_err)?;
        Self::migrate_users_in(&tx)?;
        tx.commit().map_err(store_err)
    }

    fn migrate_users_in(conn: &Connection) -> Result<(), CoreError> {
        let mut columns = HashSet::new();
        {
            let mut stmt = conn
                .prepare("PRAGMA table_info(console_users)")
                .map_err(store_err)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(store_err)?;
            for column in rows {
                columns.insert(column.map_err(store_err)?);
            }
        }
        ensure_column(
            conn,
            &columns,
            "role",
            "role TEXT NOT NULL DEFAULT 'operator'",
        )?;
        ensure_column(
            conn,
            &columns,
            "must_change_password",
            "must_change_password INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            conn,
            &columns,
            "is_root",
            "is_root INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            conn,
            &columns,
            "permissions",
            "permissions TEXT NOT NULL DEFAULT '[]'",
        )?;
        ensure_column(
            conn,
            &columns,
            "namespaces",
            "namespaces TEXT NOT NULL DEFAULT '[\"*\"]'",
        )?;
        ensure_column(
            conn,
            &columns,
            "workers",
            "workers TEXT NOT NULL DEFAULT '[\"*\"]'",
        )?;
        ensure_column(
            conn,
            &columns,
            "updated_at",
            "updated_at INTEGER NOT NULL DEFAULT 0",
        )?;
        // `updated_at` zerado (coluna nova em registro antigo) alinha ao
        // `created_at` — apenas registros sem timestamp de atualização.
        conn.execute(
            "UPDATE console_users SET updated_at = created_at WHERE updated_at = 0",
            [],
        )
        .map_err(store_err)?;
        Ok(())
    }

    /// Limpeza em lote no boot (padrão Apigate): expiradas não sobrevivem ao
    /// restart.
    fn purge_expired(conn: &mut Connection) -> Result<usize, CoreError> {
        let now = now_epoch()? as i64;
        let purged = conn
            .execute(
                "DELETE FROM console_sessions WHERE expires_at <= ?1",
                params![now],
            )
            .map_err(store_err)?;
        if purged > 0 {
            tracing::info!(purged, "expired console sessions removed at boot");
        }
        Ok(purged)
    }

    /// Linha do root, se existir: `(id, password_hash, active)`.
    fn root_user(&self) -> Result<Option<(i64, String, bool)>, CoreError> {
        let conn = self.conn.read()?;
        let mut stmt = conn
            .prepare("SELECT id, password_hash, active FROM console_users WHERE username = ?1")
            .map_err(store_err)?;
        let mut rows = stmt
            .query_map(params![self.root_username], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(store_err)?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(store_err)?)),
            None => Ok(None),
        }
    }

    /// Linha do usuário pelo nome (case-insensitive via COLLATE NOCASE):
    /// `(id, password_hash, active)` — a âncora da prova de senha.
    fn user_by_username(&self, username: &str) -> Result<Option<(i64, String, bool)>, CoreError> {
        let conn = self.conn.read()?;
        let mut stmt = conn
            .prepare("SELECT id, password_hash, active FROM console_users WHERE username = ?1")
            .map_err(store_err)?;
        let mut rows = stmt
            .query_map(params![username], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(store_err)?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(store_err)?)),
            None => Ok(None),
        }
    }

    /// Registro completo do usuário (estado ATUAL — sem cache): é dele que o
    /// principal da sessão é resolvido em cada request. Erro de parse do
    /// JSON de escopos é STORE_ERROR (falha fechada), nunca `Ok` parcial.
    #[cfg(test)]
    fn user_by_id(&self, id: i64) -> Result<Option<UserRecord>, CoreError> {
        let conn = self.conn.read()?;
        Self::user_by_id_locked(&conn, id)
    }

    fn user_by_id_locked(conn: &Connection, id: i64) -> Result<Option<UserRecord>, CoreError> {
        let raw = conn
            .query_row(
                "SELECT id, username, active, role, permissions, namespaces, workers,
                        created_at, updated_at, must_change_password
                 FROM console_users WHERE id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)? == 1,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, i64>(8)?,
                        row.get::<_, bool>(9)?,
                    ))
                },
            )
            .optional()
            .map_err(store_err)?;
        let Some((
            id,
            username,
            active,
            role,
            permissions,
            namespaces,
            workers,
            created_at,
            updated_at,
            must_change_password,
        )) = raw
        else {
            return Ok(None);
        };
        Ok(Some(UserRecord {
            id,
            username,
            active,
            must_change_password,
            role,
            permissions: parse_scopes(&permissions)?,
            namespaces: parse_scopes(&namespaces)?,
            workers: parse_scopes(&workers)?,
            created_at,
            updated_at,
        }))
    }

    /// Metadados de todos os usuários (NUNCA hash/senha), ordenados por id.
    fn revalidate_actor(
        conn: &Connection,
        actor: &ConsoleActor,
        root_username: &str,
    ) -> Result<ApiKeyPrincipal, CoreError> {
        Self::current_actor(conn, actor, root_username).map_err(unreadable)
    }

    fn current_actor(
        conn: &Connection,
        actor: &ConsoleActor,
        root_username: &str,
    ) -> Result<ApiKeyPrincipal, CoreError> {
        let Some(hash) = &actor.session_hash else {
            return if actor.principal.is_root {
                Ok(actor.principal.clone())
            } else {
                Err(forbidden_err())
            };
        };
        let id: i64 = conn
            .query_row(
                "SELECT user_id FROM console_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![hash, now_epoch()? as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_err)?
            .ok_or_else(forbidden_err)?;
        let user = Self::user_by_id_locked(conn, id)?.ok_or_else(forbidden_err)?;
        let current = user_principal(&user, root_username);
        if !user.active
            || !console_actor_is_manager(&current)
            || current.is_root != actor.principal.is_root
            || (!current.is_root && current.id != actor.principal.id)
        {
            return Err(forbidden_err());
        }
        if user.must_change_password {
            return Err(CoreError::new(
                "PASSWORD_CHANGE_REQUIRED",
                "password change required",
            ));
        }
        Ok(current)
    }

    fn require_target(
        conn: &Connection,
        actor: &ApiKeyPrincipal,
        id: i64,
        root_username: &str,
    ) -> Result<UserRecord, CoreError> {
        let target = Self::user_by_id_locked(conn, id)
            .map_err(unreadable)?
            .ok_or_else(|| user_not_found_err(id))?;
        if !console_actor_can_manage(actor, &user_principal(&target, root_username)) {
            return Err(
                if actor.is_root && target.username.eq_ignore_ascii_case(root_username) {
                    user_immutable_err()
                } else {
                    forbidden_err()
                },
            );
        }
        Ok(target)
    }

    fn list_users(&self, actor: &ConsoleActor) -> Result<Vec<ConsoleUserInfo>, CoreError> {
        let mut conn = self.conn.read()?;
        let tx = conn.transaction().map_err(store_err)?;
        let actor = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        let conn = &tx;
        let mut stmt = conn
            .prepare(
                "SELECT id, username, active, role, permissions, namespaces, workers,
                        created_at, updated_at, must_change_password
                 FROM console_users ORDER BY id",
            )
            .map_err(store_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? == 1,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, bool>(9)?,
                ))
            })
            .map_err(store_err)?;
        let mut users = Vec::new();
        for row in rows {
            let (
                id,
                username,
                active,
                role,
                permissions,
                namespaces,
                workers,
                created_at,
                updated_at,
                must_change_password,
            ) = row.map_err(store_err)?;
            let permissions = parse_scopes(&permissions)?;
            let namespaces = parse_scopes(&namespaces)?;
            let workers = parse_scopes(&workers)?;
            users.push(user_info(
                &UserRecord {
                    id,
                    username,
                    role,
                    active,
                    must_change_password,
                    permissions,
                    namespaces,
                    workers,
                    created_at,
                    updated_at,
                },
                &actor,
                &self.root_username,
            ));
        }
        Ok(users)
    }

    /// `false` when another process sharing the store seeded it first.
    fn insert_root(&self, password: &str) -> Result<bool, CoreError> {
        let hash = hash_password(password)?;
        let now = now_epoch()? as i64;
        let all = json_array(&["*".to_string()])?;
        let conn = self.conn.write()?;
        let inserted = conn
            .execute(
                "INSERT INTO console_users
             (username, password_hash, active, role, is_root, permissions, namespaces, workers,
              created_at, updated_at, password_changed_at)
             VALUES (?1, ?2, 1, 'admin', 1, ?3, ?3, ?3, ?4, ?4, ?4)
             ON CONFLICT (username) DO NOTHING",
                params![self.root_username, hash, all, now],
            )
            .map_err(store_err)?;
        Ok(inserted > 0)
    }

    /// Criação transacional com papel/grants validados pelo ator atual:
    /// a unicidade case-insensitive do username é garantida pelo UNIQUE
    /// COLLATE NOCASE — conflito é `USERNAME_TAKEN` (409), nunca erro vago.
    fn create_user_record(
        &self,
        actor: &ConsoleActor,
        request: &ConsoleUserCreate,
        password_hash: &str,
        now: i64,
    ) -> Result<ConsoleUserInfo, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let actor = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        validate_console_role(&actor, request.role.as_deref(), false)?;
        validate_user_grant(
            &actor,
            &request.username,
            &request.permissions,
            &request.namespaces,
            &request.workers,
        )?;
        if request.username.eq_ignore_ascii_case(&self.root_username) {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                format!("username '{}' is reserved", request.username),
            ));
        }
        tx.execute(
            "INSERT INTO console_users
             (username, password_hash, active, role, is_root, permissions, namespaces, workers,
              created_at, updated_at, password_changed_at, must_change_password)
             VALUES (?1, ?2, 1, ?7, 0, ?3, ?4, ?5, ?6, ?6, ?6, 1)",
            params![
                request.username,
                password_hash,
                json_array(&request.permissions)?,
                json_array(&request.namespaces)?,
                json_array(&request.workers)?,
                now,
                request.role.as_deref().unwrap_or("operator")
            ],
        )
        .map_err(|err| {
            if err.to_string().contains("UNIQUE constraint failed") {
                username_taken_err()
            } else {
                store_err(err.to_string())
            }
        })?;
        let id = tx.last_insert_rowid();
        let record = Self::user_by_id_locked(&tx, id)?.expect("linha recém-criada existe");
        let info = user_info(&record, &actor, &self.root_username);
        tx.commit().map_err(store_err)?;
        Ok(info)
    }

    /// PATCH transacional (atualiza `console_users` E ANTES disso lê o
    /// estado atual DENTRO da transação — sem TOCTOU): o root nunca é alvo
    /// (`USER_IMMUTABLE`); o conjunto FINAL precisa passar no catálogo de
    /// grant (lista vazia/inválida falha SEM alterar nada); e as sessões do
    /// usuário morrem na mesma transação quando a mudança o desativa ou
    /// REDUZ permissões/escopos (expansão não revoga: o principal da sessão
    /// já é resolvido do estado atual).
    fn update_user_tx(
        &self,
        actor: &ConsoleActor,
        id: i64,
        patch: &ConsoleUserPatch,
        now: i64,
    ) -> Result<ConsoleUserInfo, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let actor = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        validate_console_role(&actor, patch.role.as_deref(), true)?;
        let old = Self::require_target(&tx, &actor, id, &self.root_username)?;
        let old_permissions = explicit_permissions(&old.permissions);
        let old_namespaces = old.namespaces;
        let old_workers = old.workers;
        let permissions = patch
            .permissions
            .clone()
            .unwrap_or_else(|| old_permissions.clone());
        let namespaces = patch
            .namespaces
            .clone()
            .unwrap_or_else(|| old_namespaces.clone());
        let workers = patch.workers.clone().unwrap_or_else(|| old_workers.clone());
        let active = match patch.disabled {
            Some(disabled) => !disabled,
            None => old.active,
        };
        // O conjunto FINAL (o que fica gravado) passa no MESMO catálogo da
        // criação: um PATCH que deixaria permissões vazias ou inválidas
        // falha com rollback integral.
        validate_user_scopes(&actor, &permissions, &namespaces, &workers)?;
        validate_scope_entries(ScopeKind::Namespace, &namespaces, &old_namespaces)?;
        validate_scope_entries(ScopeKind::Worker, &workers, &old_workers)?;
        let role = patch.role.as_deref().unwrap_or(&old.role);
        let revoke = !active
            || (old.role == "admin" && role == "operator")
            || shrink_contains(&old_permissions, &permissions)
            || shrink_contains(&old_namespaces, &namespaces)
            || shrink_contains(&old_workers, &workers);
        tx.execute(
            "UPDATE console_users
             SET active = ?1, permissions = ?2, namespaces = ?3, workers = ?4, updated_at = ?5, role = ?7
             WHERE id = ?6",
            params![
                active as i64,
                json_array(&permissions)?,
                json_array(&namespaces)?,
                json_array(&workers)?,
                now,
                id,
                role
            ],
        )
        .map_err(store_err)?;
        if revoke {
            tx.execute(
                "DELETE FROM console_sessions WHERE user_id = ?1",
                params![id],
            )
            .map_err(store_err)?;
        }
        let updated =
            Self::user_by_id_locked(&tx, id).map(|user| user.expect("linha atualizada existe"))?;
        tx.commit().map_err(store_err)?;
        Ok(user_info(&updated, &actor, &self.root_username))
    }

    /// Reset de senha transacional (UPDATE de `console_users` E revogação de
    /// TODAS as sessões do alvo na mesma transação — nunca estado parcial).
    fn reset_user_password_tx(
        &self,
        actor: &ConsoleActor,
        id: i64,
        new_hash: &str,
        now: i64,
    ) -> Result<ConsoleUserInfo, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let actor = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        Self::require_target(&tx, &actor, id, &self.root_username)?;
        tx.execute(
            "UPDATE console_users
             SET password_hash = ?1, password_changed_at = ?2, updated_at = ?2, must_change_password = 1
             WHERE id = ?3",
            params![new_hash, now, id],
        )
        .map_err(store_err)?;
        tx.execute(
            "DELETE FROM console_sessions WHERE user_id = ?1",
            params![id],
        )
        .map_err(store_err)?;
        let updated =
            Self::user_by_id_locked(&tx, id).map(|user| user.expect("linha do reset existe"))?;
        tx.commit().map_err(store_err)?;
        Ok(user_info(&updated, &actor, &self.root_username))
    }

    /// Exclusão transacional: sessões E usuário saem na mesma transação
    /// (o root nunca é alvo). FK não é enforced no SQLite (default), então a
    /// ordem garante que não sobra sessão órfã; mesmo assim o lookup de
    /// sessão falha fechado para `user_id` sem usuário.
    fn delete_user_tx(&self, actor: &ConsoleActor, id: i64) -> Result<(), CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let actor = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        let target = Self::require_target(&tx, &actor, id, &self.root_username)?;
        // `root` is never deleted, whichever account is the root: its name is
        // reserved, so nobody could create it again, and without it (and
        // without a root token or OIDC) the default configuration would leave
        // the control plane open.
        if is_default_root_name(&target.username) {
            return Err(user_immutable_err());
        }
        tx.execute(
            "DELETE FROM console_sessions WHERE user_id = ?1",
            params![id],
        )
        .map_err(store_err)?;
        tx.execute("DELETE FROM console_users WHERE id = ?1", params![id])
            .map_err(store_err)?;
        tx.commit().map_err(store_err)?;
        Ok(())
    }

    /// PROVA da senha do `username` pedido (fora de transação de escrita —
    /// Argon2 não segura lock): `Some((user_id, hash))` quando o usuário
    /// existe, está ativo e a senha bate; o hash devolvido é a âncora que a
    /// emissão da sessão reconfirma. Os demais caminhos (usuário inexistente,
    /// inativo, senha errada) rodam UMA verificação Argon2 (real ou dummy)
    /// e devolvem `None` — mesma resposta e mesmo tempo, sem oráculo de
    /// usuário (e sem revelar se `root` existe).
    fn prove_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<(i64, String)>, CoreError> {
        let found = self.user_by_username(username)?;
        Ok(prove_login_password(found, password))
    }

    /// PROVA da senha atual do DONO da sessão (troca de senha por qualquer
    /// usuário de sessão, não só root): a sessão precisa existir, estar viva
    /// e o usuário ativo. Demais caminhos rodam o dummy e devolvem `None`
    /// (genérico, sem oráculo). O Argon2 roda sem a conexão, para não segurar as
    /// outras operações.
    fn prove_session_user_password(
        &self,
        session_token: &str,
        current: &str,
    ) -> Result<Option<String>, CoreError> {
        let stored = self.session_password(session_token)?;
        Ok(prove_current_password(stored, current))
    }

    /// O hash da senha do dono da sessão, quando ela está viva e ele, ativo.
    fn session_password(&self, session_token: &str) -> Result<Option<String>, CoreError> {
        let conn = self.conn.read()?;
        conn.query_row(
            "SELECT u.password_hash FROM console_sessions s JOIN console_users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.active = 1",
            params![hash_token(session_token), now_epoch()? as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_err)
    }

    /// Emissão da sessão DENTRO de uma transação que RECONFIRMA a prova:
    /// usuário ainda ativo e hash da senha IGUAL ao que foi provado. Se mudou
    /// (troca de senha concorrente entre provar e emitir), rollback e
    /// `PROOF_STALE` — a sessão nunca nasce com senha antiga.
    ///
    /// Answers whether the user still has to choose a password. It is read here
    /// because a read after the commit could fail with the session already open.
    fn issue_session_if_proof_still_valid(
        &self,
        user_id: i64,
        expected_hash: &str,
        raw_token: &str,
        created_at: u64,
        expires_at: u64,
    ) -> Result<bool, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let (hash, active, must_change_password): (String, bool, bool) = tx
            .query_row(
                "SELECT password_hash, active, must_change_password FROM console_users WHERE id = ?1",
                params![user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(store_err)?
            .ok_or_else(proof_stale_err)?;
        if !active || hash != expected_hash {
            tx.rollback().map_err(store_err)?;
            return Err(proof_stale_err());
        }
        tx.execute(
            "INSERT INTO console_sessions (id, user_id, token_hash, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Uuid::new_v4().simple().to_string(),
                user_id,
                hash_token(raw_token),
                created_at as i64,
                expires_at as i64
            ],
        )
        .map_err(store_err)?;
        tx.commit().map_err(store_err)?;
        Ok(must_change_password)
    }

    /// The session and its user as they are now, in one read.
    fn session_user(&self, raw_token: &str) -> Result<SessionUser, CoreError> {
        let conn = self.conn.read()?;
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT user_id, expires_at FROM console_sessions WHERE token_hash = ?1",
                params![hash_token(raw_token)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(store_err)?;
        let Some((user_id, expires_at)) = row else {
            return Ok(SessionUser::None);
        };
        if expires_at as u64 <= now_epoch()? {
            return Ok(SessionUser::Expired);
        }
        Ok(Self::user_by_id_locked(&conn, user_id)?
            .map_or(SessionUser::None, |user| SessionUser::Live(Box::new(user))))
    }

    /// `true` quando a sessão existia e foi removida (revogação é terminal).
    fn delete_session(&self, raw_token: &str) -> Result<bool, CoreError> {
        let hash = hash_token(raw_token);
        let conn = self.conn.write()?;
        let removed = conn
            .execute(
                "DELETE FROM console_sessions WHERE token_hash = ?1",
                params![hash],
            )
            .map_err(store_err)?;
        Ok(removed > 0)
    }

    /// Sessões vivas (usuário ativo e `expires_at > now`), SEM segredos, em
    /// `created_at DESC, id`, lendo `SESSION_LIST_LIMIT + 1` para sinalizar
    /// `truncated`. `caller_token_hash` (quando a credencial do chamador é
    /// uma sessão) marca `current` — o `token_hash` é lido apenas para essa
    /// comparação e NUNCA sai do store.
    fn list_sessions(
        &self,
        actor: &ConsoleActor,
        now: i64,
    ) -> Result<(Vec<SessionInfo>, bool), CoreError> {
        let mut conn = self.conn.read()?;
        let tx = conn.transaction().map_err(store_err)?;
        let current = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        let caller_token_hash = actor.session_hash.as_deref();
        let conn = &tx;
        let mut stmt = conn
            .prepare(
                "SELECT s.id, s.user_id, u.username, u.role,
                        s.created_at, s.expires_at, s.token_hash,
                        u.permissions, u.namespaces, u.workers
                 FROM console_sessions AS s
                 JOIN console_users AS u ON u.id = s.user_id
                 WHERE s.expires_at > ?1 AND u.active = 1
                 ORDER BY s.created_at DESC, s.id
                 LIMIT ?2",
            )
            .map_err(store_err)?;
        let rows = stmt
            .query_map(params![now, SESSION_LIST_LIMIT as i64 + 1], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            })
            .map_err(store_err)?;
        let mut sessions = Vec::new();
        for row in rows {
            let (
                id,
                user_id,
                username,
                role,
                created_at,
                expires_at,
                token_hash,
                permissions,
                namespaces,
                workers,
            ) = row.map_err(store_err)?;
            let is_root = username.eq_ignore_ascii_case(&self.root_username);
            let target = ApiKeyPrincipal {
                id: user_id as u64,
                name: username.clone(),
                key_prefix: "ses".into(),
                role: role.clone(),
                is_root,
                permissions: parse_scopes(&permissions)?,
                namespaces: parse_scopes(&namespaces)?,
                workers: parse_scopes(&workers)?,
                hosts: None,
                expires_at: None,
                rate_limit: None,
            };
            let own = caller_token_hash.is_some_and(|caller| caller == token_hash);
            let revocable = !own
                && (current.is_root
                    || current.id == target.id
                    || console_actor_can_manage(&current, &target));
            sessions.push(SessionInfo {
                id,
                user_id,
                username,
                role: if is_root { "admin".to_string() } else { role },
                is_root,
                created_at,
                expires_at,
                current: own,
                revocable,
            });
        }
        let truncated = sessions.len() > SESSION_LIST_LIMIT;
        sessions.truncate(SESSION_LIST_LIMIT);
        Ok((sessions, truncated))
    }

    /// Revogação por id com proteção contra self-revoke NO PREDICADO ATÔMICO:
    /// o `DELETE` carrega `token_hash IS NOT ?2` (NULL quando a credencial do
    /// chamador não é sessão), então a própria sessão do chamador nunca sai
    /// por aqui — mesmo se o pré-check da leitura anterior estiver defasado.
    /// O `token_hash` da linha lida não é devolvido ao caller: a comparação
    /// própria/alheia acontece dentro do store.
    fn revoke_session_by_id(
        &self,
        actor: &ConsoleActor,
        session_id: &str,
    ) -> Result<RevokeSessionOutcome, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        let current = Self::revalidate_actor(&tx, actor, &self.root_username)?;
        let caller_token_hash = actor.session_hash.as_deref();
        let target: Option<(String, i64)> = tx
            .query_row(
                "SELECT token_hash, user_id FROM console_sessions WHERE id = ?1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(store_err)?;
        let Some((current_hash, user_id)) = target else {
            return Ok(RevokeSessionOutcome::NotFound);
        };
        if caller_token_hash.is_some_and(|caller| caller == current_hash) {
            return Ok(RevokeSessionOutcome::OwnSession);
        }
        let target = Self::user_by_id_locked(&tx, user_id)
            .map_err(unreadable)?
            .ok_or_else(forbidden_err)?;
        if !current.is_root && current.id != user_id as u64 {
            Self::require_target(&tx, &current, target.id, &self.root_username)?;
        }
        let removed = tx
            .execute(
                "DELETE FROM console_sessions WHERE id = ?1 AND token_hash IS NOT ?2",
                params![session_id, caller_token_hash],
            )
            .map_err(store_err)?;
        tx.commit().map_err(store_err)?;
        if removed == 1 {
            Ok(RevokeSessionOutcome::Revoked)
        } else {
            // Sumiu entre a leitura e o DELETE (logout/expiração em
            // paralelo): o estado honesto é "não existe mais".
            Ok(RevokeSessionOutcome::NotFound)
        }
    }

    /// Troca atômica da senha do dono da sessão + rotação de sessões, com
    /// REVALIDAÇÃO dentro da transação: só altera se (1) a SESSÃO SOLICITANTE
    /// ainda existe e está viva, (2) o usuário está ativo e (3) o hash atual
    /// ainda é o hash provado. Qualquer divergência: rollback integral
    /// (`PROOF_STALE`), o banco não muda.
    fn change_password_and_reissue(
        &self,
        requesting_session: &str,
        expected_hash: &str,
        new_hash: &str,
        raw_token: &str,
        now: i64,
    ) -> Result<(), CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(store_err)?;
        // (1) A sessão que pediu a troca continua viva (não saiu por logout,
        // revogação ou expiração entre a prova e o commit).
        let (user_id, expires_at): (i64, i64) = tx
            .query_row(
                "SELECT user_id, expires_at FROM console_sessions WHERE token_hash = ?1",
                params![hash_token(requesting_session)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(store_err)?
            .ok_or_else(proof_stale_err)?;
        if expires_at <= now {
            // Expirada no meio do caminho: limpa e falha fechado.
            let _ = tx.execute(
                "DELETE FROM console_sessions WHERE token_hash = ?1",
                params![hash_token(requesting_session)],
            );
            tx.rollback().map_err(store_err)?;
            return Err(proof_stale_err());
        }
        // (2)+(3) Usuário ativo e hash ainda é o provado.
        let (hash, active): (String, bool) = tx
            .query_row(
                "SELECT password_hash, active FROM console_users WHERE id = ?1",
                params![user_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(store_err)?
            .ok_or_else(proof_stale_err)?;
        if !active || hash != expected_hash {
            tx.rollback().map_err(store_err)?;
            return Err(proof_stale_err());
        }
        // Aplica de uma vez: novo hash, todas as sessões morrem (a corrente
        // inclusive) e a nova entra.
        tx.execute(
            "UPDATE console_users SET password_hash = ?1, password_changed_at = ?2, must_change_password = 0 WHERE id = ?3",
            params![new_hash, now, user_id],
        )
        .map_err(store_err)?;
        tx.execute(
            "DELETE FROM console_sessions WHERE user_id = ?1",
            params![user_id],
        )
        .map_err(store_err)?;
        tx.execute(
            "INSERT INTO console_sessions (id, user_id, token_hash, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Uuid::new_v4().simple().to_string(),
                user_id,
                hash_token(raw_token),
                now,
                now + SESSION_TTL.as_secs() as i64
            ],
        )
        .map_err(store_err)?;
        tx.commit().map_err(store_err)?;
        Ok(())
    }
}

fn prove_login_password(
    found: Option<(i64, String, bool)>,
    password: &str,
) -> Option<(i64, String)> {
    match found {
        Some((id, hash, true)) => verify_password(password, &hash).then_some((id, hash)),
        _ => {
            dummy_verify(password);
            None
        }
    }
}

fn prove_current_password(stored: Option<String>, current: &str) -> Option<String> {
    let Some(stored) = stored else {
        dummy_verify(current);
        return None;
    };
    verify_password(current, &stored).then_some(stored)
}

/// Serviço que o `ControlAuth` e os handlers enxergam: login/logout/troca de
/// senha + autenticação de sessão + gestão de usuários adicionais
/// (root-only) + disponibilidade (sem segredos). Os cálculos Argon2 têm um
/// limite compartilhado de slots (`hash_slots`) — nunca fila ilimitada.
pub struct ConsoleAuthService {
    store: Arc<SqliteConsoleStore>,
    limiter: LoginLimiter,
    /// Limite compartilhado de cálculos Argon2 simultâneos (login, troca de
    /// senha, criação/reset de usuário): cada hash reserva ~19 MiB, então o
    /// teto também é teto de memória.
    hash_slots: Arc<Semaphore>,
    hash_acquire_timeout: Duration,
    /// Cálculos de senha em voo agora e o pico observado desde o start do
    /// serviço (diagnóstico do teto — ver `max_observed_hash_concurrency`).
    hash_in_flight: Arc<AtomicUsize>,
    hash_peak: Arc<AtomicUsize>,
}

impl ConsoleAuthService {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        Self::open_with_root_username(path, ROOT_USERNAME)
    }

    /// Whether `root_username` can be the root of the store at `path`, without
    /// creating or changing it. The start asks before it opens any store.
    pub fn check_root_username(
        path: impl AsRef<Path>,
        root_username: &str,
    ) -> Result<(), CoreError> {
        validate_root_username(root_username)?;
        if is_default_root_name(root_username) {
            return Ok(());
        }
        SqliteConsoleStore::check_root_account(path.as_ref(), root_username)
    }

    /// Open with a configured root account name (`EDGER_ROOT_USERNAME`).
    /// A non-default name must already exist and be active; the open fails
    /// before writing display data when it does not.
    pub fn open_with_root_username(
        path: impl AsRef<Path>,
        root_username: &str,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            store: Arc::new(SqliteConsoleStore::open_with_root(path, root_username)?),
            limiter: LoginLimiter::default_policy(),
            hash_slots: Arc::new(Semaphore::new(HASH_CONCURRENCY)),
            hash_acquire_timeout: HASH_ACQUIRE_TIMEOUT,
            hash_in_flight: Arc::new(AtomicUsize::new(0)),
            hash_peak: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn in_memory() -> Result<Self, CoreError> {
        Self::in_memory_with_root_username(ROOT_USERNAME)
    }

    pub fn in_memory_with_root_username(root_username: &str) -> Result<Self, CoreError> {
        Ok(Self {
            store: Arc::new(SqliteConsoleStore::in_memory_with_root(root_username)?),
            limiter: LoginLimiter::default_policy(),
            hash_slots: Arc::new(Semaphore::new(HASH_CONCURRENCY)),
            hash_acquire_timeout: HASH_ACQUIRE_TIMEOUT,
            hash_in_flight: Arc::new(AtomicUsize::new(0)),
            hash_peak: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// The configured root account name (default `root`).
    pub fn root_username(&self) -> &str {
        &self.store.root_username
    }

    /// Limitador configurável (janela + budget) — usado por testes que
    /// precisam esgotar o budget sem pagar dezenas de Argon2.
    pub fn in_memory_with_limiter(
        window: Duration,
        max_failures: usize,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            store: Arc::new(SqliteConsoleStore::in_memory()?),
            limiter: LoginLimiter::new(window, max_failures),
            hash_slots: Arc::new(Semaphore::new(HASH_CONCURRENCY)),
            hash_acquire_timeout: HASH_ACQUIRE_TIMEOUT,
            hash_in_flight: Arc::new(AtomicUsize::new(0)),
            hash_peak: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Run `work`, which only reads the store, away from the threads of the
    /// runtime. The methods of this service that are not `async` block the
    /// thread: asynchronous code calls them only here or in [`Self::writing`].
    pub(crate) async fn reading<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        let (turn, console) = (self.store.conn.read_turn().await?, Arc::clone(self));
        turn.run(move || work(&console)).await
    }

    /// The same for `work` that writes.
    pub(crate) async fn writing<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        let (turn, console) = (self.store.conn.write_turn().await?, Arc::clone(self));
        turn.run(move || work(&console)).await
    }

    /// Concorrência máxima de cálculos de senha (testes do limite).
    pub fn with_hash_concurrency(mut self, slots: usize) -> Self {
        self.hash_slots = Arc::new(Semaphore::new(slots.max(1)));
        self
    }

    /// Timeout para conseguir um slot de cálculo (testes do limite).
    pub fn with_hash_acquire_timeout(mut self, timeout: Duration) -> Self {
        self.hash_acquire_timeout = timeout;
        self
    }

    /// Slots compartilhados de cálculo de senha (testes do limite).
    pub fn hash_slots(&self) -> &Arc<Semaphore> {
        &self.hash_slots
    }

    /// Pico de cálculos de senha Argon2 simultâneos observado desde o start
    /// do serviço (login, troca de senha e criação/reset de usuário
    /// compartilham o mesmo limite de slots): diagnóstico operacional do
    /// teto de concorrência — com `with_hash_concurrency(n)`, nunca excede
    /// `n` (o slot é reservado ANTES do cálculo); abaixo de `n` é falta de
    /// demanda, nunca fila sem limite.
    pub fn max_observed_hash_concurrency(&self) -> usize {
        self.hash_peak.load(Ordering::Relaxed)
    }

    /// Semeia `root` SOMENTE quando o usuário `root` AINDA NÃO EXISTE e há
    /// senha de semente — operadores criados antes (pelo root token) NÃO
    /// bloqueiam a semente (a regra não é "banco vazio"). O hash de um root
    /// existente NUNCA é sobrescrito (nova semente em root presente é
    /// ignorada). `false` = não semeou (root já existe ou sem semente) —
    /// nunca erro.
    pub fn seed_root_if_empty(&self, password: Option<&str>) -> Result<bool, CoreError> {
        // The seed only ever creates the default `root` account. A chosen
        // root account is never created, and the seed is never used for it.
        if !is_default_root_name(&self.store.root_username) {
            return Ok(false);
        }
        if self.store.root_user()?.is_some() {
            return Ok(false);
        }
        let Some(password) = password else {
            return Ok(false);
        };
        validate_password_policy(password)?;
        self.store.insert_root(password)
    }

    /// Existe usuário `root` no store (a semente do boot fechou o gate de
    /// open mode; a UI usa para saber se o modo senha existe).
    pub fn has_root_user(&self) -> Result<bool, CoreError> {
        Ok(self.store.root_user()?.is_some())
    }

    /// Autenticação por senha disponível: root existe E está ativo.
    pub fn password_enabled(&self) -> Result<bool, CoreError> {
        match self.store.root_user()? {
            Some((_, _, active)) => Ok(active),
            None => Ok(false),
        }
    }

    /// Login: budget por IP real, PROVA da senha (Argon2, custo igualado —
    /// real ou dummy) e emissão da sessão em transação que reconfirma a
    /// prova. Funciona para o root E para usuários adicionais (username
    /// case-insensitive). A senha NUNCA aparece em log.
    pub fn login(
        &self,
        client_ip: IpAddr,
        username: &str,
        password: &str,
    ) -> Result<String, ConsoleAuthError> {
        if let Some(retry) = self.limiter.check(client_ip) {
            return Err(ConsoleAuthError::RateLimited(retry));
        }
        let username = username.trim();
        if let Err(message) = check_login_input(username, password) {
            return Err(ConsoleAuthError::InvalidRequest(message));
        }
        // Fase 1: provar a senha FORA da transação de escrita.
        self.finish_login(client_ip, self.store.prove_password(username, password))
            .map(|(token, _)| token)
    }

    /// Login via HTTP: a prova Argon2 roda na pool de blocking (`spawn_blocking`)
    /// SOB O LIMITE COMPARTILHADO de slots de hash — nunca na thread do
    /// runtime, nunca sem limite. Sem slot no tempo do timeout: `Busy`
    /// (503 no handler — falha fechada, o cálculo não anda).
    pub async fn login_async(
        self: &Arc<Self>,
        client_ip: IpAddr,
        username: &str,
        password: &str,
    ) -> Result<(String, bool), ConsoleAuthError> {
        if let Some(retry) = self.limiter.check(client_ip) {
            return Err(ConsoleAuthError::RateLimited(retry));
        }
        let username = username.trim();
        if let Err(message) = check_login_input(username, password) {
            return Err(ConsoleAuthError::InvalidRequest(message));
        }
        let username = username.to_string();
        let password = password.to_string();
        let found = self
            .reading(move |console| console.store.user_by_username(&username))
            .await
            .map_err(ConsoleAuthError::Store)?;
        let permit = match self.acquire_hash_slot().await {
            Ok(permit) => permit,
            Err(_) => return Err(ConsoleAuthError::Busy),
        };
        // O slot vai junto com o cálculo (solto no closure, no fim do
        // Argon2): futuro descartado não libera o slot antes do cálculo.
        let proof = self
            .spawn_password_calculation(permit, move || prove_login_password(found, &password))
            .await
            .map_err(|err| {
                CoreError::new("STORE_ERROR", format!("password proof task failed: {err}"))
            });
        if !matches!(proof, Ok(Some(_))) {
            // Nothing to write: the refusal does not wait, and always counts.
            return self.finish_login(client_ip, proof);
        }
        self.writing(move |console| Ok(console.finish_login(client_ip, proof)))
            .await
            .map_err(ConsoleAuthError::Store)?
    }

    /// Fase 2 do login: token novo + emissão reconfirmando a prova (usuário
    /// ativo + hash idêntico). Se a senha mudou entre as fases, falha
    /// genérica SEM sessão.
    fn finish_login(
        &self,
        client_ip: IpAddr,
        proof: Result<Option<(i64, String)>, CoreError>,
    ) -> Result<(String, bool), ConsoleAuthError> {
        let (user_id, expected_hash) = match proof {
            Ok(Some(proof)) => proof,
            Ok(None) => {
                self.limiter.record_failure(client_ip);
                return Err(ConsoleAuthError::InvalidCredentials);
            }
            Err(err) => return Err(ConsoleAuthError::Store(err)),
        };
        let token = new_session_token().map_err(ConsoleAuthError::Store)?;
        let now = now_epoch().map_err(ConsoleAuthError::Store)?;
        match self.store.issue_session_if_proof_still_valid(
            user_id,
            &expected_hash,
            &token,
            now,
            now + SESSION_TTL.as_secs(),
        ) {
            Ok(must_change_password) => Ok((token, must_change_password)),
            Err(err) if err.code == "PROOF_STALE" => {
                self.limiter.record_failure(client_ip);
                Err(ConsoleAuthError::InvalidCredentials)
            }
            Err(err) => Err(ConsoleAuthError::Store(err)),
        }
    }

    /// Sessão -> principal a partir do estado ATUAL do usuário (a linha é
    /// relida em cada request — sem cache): desativação ou redução de escopo
    /// valem na hora, sem principal antigo com permissões ampliadas. O root
    /// resolve sempre para `root_principal()` (contrato da fatia root);
    /// usuários adicionais carregam exatamente as permissões/escopos
    /// gravados, com `is_root=false`.
    ///
    /// Only a session that is not there is `None`: a store that cannot be read is
    /// an error. An expired session is removed when nothing else is being written,
    /// and otherwise at the next start: it is refused either way.
    pub(crate) async fn authenticate_session_async(
        self: &Arc<Self>,
        raw_token: &str,
    ) -> Result<Option<ApiKeyPrincipal>, CoreError> {
        if !raw_token.starts_with(SESSION_PREFIX) {
            return Ok(None);
        }
        let token = raw_token.to_owned();
        let found = self
            .reading(move |console| console.store.session_user(&token))
            .await
            .map_err(unreadable)?;
        Ok(match found {
            SessionUser::Live(user) => user
                .active
                .then(|| user_principal(&user, &self.store.root_username)),
            SessionUser::None => None,
            SessionUser::Expired => {
                if let Some(turn) = self.store.conn.free_write_turn() {
                    let (console, token) = (Arc::clone(self), raw_token.to_owned());
                    turn.run_aside(move || console.store.delete_session(&token).map(drop))
                        .await;
                }
                None
            }
        })
    }

    /// The same read as [`Self::authenticate_session_async`], for the tests that
    /// are not asynchronous.
    #[cfg(test)]
    pub fn authenticate_session(&self, raw_token: &str) -> Option<ApiKeyPrincipal> {
        if !raw_token.starts_with(SESSION_PREFIX) {
            return None;
        }
        match self.store.session_user(raw_token).unwrap() {
            SessionUser::Live(user) => user
                .active
                .then(|| user_principal(&user, &self.store.root_username)),
            SessionUser::None => None,
            SessionUser::Expired => {
                self.store.delete_session(raw_token).unwrap();
                None
            }
        }
    }

    pub fn session_must_change_password(&self, raw_token: &str) -> Result<bool, CoreError> {
        let conn = self.store.conn.read()?;
        conn.query_row(
            "SELECT u.must_change_password FROM console_sessions s JOIN console_users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2 AND u.active = 1",
            params![hash_token(raw_token), now_epoch()? as i64], |row| row.get(0),
        ).optional().map_err(store_err)?.ok_or_else(|| CoreError::new("UNAUTHORIZED", "missing or invalid API key"))
    }

    pub fn verified_actor(
        &self,
        principal: &ApiKeyPrincipal,
        credential: Option<&str>,
    ) -> Result<ConsoleActor, CoreError> {
        if !console_actor_is_manager(principal) {
            return Err(forbidden_err());
        }
        let actor = ConsoleActor {
            principal: principal.clone(),
            session_hash: credential
                .filter(|token| token.starts_with(SESSION_PREFIX))
                .map(hash_token),
        };
        let conn = self.store.conn.read()?;
        SqliteConsoleStore::revalidate_actor(&conn, &actor, &self.store.root_username)?;
        Ok(actor)
    }

    /// Revoga a sessão do token (terminal: a linha sai do banco). `false` =
    /// não era sessão viva.
    pub fn logout(&self, raw_token: &str) -> Result<bool, CoreError> {
        if !raw_token.starts_with(SESSION_PREFIX) {
            return Ok(false);
        }
        self.store.delete_session(raw_token)
    }

    /// Sessões vivas (usuário ativo e não expiradas) SEM segredos, em
    /// `createdAt desc, id`, com teto de `SESSION_LIST_LIMIT` (o store lê
    /// `+1` e sinaliza `truncated`). Quando a credencial do chamador é uma
    /// sessão (`ses-…`), `current` marca a linha dela pela comparação de
    /// hash — o hash nunca sai do store e credencial que não é sessão (root
    /// token estático, `egk_`) não tem sessão corrente.
    pub fn list_sessions(
        &self,
        actor: &ConsoleActor,
    ) -> Result<(Vec<SessionInfo>, bool), CoreError> {
        let now = now_epoch()? as i64;
        self.store.list_sessions(actor, now)
    }

    /// Revoga por id uma sessão ALHEIA à credencial do chamador: a própria
    /// sessão é `OwnSession` (403 no handler — ela só sai pelo logout), id
    /// inexistente é `NotFound` e a revogação apaga a linha (a autenticação
    /// daquele token morre na hora). O id é validado pelo caller (32 hex
    /// minúsculos) e o SQL é parametrizado; a proteção contra self-revoke
    /// vive no predicado atômico do DELETE por `token_hash`.
    pub fn revoke_session_by_id(
        &self,
        actor: &ConsoleActor,
        session_id: &str,
    ) -> Result<RevokeSessionOutcome, CoreError> {
        self.store.revoke_session_by_id(actor, session_id)
    }

    /// Troca a senha do dono da sessão: valida a atual (prova contra o
    /// usuário da sessão, mesmo budget por IP do login) e a nova (política
    /// forte), rotaciona TODAS as sessões do usuário e devolve o NOVO token.
    /// A transação revalida a sessão solicitante e o hash provado; falha não
    /// altera o banco. Funciona para qualquer usuário de sessão (root ou
    /// adicional) — sem depender de nome root.
    pub fn change_password(
        &self,
        client_ip: IpAddr,
        session_token: &str,
        current: &str,
        new: &str,
    ) -> Result<String, ConsoleAuthError> {
        if let Some(retry) = self.limiter.check(client_ip) {
            return Err(ConsoleAuthError::RateLimited(retry));
        }
        if current.is_empty() || current.chars().count() > PASSWORD_MAX_LEN {
            return Err(ConsoleAuthError::InvalidRequest(
                "current password is required".into(),
            ));
        }
        validate_password_policy(new)
            .map_err(|err| ConsoleAuthError::InvalidRequest(err.message.clone()))?;
        // Fase 1: provar a senha atual do dono da sessão e capturar o
        // hash-âncora.
        let expected_hash = match self
            .store
            .prove_session_user_password(session_token, current)
        {
            Ok(Some(hash)) => hash,
            Ok(None) => {
                self.limiter.record_failure(client_ip);
                return Err(ConsoleAuthError::InvalidCredentials);
            }
            Err(err) => return Err(ConsoleAuthError::Store(err)),
        };
        if current == new {
            return Err(ConsoleAuthError::InvalidRequest(
                "new password must differ from the current one".into(),
            ));
        }
        let new_hash = hash_password(new).map_err(ConsoleAuthError::Store)?;
        self.change_password_finalize(session_token, &expected_hash, &new_hash)
    }

    /// Troca de senha via HTTP (qualquer usuário de sessão): as DUAS
    /// operações Argon2 (verificar a atual + hash da nova) rodam na pool de
    /// blocking sob UM slot do limite compartilhado; o commit final (levo)
    /// fica fora do slot. Sem slot no tempo do timeout: `Busy`.
    pub async fn change_password_async(
        self: &Arc<Self>,
        client_ip: IpAddr,
        session_token: &str,
        current: &str,
        new: &str,
    ) -> Result<String, ConsoleAuthError> {
        if let Some(retry) = self.limiter.check(client_ip) {
            return Err(ConsoleAuthError::RateLimited(retry));
        }
        if current.is_empty() || current.chars().count() > PASSWORD_MAX_LEN {
            return Err(ConsoleAuthError::InvalidRequest(
                "current password is required".into(),
            ));
        }
        validate_password_policy(new)
            .map_err(|err| ConsoleAuthError::InvalidRequest(err.message.clone()))?;
        let same_password = current == new;
        let session_token = session_token.to_string();
        let current = current.to_string();
        let new = new.to_string();
        let session_owned = session_token.to_string();
        let stored = self
            .reading(move |console| console.store.session_password(&session_owned))
            .await
            .map_err(ConsoleAuthError::Store)?;
        let permit = match self.acquire_hash_slot().await {
            Ok(permit) => permit,
            Err(_) => return Err(ConsoleAuthError::Busy),
        };
        // O slot vai junto com o cálculo (solto no closure, no fim do
        // Argon2): futuro descartado não libera o slot antes do cálculo.
        let heavy = self
            .spawn_password_calculation(
                permit,
                move || -> Result<Option<(String, String)>, CoreError> {
                    let Some(expected_hash) = prove_current_password(stored, &current) else {
                        return Ok(None);
                    };
                    Ok(Some((
                        expected_hash,
                        if same_password {
                            String::new()
                        } else {
                            hash_password(&new)?
                        },
                    )))
                },
            )
            .await
            .map_err(|err| {
                CoreError::new("STORE_ERROR", format!("password change task failed: {err}"))
            });
        let heavy = heavy.map_err(ConsoleAuthError::Store)?;
        let Some((expected_hash, new_hash)) = heavy.map_err(ConsoleAuthError::Store)? else {
            self.limiter.record_failure(client_ip);
            return Err(ConsoleAuthError::InvalidCredentials);
        };
        if same_password {
            return Err(ConsoleAuthError::InvalidRequest(
                "new password must differ from the current one".into(),
            ));
        }
        self.writing(move |console| {
            Ok(console.change_password_finalize(&session_token, &expected_hash, &new_hash))
        })
        .await
        .map_err(ConsoleAuthError::Store)?
    }

    /// Fase 2 da troca: token novo + transação que revalida a sessão
    /// solicitante e a prova ANTES de qualquer escrita (sessão
    /// revogada/expirada ou hash trocado entre as fases => falha genérica,
    /// banco intacto).
    fn change_password_finalize(
        &self,
        session_token: &str,
        expected_hash: &str,
        new_hash: &str,
    ) -> Result<String, ConsoleAuthError> {
        let token = new_session_token().map_err(ConsoleAuthError::Store)?;
        let now = now_epoch().map_err(ConsoleAuthError::Store)? as i64;
        match self.store.change_password_and_reissue(
            session_token,
            expected_hash,
            new_hash,
            &token,
            now,
        ) {
            Ok(()) => Ok(token),
            Err(err) if err.code == "PROOF_STALE" => Err(ConsoleAuthError::InvalidCredentials),
            Err(err) => Err(ConsoleAuthError::Store(err)),
        }
    }

    // ------------------------------------------------------------------
    // Gestão de usuários adicionais por root/admin: metadados SEM
    // hash/senha, transações que revogam sessões na mesma escrita e
    // validação de catálogo/escopos ANTES de gastar hash ou persistir.
    // ------------------------------------------------------------------

    pub fn list_users(&self, actor: &ConsoleActor) -> Result<Vec<ConsoleUserInfo>, CoreError> {
        self.store.list_users(actor)
    }

    /// Creation: validates name/password/permissions (400 before any hash is
    /// spent), hashes under the shared cap and inserts; a duplicate username
    /// is `USERNAME_TAKEN` (409). The default role is `operator`. With the
    /// password absent from the request, EdgeR generates a temporary one
    /// (after the refusals above, before the hash) and returns it once in
    /// `temporary_password` (EDG-221).
    pub async fn create_user(
        self: &Arc<Self>,
        actor: &ConsoleActor,
        request: &ConsoleUserCreate,
    ) -> Result<IssuedConsoleUser, CoreError> {
        let (actor, request) = (actor.clone(), request.clone());
        let (by, asked) = (actor.clone(), request.clone());
        self.reading(move |console| {
            let (actor, request) = (&by, &asked);
            let conn = console.store.conn.read()?;
            let current =
                SqliteConsoleStore::revalidate_actor(&conn, actor, &console.store.root_username)?;
            validate_console_role(&current, request.role.as_deref(), false)?;
            validate_user_grant(
                &current,
                &request.username,
                &request.permissions,
                &request.namespaces,
                &request.workers,
            )
        })
        .await?;
        let (password, generated) = password_for_request(request.password.as_deref())?;
        let password_hash = self.hash_password_limited(&password).await?;
        let now = now_epoch()? as i64;
        let user = self
            .writing(move |console| {
                console
                    .store
                    .create_user_record(&actor, &request, &password_hash, now)
            })
            .await?;
        Ok(IssuedConsoleUser {
            user,
            temporary_password: generated.then_some(password),
        })
    }

    pub fn update_user(
        &self,
        actor: &ConsoleActor,
        id: i64,
        patch: &ConsoleUserPatch,
    ) -> Result<ConsoleUserInfo, CoreError> {
        let now = now_epoch()? as i64;
        self.store.update_user_tx(actor, id, patch, now)
    }

    /// Reset: the caller's password goes through the policy as before; with
    /// no password in the body EdgeR generates a temporary one (after the
    /// actor/target refusals, before the hash) and returns it once in
    /// `temporary_password` (EDG-221).
    pub async fn reset_user_password(
        self: &Arc<Self>,
        actor: &ConsoleActor,
        id: i64,
        password: Option<&str>,
    ) -> Result<IssuedConsoleUser, CoreError> {
        let actor = actor.clone();
        let by = actor.clone();
        self.reading(move |console| {
            let conn = console.store.conn.read()?;
            let current =
                SqliteConsoleStore::revalidate_actor(&conn, &by, &console.store.root_username)?;
            SqliteConsoleStore::require_target(&conn, &current, id, &console.store.root_username)
                .map(drop)
        })
        .await?;
        let (password, generated) = password_for_request(password)?;
        let new_hash = self.hash_password_limited(&password).await?;
        let now = now_epoch()? as i64;
        let user = self
            .writing(move |console| {
                console
                    .store
                    .reset_user_password_tx(&actor, id, &new_hash, now)
            })
            .await?;
        Ok(IssuedConsoleUser {
            user,
            temporary_password: generated.then_some(password),
        })
    }

    pub fn delete_user(&self, actor: &ConsoleActor, id: i64) -> Result<(), CoreError> {
        self.store.delete_user_tx(actor, id)
    }

    /// Spawn na pool de blocking com a contagem de hashes em voo E com o
    /// slot do limite: o `OwnedSemaphorePermit` é MOVIDO para dentro do
    /// closure e só é solto quando o cálculo termina, junto com o guard do
    /// contador — se o futuro que espera for descartado no meio (cliente
    /// desconectou), o Argon2 continua rodando na pool e o slot continua
    /// preso, então conexões abandonadas não empurram os cálculos
    /// simultâneos além do teto. O closure SEMPRE chega ao fim
    /// (`spawn_blocking` não cancela) e o decremento fecha por `Drop`,
    /// então o contador acerta mesmo se o trabalho panica.
    fn spawn_password_calculation<R>(
        &self,
        permit: OwnedSemaphorePermit,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> tokio::task::JoinHandle<R>
    where
        R: Send + 'static,
    {
        let in_flight = Arc::clone(&self.hash_in_flight);
        let peak = Arc::clone(&self.hash_peak);
        tokio::task::spawn_blocking(move || {
            let running = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            let guard = HashInFlightGuard(in_flight);
            peak.fetch_max(running, Ordering::Relaxed);
            let result = work();
            // Slot e contador saem JUNTOS, no fim do CÁLCULO (não no futuro
            // que espera): descarte do futuro não libera o slot antes.
            drop(guard);
            drop(permit);
            result
        })
    }

    /// Slot do limite compartilhado de cálculos Argon2; sem slot no tempo do
    /// timeout, `CONSOLE_BUSY` (o cálculo não anda — nunca autentica).
    async fn acquire_hash_slot(&self) -> Result<OwnedSemaphorePermit, CoreError> {
        match tokio::time::timeout(
            self.hash_acquire_timeout,
            Arc::clone(&self.hash_slots).acquire_owned(),
        )
        .await
        {
            Ok(permit) => permit.map_err(|err| {
                CoreError::new("CONSOLE_BUSY", format!("hash slot unavailable: {err}"))
            }),
            Err(_) => Err(CoreError::new(
                "CONSOLE_BUSY",
                "too many concurrent password calculations",
            )),
        }
    }

    /// Hash Argon2 na pool de blocking sob o limite compartilhado (mesmo
    /// teto dos logins): criação/reset de usuário não pode abrir fila
    /// ilimitada de hashes de ~19 MiB.
    async fn hash_password_limited(&self, password: &str) -> Result<String, CoreError> {
        let password = password.to_string();
        let permit = self.acquire_hash_slot().await?;
        // O slot vai junto com o cálculo (solto no closure, no fim do
        // Argon2): futuro descartado não libera o slot antes do cálculo.
        let result = self
            .spawn_password_calculation(permit, move || hash_password(&password))
            .await
            .map_err(|err| {
                CoreError::new("STORE_ERROR", format!("password hash task failed: {err}"))
            })?;
        result
    }
}

/// Fecha o contador de hashes em voo em QUALQUER saída do cálculo (sucesso,
/// erro ou panic): o `spawn_blocking` sempre executa o closure até o fim,
/// então o pico observado nunca infla por tarefa descartada.
struct HashInFlightGuard(Arc<AtomicUsize>);

impl Drop for HashInFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn now_epoch() -> Result<u64, CoreError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|err| store_err(err.to_string()))
}

/// Limites de entrada do login (antes do budget e do Argon2): username
/// trimado vazio, username/senha acima do teto, senha vazia.
fn check_login_input(username: &str, password: &str) -> Result<(), String> {
    if username.is_empty()
        || username.chars().count() > USERNAME_MAX_LEN
        || password.is_empty()
        || password.chars().count() > PASSWORD_MAX_LEN
    {
        return Err("username and password are required".to_string());
    }
    Ok(())
}

fn json_array(values: &[String]) -> Result<String, CoreError> {
    serde_json::to_string(values).map_err(|err| store_err(err.to_string()))
}

/// Escopos/permissões gravados como JSON array de strings; parse corrompido
/// é STORE_ERROR (falha fechada — nunca principal parcial).
fn parse_scopes(raw: &str) -> Result<Vec<String>, CoreError> {
    let values: Vec<String> =
        serde_json::from_str(raw).map_err(|err| store_err(err.to_string()))?;
    Ok(values)
}

/// Adiciona a coluna à `console_users` apenas se ausente (migração
/// idempotente — reabrir não repete o ALTER).
fn ensure_column(
    conn: &Connection,
    columns: &HashSet<String>,
    name: &str,
    ddl: &str,
) -> Result<(), CoreError> {
    if !columns.contains(name) {
        conn.execute(&format!("ALTER TABLE console_users ADD COLUMN {ddl}"), [])
            .map_err(store_err)?;
    }
    Ok(())
}

fn username_taken_err() -> CoreError {
    CoreError::new("USERNAME_TAKEN", "username is already in use")
}

fn forbidden_err() -> CoreError {
    CoreError::new("FORBIDDEN", "forbidden")
}

fn user_not_found_err(id: i64) -> CoreError {
    CoreError::new("NOT_FOUND", format!("console user {id} not found"))
}

fn user_immutable_err() -> CoreError {
    CoreError::new(
        "USER_IMMUTABLE",
        "the reserved root user cannot be modified",
    )
}

/// Prova de senha/sessão obsoleta entre a verificação e a escrita (troca de
/// senha ou revogação concorrente): o banco é rejeitado SEM alteração.
fn proof_stale_err() -> CoreError {
    CoreError::new(
        "PROOF_STALE",
        "password proof or session is no longer valid",
    )
}

/// (EDG-157) The answer when what decides the access could not be read: neither
/// yes nor no. Any other refusal stays as it is.
pub(crate) fn unreadable(err: CoreError) -> CoreError {
    if err.code == "STORE_ERROR" {
        CoreError::new("CONSOLE_STORE_UNAVAILABLE", err.message)
    } else {
        err
    }
}

fn store_err<E: std::fmt::Display>(err: E) -> CoreError {
    CoreError::new("STORE_ERROR", err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use edger_core::principal_has_permission;
    use rusqlite::params as raw_params;

    const STRONG: &str = "Str0ng!Passw0rd";
    const STRONG_2: &str = "An0ther!Passw0rd";
    const OP_PASSWORD: &str = "Op3rator!Passw0rd";

    fn ip_a() -> IpAddr {
        IpAddr::from([10u8, 0, 0, 1])
    }

    fn ip_b() -> IpAddr {
        IpAddr::from([10u8, 0, 0, 2])
    }

    /// Enough for the first read of a call that then waits for the hash slot.
    const READ_AND_WAITING: Duration = Duration::from_millis(500);

    fn seeded() -> ConsoleAuthService {
        let service = ConsoleAuthService::in_memory().unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        service
    }

    fn root_actor() -> ConsoleActor {
        ConsoleActor {
            principal: root_principal(),
            session_hash: None,
        }
    }

    fn actor_for(credential: Option<&str>) -> ConsoleActor {
        ConsoleActor {
            principal: root_principal(),
            session_hash: credential.map(hash_token),
        }
    }

    #[tokio::test]
    async fn console_admin_store_revalidates_actor_after_hash_and_target_before_write() {
        let service = Arc::new(seeded());
        let root = root_actor();
        let request = ConsoleUserCreate {
            username: "manager".into(),
            password: Some(OP_PASSWORD.into()),
            role: Some("admin".into()),
            permissions: vec!["workers:read".into()],
            namespaces: vec!["@acme".into()],
            workers: vec!["hello".into()],
        };
        let manager = service.create_user(&root, &request).await.unwrap().user;
        assert!(manager.must_change_password);
        let pending = service.login(ip_a(), "manager", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&pending).unwrap();
        assert_eq!(
            service
                .verified_actor(&principal, Some(&pending))
                .unwrap_err()
                .code,
            "PASSWORD_CHANGE_REQUIRED"
        );
        let token = service
            .change_password(ip_a(), &pending, OP_PASSWORD, STRONG_2)
            .unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        let actor = service.verified_actor(&principal, Some(&token)).unwrap();
        let target = service
            .create_user(
                &actor,
                &ConsoleUserCreate {
                    username: "target".into(),
                    role: None,
                    ..request.clone()
                },
            )
            .await
            .unwrap()
            .user;
        assert!(target.manageable);
        // A prova do ator fica obsoleta no limite entre hash e escrita.
        service.logout(&token).unwrap();
        let err = service
            .store
            .reset_user_password_tx(
                &actor,
                target.id,
                &hash_password(STRONG).unwrap(),
                now_epoch().unwrap() as i64,
            )
            .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let fresh = service.login(ip_a(), "manager", STRONG_2).unwrap();
        let actor = service
            .verified_actor(&service.authenticate_session(&fresh).unwrap(), Some(&fresh))
            .unwrap();
        let target_token = service.login(ip_a(), "target", OP_PASSWORD).unwrap();
        service
            .update_user(
                &root,
                target.id,
                &ConsoleUserPatch {
                    role: Some("admin".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            service.authenticate_session(&target_token).unwrap().role,
            "admin"
        );
        assert_eq!(
            service.delete_user(&actor, target.id).unwrap_err().code,
            "FORBIDDEN"
        );
        assert!(service
            .list_users(&root)
            .unwrap()
            .iter()
            .any(|user| user.id == target.id));
        service
            .update_user(
                &root,
                target.id,
                &ConsoleUserPatch {
                    role: Some("operator".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(service.authenticate_session(&target_token).is_none());
    }

    /// The hash is from another implementation of Argon2 (OpenSSL), with the
    /// parameters of the passwords that are already in the database.
    #[test]
    fn a_password_stored_before_still_matches() {
        let stored = "$argon2id$v=19$m=19456,t=2,p=1$ZWRnZXItc2FsdC0xNmJ5dA$TsfR9bDAxL7krEJGtMKSeAormWWw1yeObPnFKxCF7Vk";
        assert!(verify_password("a password from before", stored));
        assert!(!verify_password("a password from  before", stored));
        let new = hash_password("another").unwrap();
        assert!(new.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{new}");
    }

    #[test]
    fn a_stored_scope_that_no_app_can_match_does_not_block_the_other_changes() {
        let service = seeded();
        let id = operator_user_id(&service);
        service
            .store
            .conn
            .write()
            .unwrap()
            .execute(
                "UPDATE console_users SET workers = '[\"my shop\"]' WHERE id = ?1",
                [id],
            )
            .unwrap();
        let edit = |workers: &[&str]| {
            service.update_user(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    permissions: Some(vec!["files:read".into()]),
                    workers: Some(workers.iter().map(|entry| entry.to_string()).collect()),
                    ..Default::default()
                },
            )
        };
        assert_eq!(edit(&["my shop"]).unwrap().workers, ["my shop"]);
        let error = edit(&["my shop", "her shop"]).unwrap_err();
        assert_eq!(error.code, "VALIDATION_ERROR");
        assert!(error.message.contains("her shop"), "{}", error.message);
    }

    #[test]
    fn temporary_password_requires_different_password_and_clears_on_rotation() {
        let service = seeded();
        let id = operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        assert!(service.session_must_change_password(&token).unwrap());
        assert!(
            matches!(service.change_password(ip_a(), &token, OP_PASSWORD, OP_PASSWORD), Err(ConsoleAuthError::InvalidRequest(message)) if message == "new password must differ from the current one")
        );
        let rotated = service
            .change_password(ip_a(), &token, OP_PASSWORD, STRONG_2)
            .unwrap();
        assert!(!service.session_must_change_password(&rotated).unwrap());
        assert!(service.authenticate_session(&token).is_none());
        assert!(
            !service
                .list_users(&root_actor())
                .unwrap()
                .iter()
                .find(|user| user.id == id)
                .unwrap()
                .must_change_password
        );
        let reset = service
            .store
            .reset_user_password_tx(
                &root_actor(),
                id,
                &hash_password(STRONG).unwrap(),
                now_epoch().unwrap() as i64,
            )
            .unwrap();
        assert!(reset.must_change_password);
        assert!(service.authenticate_session(&rotated).is_none());
        let pending = service.login(ip_a(), "alice", STRONG).unwrap();
        assert!(service.session_must_change_password(&pending).unwrap());
    }

    #[tokio::test]
    async fn reset_rechecks_actor_and_target_across_async_hash_boundary() {
        for change in [
            "session",
            "role",
            "active",
            "permissions",
            "namespaces",
            "workers",
            "pending",
            "target_role",
            "target_scope",
            "control",
        ] {
            let service = Arc::new(seeded().with_hash_concurrency(1));
            let request = ConsoleUserCreate {
                username: "manager".into(),
                password: Some(OP_PASSWORD.into()),
                role: Some("admin".into()),
                permissions: vec!["workers:read".into()],
                namespaces: vec!["@acme".into()],
                workers: vec!["hello".into()],
            };
            let manager = service
                .create_user(&root_actor(), &request)
                .await
                .unwrap()
                .user;
            let pending = service.login(ip_a(), "manager", OP_PASSWORD).unwrap();
            let token = service
                .change_password(ip_a(), &pending, OP_PASSWORD, STRONG_2)
                .unwrap();
            let actor = service
                .verified_actor(&service.authenticate_session(&token).unwrap(), Some(&token))
                .unwrap();
            let target = service
                .create_user(
                    &actor,
                    &ConsoleUserCreate {
                        username: "target".into(),
                        role: None,
                        ..request
                    },
                )
                .await
                .unwrap()
                .user;
            let old_hash = service.store.user_by_username("target").unwrap().unwrap().1;
            let permit = service.hash_slots.clone().acquire_owned().await.unwrap();
            let reset = service.reset_user_password(&actor, target.id, Some(STRONG));
            let mut reset = std::pin::pin!(reset);
            // A chamada já leu ator/alvo e parou no slot, antes do hash.
            let early = tokio::time::timeout(READ_AND_WAITING, reset.as_mut()).await;
            assert!(early.is_err(), "{early:?}");
            {
                let conn = service.store.conn.write().unwrap();
                let sql = match change {
                    "session" => "DELETE FROM console_sessions WHERE user_id = ?1",
                    "role" => "UPDATE console_users SET role = 'operator' WHERE id = ?1",
                    "active" => "UPDATE console_users SET active = 0 WHERE id = ?1",
                    "permissions" => "UPDATE console_users SET permissions = '[\"workers:install\"]' WHERE id = ?1",
                    "namespaces" => "UPDATE console_users SET namespaces = '[\"@other\"]' WHERE id = ?1",
                    "workers" => "UPDATE console_users SET workers = '[\"other\"]' WHERE id = ?1",
                    "pending" => "UPDATE console_users SET must_change_password = 1 WHERE id = ?1",
                    "target_role" => "UPDATE console_users SET role = 'admin' WHERE id = ?1",
                    "target_scope" => "UPDATE console_users SET workers = '[\"other\"]' WHERE id = ?1",
                    "control" => "UPDATE console_users SET updated_at = updated_at WHERE id = ?1",
                    _ => unreachable!(),
                };
                conn.execute(
                    sql,
                    params![if change.starts_with("target_") {
                        target.id
                    } else {
                        manager.id
                    }],
                )
                .unwrap();
            }
            drop(permit);
            let result = reset.await;
            if change == "control" {
                assert!(result.is_ok());
                assert_ne!(
                    service.store.user_by_username("target").unwrap().unwrap().1,
                    old_hash
                );
            } else {
                assert_eq!(
                    result.unwrap_err().code,
                    if change == "pending" {
                        "PASSWORD_CHANGE_REQUIRED"
                    } else {
                        "FORBIDDEN"
                    },
                    "{change}"
                );
                assert_eq!(
                    service.store.user_by_username("target").unwrap().unwrap().1,
                    old_hash,
                    "{change}: reset wrote before revalidation"
                );
            }
        }
    }

    #[test]
    fn current_schema_password_flag_migration_is_additive_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let service = ConsoleAuthService::open(&path).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        operator_user_id(&service);
        let root_token = service.login(ip_a(), "root", STRONG).unwrap();
        let operator_token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        assert!(!service.session_must_change_password(&root_token).unwrap());
        drop(service);
        // Schema imediatamente anterior, com grants/roles e sessões vivas.
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE console_users DROP COLUMN must_change_password")
            .unwrap();
        for _ in 0..2 {
            let service = ConsoleAuthService::open(&path).unwrap();
            assert!(!service.session_must_change_password(&root_token).unwrap());
            assert!(!service
                .session_must_change_password(&operator_token)
                .unwrap());
            assert!(service.authenticate_session(&root_token).unwrap().is_root);
            assert_eq!(
                service.authenticate_session(&operator_token).unwrap().role,
                "operator"
            );
            assert!(service
                .list_users(&root_actor())
                .unwrap()
                .iter()
                .all(|user| !user.must_change_password));
        }
    }

    #[tokio::test]
    async fn create_rechecks_revoked_actor_and_current_grants_after_hash() {
        for change in ["session", "grants"] {
            let service = Arc::new(seeded().with_hash_concurrency(1));
            let request = ConsoleUserCreate {
                username: "manager".into(),
                password: Some(OP_PASSWORD.into()),
                role: Some("admin".into()),
                permissions: vec!["workers:read".into()],
                namespaces: vec!["@acme".into()],
                workers: vec!["hello".into()],
            };
            service.create_user(&root_actor(), &request).await.unwrap();
            let pending = service.login(ip_a(), "manager", OP_PASSWORD).unwrap();
            let token = service
                .change_password(ip_a(), &pending, OP_PASSWORD, STRONG_2)
                .unwrap();
            let actor = service
                .verified_actor(&service.authenticate_session(&token).unwrap(), Some(&token))
                .unwrap();
            let request = ConsoleUserCreate {
                username: "target".into(),
                role: None,
                ..request
            };
            let permit = service.hash_slots.clone().acquire_owned().await.unwrap();
            let create = service.create_user(&actor, &request);
            let mut create = std::pin::pin!(create);
            let early = tokio::time::timeout(READ_AND_WAITING, create.as_mut()).await;
            assert!(early.is_err(), "{early:?}");
            if change == "session" {
                service.logout(&token).unwrap();
            } else {
                service.store.conn.write().unwrap().execute("UPDATE console_users SET permissions = '[\"workers:install\"]' WHERE username = 'manager'", []).unwrap();
            }
            drop(permit);
            assert_eq!(create.await.unwrap_err().code, "FORBIDDEN", "{change}");
            assert!(service.store.user_by_username("target").unwrap().is_none());
        }
    }

    /// Usuária adicional `alice` com duas permissões do catálogo — helper
    /// dos testes de sessão/escopo/revogação (hash direto no store: a
    /// validação de grant é coberta em `validate_user_grant`).
    fn operator_user_id(service: &ConsoleAuthService) -> i64 {
        service
            .store
            .create_user_record(
                &root_actor(),
                &ConsoleUserCreate {
                    username: "alice".to_string(),
                    password: None,
                    role: None,
                    permissions: vec!["workers:read".to_string(), "keys:manage".to_string()],
                    namespaces: vec!["*".to_string()],
                    workers: vec!["*".to_string()],
                },
                &hash_password(OP_PASSWORD).unwrap(),
                1_700_000_000,
            )
            .unwrap()
            .id
    }

    fn user_by_name(service: &ConsoleAuthService, username: &str) -> ConsoleUserInfo {
        service
            .store
            .list_users(&root_actor())
            .unwrap()
            .into_iter()
            .find(|user| user.username == username)
            .unwrap_or_else(|| panic!("usuário {username} não encontrado"))
    }

    #[test]
    fn policy_requires_length_letter_digit_and_symbol() {
        assert!(validate_password_policy(STRONG).is_ok());
        assert!(validate_password_policy("short1!A").is_err());
        assert!(validate_password_policy("onlyletters12345").is_err());
        assert!(validate_password_policy("onlyletters!!").is_err());
        assert!(validate_password_policy("1234567890!").is_err());
        assert!(validate_password_policy(&"a".repeat(129)).is_err());
        // 128 é o teto (com dígito/símbolo).
        let at_cap = format!("a{}!{}", "a".repeat(125), 1);
        assert_eq!(at_cap.chars().count(), 128);
        assert!(validate_password_policy(&at_cap).is_ok());
    }

    // EDG-221: the generated temporary password and the optional body field.

    #[test]
    fn temporary_password_matches_the_documented_shape_and_policy() {
        // Three groups of five alphabet characters joined by `-` (17 chars),
        // with at least one letter and one digit, passing the same policy a
        // hand-chosen password must pass.
        for _ in 0..500 {
            let password = generate_temporary_password().unwrap();
            let groups: Vec<&str> = password.split('-').collect();
            assert_eq!(groups.len(), 3, "{password}");
            for group in &groups {
                assert_eq!(group.len(), 5, "{password}");
                assert!(
                    group
                        .bytes()
                        .all(|b| TEMPORARY_PASSWORD_ALPHABET.contains(&b)),
                    "{password}"
                );
            }
            assert!(
                password.chars().any(char::is_alphabetic),
                "{password}: no letter"
            );
            assert!(
                password.chars().any(|c| c.is_ascii_digit()),
                "{password}: no digit"
            );
            assert!(validate_password_policy(&password).is_ok(), "{password}");
        }
    }

    #[test]
    fn temporary_password_alphabet_is_unique_and_excludes_blurring_glyphs() {
        assert_eq!(TEMPORARY_PASSWORD_ALPHABET.len(), 57);
        let mut sorted = TEMPORARY_PASSWORD_ALPHABET.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), TEMPORARY_PASSWORD_ALPHABET.len());
        for blurred in "0O1lI".bytes() {
            assert!(!TEMPORARY_PASSWORD_ALPHABET.contains(&blurred));
        }
        // Unbiased rejection: the largest multiple of the alphabet size that
        // fits in a byte, so every drawn character has the same probability.
        assert_eq!(TEMPORARY_PASSWORD_REJECT_LIMIT, 228);
    }

    #[test]
    fn temporary_passwords_do_not_repeat() {
        // 57^15 space: 1000 draws colliding would mean a broken generator.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            assert!(seen.insert(generate_temporary_password().unwrap()));
        }
    }

    #[test]
    fn password_for_request_keeps_the_given_password_and_generates_only_when_absent() {
        let (password, generated) = password_for_request(Some(STRONG)).unwrap();
        assert_eq!(password, STRONG);
        assert!(!generated);
        // A hand-chosen password out of policy stays a refusal: it never
        // silently falls back to a generated one.
        assert_eq!(
            password_for_request(Some("weak")).unwrap_err().code,
            "VALIDATION_ERROR"
        );
        assert_eq!(
            password_for_request(Some("")).unwrap_err().code,
            "VALIDATION_ERROR"
        );
        let (password, generated) = password_for_request(None).unwrap();
        assert!(generated);
        assert!(validate_password_policy(&password).is_ok());
    }

    #[test]
    fn create_body_password_absent_null_and_wrong_type_are_told_apart() {
        let base = r#"{"username":"a","permissions":[],"namespaces":[],"workers":[]"#;
        let absent: ConsoleUserCreate = serde_json::from_str(&format!("{base}}}")).unwrap();
        assert!(absent.password.is_none());
        let given_body = base.to_string() + r#","password":""# + STRONG + r#""}"#;
        let given: ConsoleUserCreate = serde_json::from_str(&given_body).unwrap();
        assert_eq!(given.password.as_deref(), Some(STRONG));
        // Not "absent": every non-string value is a body error naming the
        // shape, never the value (a password is a string, so the only values
        // reaching this error are ones that were never a password candidate).
        for value in ["null", "42", "true", "[]", "{}"] {
            let err = serde_json::from_str::<ConsoleUserCreate>(&format!(
                "{base},\"password\":{value}}}"
            ))
            .err()
            .unwrap_or_else(|| panic!("password:{value} parsed"));
            assert!(err.to_string().contains("a string password"), "{err}");
        }
        // Empty string parses (it is a string) and fails on the policy, not on
        // the body: it must never be taken as "absent" and generate instead.
        let empty: ConsoleUserCreate =
            serde_json::from_str(&format!("{base},\"password\":\"\"}}")).unwrap();
        assert_eq!(empty.password.as_deref(), Some(""));
        assert_eq!(
            password_for_request(empty.password.as_deref())
                .unwrap_err()
                .code,
            "VALIDATION_ERROR"
        );
    }

    #[test]
    fn printed_request_and_outcome_never_carry_the_password() {
        let service = seeded();
        let request = ConsoleUserCreate {
            username: "alice".into(),
            password: Some(STRONG.into()),
            role: None,
            permissions: vec!["workers:read".into()],
            namespaces: vec!["*".into()],
            workers: vec!["*".into()],
        };
        let printed = format!("{request:?}");
        assert!(printed.contains("alice"));
        assert!(!printed.contains(STRONG), "{printed}");
        let info = service
            .store
            .create_user_record(&root_actor(), &request, "hash", 1_700_000_000)
            .unwrap();
        let issued = IssuedConsoleUser {
            user: info,
            temporary_password: Some(STRONG.into()),
        };
        assert!(!format!("{issued:?}").contains(STRONG));
    }

    #[test]
    fn load_seed_password_rejects_missing_empty_and_weak_files() {
        let dir = tempfile::tempdir().unwrap();

        assert!(load_seed_password(&dir.path().join("nope")).is_err());

        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        assert!(load_seed_password(&empty).is_err());

        let blank = dir.path().join("blank");
        std::fs::write(&blank, "   \n\t ").unwrap();
        assert!(load_seed_password(&blank).is_err());

        let weak = dir.path().join("weak");
        std::fs::write(&weak, "weakpassword").unwrap();
        assert!(load_seed_password(&weak).is_err());

        let strong = dir.path().join("strong");
        std::fs::write(&strong, format!("{STRONG}\n")).unwrap();
        assert_eq!(
            load_seed_password(&strong).unwrap(),
            Some(STRONG.to_string())
        );
    }

    #[test]
    fn seed_root_only_when_root_absent_and_rejects_weak() {
        let service = ConsoleAuthService::in_memory().unwrap();
        assert!(!service.seed_root_if_empty(None).unwrap());
        assert!(!service.has_root_user().unwrap());

        assert!(service.seed_root_if_empty(Some(STRONG)).unwrap());
        assert!(service.has_root_user().unwrap());
        // Semente repetida (senha diferente) NÃO reescreve o root existente.
        assert!(!service.seed_root_if_empty(Some(STRONG_2)).unwrap());
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        assert!(matches!(
            service.login(ip_a(), "root", STRONG_2).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        // Semente fraca com root ausente é erro, não seed silenciosa.
        let fresh = ConsoleAuthService::in_memory().unwrap();
        assert!(fresh.seed_root_if_empty(Some("weak")).is_err());
        assert!(!fresh.has_root_user().unwrap());
    }

    #[test]
    fn seed_root_when_root_absent_keeps_existing_operators_and_sessions() {
        // Operador criado pelo root token ANTES de existir `EDGER_ROOT_PASSWORD_FILE`
        // (root ausente, banco não vazio): a semente posterior precisa criar o
        // root sem tocar no operador.
        let service = ConsoleAuthService::in_memory().unwrap();
        service
            .store
            .create_user_record(
                &root_actor(),
                &ConsoleUserCreate {
                    username: "alice".to_string(),
                    password: None,
                    role: None,
                    permissions: vec!["workers:read".to_string()],
                    namespaces: vec!["*".to_string()],
                    workers: vec!["*".to_string()],
                },
                &hash_password(OP_PASSWORD).unwrap(),
                1_700_000_000,
            )
            .unwrap();
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        assert!(service.authenticate_session(&token).is_some());

        // Boot com seed: cria o root e PRESERVA o operador e a sessão dele.
        assert!(service.seed_root_if_empty(Some(STRONG)).unwrap());
        assert!(service.has_root_user().unwrap());
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        assert!(service.authenticate_session(&token).is_some());
        let users = service.store.list_users(&root_actor()).unwrap();
        assert_eq!(users.len(), 2);
        assert!(users.iter().any(|user| user.username == "alice"));

        // Segundo boot com seed DIFERENTE: não altera a senha do root.
        assert!(!service.seed_root_if_empty(Some(STRONG_2)).unwrap());
        assert!(matches!(
            service.login(ip_a(), "root", STRONG_2).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        // Sem semente com root presente: nada muda.
        assert!(!service.seed_root_if_empty(None).unwrap());
        assert!(service.authenticate_session(&token).is_some());
    }

    #[test]
    fn login_unknown_user_and_wrong_password_are_indistinguishable() {
        let service = seeded();
        operator_user_id(&service);

        let unknown = service.login(ip_a(), "admin", STRONG).unwrap_err();
        let wrong = service.login(ip_a(), "root", "wrong-pass-1!").unwrap_err();
        assert!(matches!(unknown, ConsoleAuthError::InvalidCredentials));
        assert!(matches!(wrong, ConsoleAuthError::InvalidCredentials));
        // `Root` (case-insensitive) autentica — normalização de login.
        assert!(service.login(ip_a(), "Root", STRONG).is_ok());
        // Usuário adicional segue a MESMA normalização case-insensitive.
        assert!(service.login(ip_a(), "ALICE", OP_PASSWORD).is_ok());
    }

    #[test]
    fn username_validation_rejects_hostile_and_reserved_names() {
        // Válidos: 2–32 chars de [a-z0-9._-], início alfanumérico.
        for name in ["ab", "alice", "a.b-c_d9", "9lives"] {
            assert!(validate_username(name).is_ok(), "deveria aceitar {name:?}");
        }
        assert!(validate_username(&format!("a{}", "b".repeat(31))).is_ok());
        // Hostil: comprimento, caixa, espaço/Unicode/controle, pontuação
        // inicial e `root` reservado (case-insensitive).
        for name in [
            "a",
            &"a".repeat(33),
            "Alice",
            "al ice",
            "al\u{00e7}ice",
            "al\nice",
            ".lead",
            "-lead",
            "_lead",
            "root",
            "ROOT",
            "RoOt",
        ] {
            assert!(
                validate_username(name).is_err(),
                "deveria rejeitar {name:?}"
            );
        }
    }

    #[test]
    fn user_grant_validation_rejects_star_permission_unknown_and_empty() {
        let star = vec!["*".to_string()];
        let read = vec!["workers:read".to_string()];
        // `"*"` como PERMISSÃO é indevido (fora do catálogo) — mesmo que o
        // criador seja root.
        let err = validate_user_grant(&root_principal(), "alice", &star, &star, &star).unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
        // Permissão desconhecida.
        let unknown = vec!["users:manage".to_string()];
        let err =
            validate_user_grant(&root_principal(), "alice", &unknown, &star, &star).unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
        // Listas vazias (permissões, namespaces, workers).
        assert!(validate_user_grant(&root_principal(), "alice", &[], &star, &star).is_err());
        assert!(validate_user_grant(&root_principal(), "alice", &read, &[], &star).is_err());
        assert!(validate_user_grant(&root_principal(), "alice", &read, &star, &[]).is_err());
        // Entrada vazia / com espaço nas pontas.
        assert!(
            validate_user_grant(&root_principal(), "alice", &read, &["".into()], &star).is_err()
        );
        assert!(
            validate_user_grant(&root_principal(), "alice", &read, &[" @acme".into()], &star)
                .is_err()
        );
        // Válido: permissões do catálogo + escopos (incluindo `"*"` e glob
        // de sufixo como escopo de worker).
        let perms = vec!["workers:read".to_string(), "keys:manage".to_string()];
        let nss = vec!["@acme".to_string()];
        let workers = vec!["p-abc*".to_string()];
        assert!(validate_user_grant(&root_principal(), "alice", &perms, &nss, &workers).is_ok());
    }

    #[test]
    fn create_user_is_operator_only_and_never_stores_plaintext() {
        let service = seeded();
        let info = service
            .store
            .create_user_record(
                &root_actor(),
                &ConsoleUserCreate {
                    username: "alice".to_string(),
                    password: None,
                    role: None,
                    permissions: vec!["workers:read".to_string()],
                    namespaces: vec!["*".to_string()],
                    workers: vec!["*".to_string()],
                },
                &hash_password(OP_PASSWORD).unwrap(),
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(info.username, "alice");
        assert_eq!(info.role, "operator");
        assert!(!info.is_root);
        assert!(info.active);
        // Metadados SEM hash/senha (list_users): root + alice.
        let listed = service.store.list_users(&root_actor()).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed
            .iter()
            .any(|user| user.is_root && user.role == "admin"));
        // O banco guarda hash lento (Argon2id), nunca a senha.
        let conn = service.store.conn.write().unwrap();
        let hash: String = conn
            .query_row(
                "SELECT password_hash FROM console_users WHERE username = 'alice'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(!hash.contains(OP_PASSWORD));
    }

    #[test]
    fn create_user_conflict_is_case_insensitive_and_root_is_reserved() {
        let service = seeded();
        // `ALICE` (case distinto) inserido por SQL direto para controlar a
        // case gravada no banco.
        let conn = service.store.conn.write().unwrap();
        conn.execute(
            "INSERT INTO console_users
             (username, password_hash, active, role, is_root, permissions, namespaces, workers,
              created_at, updated_at, password_changed_at)
             VALUES ('ALICE', 'x', 1, 'operator', 0, '[\"workers:read\"]', '[\"*\"]', '[\"*\"]', 1, 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);
        // Unicidade case-insensitive (COLLATE NOCASE) nas duas direções:
        // `ALICE` bloqueia `alice`/`Alice` — e o erro vira o código estável
        // USERNAME_TAKEN (não um 500 de constraint).
        for username in ["alice", "Alice", "ALICE"] {
            let err = service
                .store
                .create_user_record(
                    &root_actor(),
                    &ConsoleUserCreate {
                        username: username.to_string(),
                        password: None,
                        role: None,
                        permissions: vec!["workers:read".to_string()],
                        namespaces: vec!["*".to_string()],
                        workers: vec!["*".to_string()],
                    },
                    &hash_password(STRONG_2).unwrap(),
                    1_700_000_001,
                )
                .unwrap_err();
            assert_eq!(
                err.code,
                if username == "alice" {
                    "USERNAME_TAKEN"
                } else {
                    "VALIDATION_ERROR"
                },
                "{username}"
            );
        }
        // `root` é reservado na validação (400) — nem com root ausente ele
        // entra pela API de usuários.
        let star = vec!["*".to_string()];
        let err = validate_user_grant(&root_principal(), "root", &star, &star, &star).unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
        let err = validate_user_grant(&root_principal(), "ROOT", &star, &star, &star).unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
    }

    #[test]
    fn operator_login_session_resolves_scoped_principal_from_current_state() {
        let service = seeded();
        let id = operator_user_id(&service);
        // Login do operador (username case-insensitive).
        let token = service.login(ip_a(), "ALICE", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert!(!principal.is_root);
        assert_eq!(principal.name, "alice");
        assert_eq!(principal.role, "operator");
        assert_eq!(
            principal.permissions,
            vec!["workers:read".to_string(), "keys:manage".to_string()]
        );
        assert!(principal_has_permission(&principal, "keys:manage"));

        // Desativação: a sessão morre NA HORA (estado atual, sem cache) e o
        // login com senha certa também é negado.
        service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
                1_700_000_100,
            )
            .unwrap();
        assert!(service.authenticate_session(&token).is_none());
        assert!(matches!(
            service.login(ip_a(), "alice", OP_PASSWORD).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));

        // Reativação: volta a funcionar.
        service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    disabled: Some(false),
                    ..Default::default()
                },
                1_700_000_101,
            )
            .unwrap();
        assert!(service.login(ip_a(), "alice", OP_PASSWORD).is_ok());
    }

    #[test]
    fn scope_reduction_revokes_sessions_and_expansion_applies_immediately() {
        let service = seeded();
        let id = operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert!(principal_has_permission(&principal, "keys:manage"));

        // REDUÇÃO: revoga a sessão na mesma transação (o principal antigo
        // nunca segue com o privilégio — com ou sem cache).
        service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    permissions: Some(vec!["workers:read".to_string()]),
                    ..Default::default()
                },
                1_700_000_200,
            )
            .unwrap();
        assert!(service.authenticate_session(&token).is_none());

        // Sessão NOVA carrega o escopo reduzido.
        let fresh = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&fresh).unwrap();
        assert!(!principal_has_permission(&principal, "keys:manage"));
        assert!(principal_has_permission(&principal, "workers:read"));

        // EXPANSÃO: não revoga — a sessão viva passa a resolver o escopo
        // maior imediatamente (estado atual do usuário).
        service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    permissions: Some(vec!["workers:read".to_string(), "keys:manage".to_string()]),
                    ..Default::default()
                },
                1_700_000_201,
            )
            .unwrap();
        let principal = service.authenticate_session(&fresh).unwrap();
        assert!(principal_has_permission(&principal, "keys:manage"));
    }

    #[test]
    fn reset_password_revokes_sessions_and_old_password_fails() {
        let service = seeded();
        let id = operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        service
            .store
            .reset_user_password_tx(
                &root_actor(),
                id,
                &hash_password(STRONG_2).unwrap(),
                1_700_000_300,
            )
            .unwrap();
        // Sessão morre; senha antiga não; senha nova entra.
        assert!(service.authenticate_session(&token).is_none());
        assert!(matches!(
            service.login(ip_a(), "alice", OP_PASSWORD).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(service.login(ip_a(), "alice", STRONG_2).is_ok());
    }

    #[test]
    fn delete_user_removes_user_and_sessions_atomically() {
        let service = seeded();
        let id = operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        service.store.delete_user_tx(&root_actor(), id).unwrap();
        assert!(service.authenticate_session(&token).is_none());
        assert!(matches!(
            service.login(ip_a(), "alice", OP_PASSWORD).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(!service
            .store
            .list_users(&root_actor())
            .unwrap()
            .iter()
            .any(|user| user.username == "alice"));
        // Sem alvo: 404 honesto.
        let err = service.store.delete_user_tx(&root_actor(), id).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn root_user_cannot_be_updated_reset_or_deleted() {
        let service = seeded();
        let root_id = service.store.root_user().unwrap().unwrap().0;
        let err = service
            .store
            .update_user_tx(
                &root_actor(),
                root_id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
                1_700_000_400,
            )
            .unwrap_err();
        assert_eq!(err.code, "USER_IMMUTABLE");
        let err = service
            .store
            .reset_user_password_tx(
                &root_actor(),
                root_id,
                &hash_password(STRONG_2).unwrap(),
                1_700_000_401,
            )
            .unwrap_err();
        assert_eq!(err.code, "USER_IMMUTABLE");
        assert_eq!(
            service
                .store
                .delete_user_tx(&root_actor(), root_id)
                .unwrap_err()
                .code,
            "USER_IMMUTABLE"
        );
        // Root segue intacto e autenticando.
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        let session = service.login(ip_b(), "root", STRONG).unwrap();
        assert!(service.authenticate_session(&session).is_some());
    }

    #[test]
    fn update_with_invalid_final_set_fails_without_changing_db() {
        let service = seeded();
        let id = operator_user_id(&service);
        // Deixar permissões vazias no PATCH: VALIDATION_ERROR e o banco não
        // muda (o conjunto FINAL é que passa no catálogo).
        let err = service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    permissions: Some(vec![]),
                    ..Default::default()
                },
                1_700_000_500,
            )
            .unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
        let after = user_by_name(&service, "alice");
        assert_eq!(
            after.permissions,
            vec!["workers:read".to_string(), "keys:manage".to_string()]
        );
        assert!(after.active);
        // Id inexistente: 404.
        let err = service
            .store
            .update_user_tx(
                &root_actor(),
                9999,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
                1_700_000_501,
            )
            .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn change_password_works_for_operator_sessions() {
        let service = seeded();
        operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        let fresh = service
            .change_password(ip_a(), &token, OP_PASSWORD, STRONG_2)
            .unwrap();
        assert_ne!(fresh, token);
        // Toda sessão da usuária morre; a nova vive; a senha antiga não.
        assert!(service.authenticate_session(&token).is_none());
        assert!(service.authenticate_session(&fresh).is_some());
        assert!(matches!(
            service.login(ip_a(), "alice", OP_PASSWORD).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        // Senha atual errada: genérica (e o root segue intacto).
        assert!(matches!(
            service
                .change_password(ip_a(), &fresh, "Wrong!Pass1", STRONG)
                .unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
    }

    #[test]
    fn injected_failure_mid_transaction_rolls_back_user_and_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let service = ConsoleAuthService::open(&path).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        let id = operator_user_id(&service);
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        assert!(service.authenticate_session(&token).is_some());

        // Falha determinística SEM corrida: trigger `BEFORE DELETE` em
        // `console_sessions` aborta o segundo statement da transação (o
        // DELETE de sessões, que vem DEPOIS do UPDATE de `console_users` em
        // disable/redução/reset).
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_session_delete BEFORE DELETE ON console_sessions
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        drop(conn);

        // (a) Desativação: a transação deve FALHAR — o UPDATE aplicado é
        // desfeito e as sessões não tocam.
        let err = service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
                1_700_000_600,
            )
            .unwrap_err();
        assert_eq!(err.code, "STORE_ERROR");
        // Rollback estrutural: usuário ainda ativo com o escopo original e a
        // sessão segue viva.
        let after = user_by_name(&service, "alice");
        assert!(after.active);
        assert_eq!(
            after.permissions,
            vec!["workers:read".to_string(), "keys:manage".to_string()]
        );
        assert!(service.authenticate_session(&token).is_some());

        // (b) Reset de senha: MESMO rollback — a senha antiga segue valendo
        // (o UPDATE foi desfeito) e a sessão segue viva.
        let err = service
            .store
            .reset_user_password_tx(
                &root_actor(),
                id,
                &hash_password(STRONG_2).unwrap(),
                1_700_000_601,
            )
            .unwrap_err();
        assert_eq!(err.code, "STORE_ERROR");
        assert!(service.login(ip_b(), "alice", OP_PASSWORD).is_ok());
        assert!(matches!(
            service.login(ip_b(), "alice", STRONG_2).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(service.authenticate_session(&token).is_some());

        // Remove o trigger: a MESMA operação então conclui.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TRIGGER fail_session_delete", [])
            .unwrap();
        drop(conn);
        service
            .store
            .update_user_tx(
                &root_actor(),
                id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
                1_700_000_602,
            )
            .unwrap();
        let after = user_by_name(&service, "alice");
        assert!(!after.active);
        assert!(service.authenticate_session(&token).is_none());
    }

    #[test]
    fn session_token_is_opaque_32_bytes_and_only_hashed_in_db() {
        let service = seeded();
        let token = service.login(ip_a(), "root", STRONG).unwrap();

        assert!(token.starts_with(SESSION_PREFIX));
        let body = token.strip_prefix(SESSION_PREFIX).unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(body).unwrap();
        assert_eq!(bytes.len(), 32);
        // O bruto nunca chega ao banco: a linha guarda o hash com namespace
        // próprio (diferente do bruto e do hash de api-keys).
        let hash = hash_token(&token);
        assert_ne!(hash, token);
        assert!(service.authenticate_session(&token).is_some());
        // Um token `ses-` aleatório (que não existe) não autentica.
        assert!(service
            .authenticate_session("ses-0000000000000000")
            .is_none());
        // Prefixo estranho cai no lugar errado.
        assert!(service.authenticate_session("egk_nao-e-sessao").is_none());
    }

    #[test]
    fn session_issue_fails_when_password_changes_between_proof_and_issue() {
        let service = seeded();
        let (user_id, hash1) = service
            .store
            .prove_password("root", STRONG)
            .unwrap()
            .expect("prova válida com a senha certa");
        // Troca de senha CONCORRENTE entre a prova e a emissão: um writer
        // externo muda o hash (ordem de corrida determinística).
        let conn = service.store.conn.write().unwrap();
        conn.execute(
            "UPDATE console_users SET password_hash = ?1 WHERE id = ?2",
            raw_params![hash_password(STRONG_2).unwrap(), user_id],
        )
        .unwrap();
        drop(conn);
        // A emissão reconfirma a prova e falha: nenhuma sessão nasce.
        let err = service
            .store
            .issue_session_if_proof_still_valid(user_id, &hash1, "ses-teste-123", 1, 2)
            .unwrap_err();
        assert_eq!(err.code, "PROOF_STALE");
        let sessions: i64 = service
            .store
            .conn
            .write()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM console_sessions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(sessions, 0);
        // A senha antiga não emite mais sessão pelo caminho completo.
        assert!(matches!(
            service.login(ip_a(), "root", STRONG).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
    }

    #[test]
    fn change_password_rejects_when_requesting_session_was_revoked() {
        let service = seeded();
        let session = service.login(ip_a(), "root", STRONG).unwrap();
        // Logout CONCORRENTE entre a prova e o commit.
        service.logout(&session).unwrap();
        let err = service
            .change_password(ip_a(), &session, STRONG, STRONG_2)
            .unwrap_err();
        assert!(matches!(err, ConsoleAuthError::InvalidCredentials));
        // Banco intacto: a senha antiga segue valendo e a nova não entrou.
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        assert!(matches!(
            service.login(ip_a(), "root", STRONG_2).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
    }

    #[test]
    fn change_password_fails_when_hash_changes_after_proof_and_db_stays_intact() {
        let service = seeded();
        let session = service.login(ip_a(), "root", STRONG).unwrap();
        let (user_id, hash1) = service
            .store
            .prove_password("root", STRONG)
            .unwrap()
            .unwrap();
        // Writer concorrente muda o hash entre a prova e o commit.
        let hash2 = hash_password(STRONG_2).unwrap();
        let conn = service.store.conn.write().unwrap();
        conn.execute(
            "UPDATE console_users SET password_hash = ?1 WHERE id = ?2",
            raw_params![hash2, user_id],
        )
        .unwrap();
        drop(conn);
        let err = service
            .store
            .change_password_and_reissue(
                &session,
                &hash1,
                &hash_password("New!Passw0rd3").unwrap(),
                "ses-nova-token",
                100,
            )
            .unwrap_err();
        assert_eq!(err.code, "PROOF_STALE");
        // Banco intacto: o hash continua o do writer concorrente (NÃO o
        // novo) e a sessão solicitante segue viva (não foi rotacionada).
        assert_eq!(service.store.root_user().unwrap().unwrap().1, hash2);
        assert!(service.authenticate_session(&session).is_some());
    }

    #[test]
    fn expired_session_is_purged_and_not_resurrected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let token;
        {
            let service = ConsoleAuthService::open(&path).unwrap();
            service.seed_root_if_empty(Some(STRONG)).unwrap();
            token = service.login(ip_a(), "root", STRONG).unwrap();
            assert!(service.authenticate_session(&token).is_some());
            // Envelhecer a sessão além do TTL "por fora" do relógio.
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("UPDATE console_sessions SET expires_at = 1", [])
                .unwrap();
            // Expirada: nega E remove (a linha some do banco).
            assert!(service.authenticate_session(&token).is_none());
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM console_sessions", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(rows, 0);
        }
        // Restart: a sessão morta não ressuscita.
        let reopened = ConsoleAuthService::open(&path).unwrap();
        assert!(reopened.authenticate_session(&token).is_none());
    }

    #[test]
    fn logout_is_terminal_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let token;
        {
            let service = ConsoleAuthService::open(&path).unwrap();
            service.seed_root_if_empty(Some(STRONG)).unwrap();
            token = service.login(ip_a(), "root", STRONG).unwrap();
            assert!(service.authenticate_session(&token).is_some());
            assert!(service.logout(&token).unwrap());
            assert!(service.authenticate_session(&token).is_none());
            // Revogar de novo é no-op honesto.
            assert!(!service.logout(&token).unwrap());
        }
        let reopened = ConsoleAuthService::open(&path).unwrap();
        assert!(reopened.authenticate_session(&token).is_none());
    }

    #[test]
    fn change_password_rotates_sessions_and_validates_both_sides() {
        let service = seeded();
        let old = service.login(ip_a(), "root", STRONG).unwrap();
        let second = service.login(ip_a(), "root", STRONG).unwrap();
        assert_ne!(old, second);

        // Senha atual errada: genérica (e consome budget).
        assert!(matches!(
            service
                .change_password(ip_a(), &old, "wrong-pass-1!", STRONG_2)
                .unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        // Nova senha fraca: 400 antes de tocar no banco.
        assert!(matches!(
            service
                .change_password(ip_a(), &old, STRONG, "weak")
                .unwrap_err(),
            ConsoleAuthError::InvalidRequest(_)
        ));

        let fresh = service
            .change_password(ip_a(), &old, STRONG, STRONG_2)
            .unwrap();
        // As antigas (todas) morrem; a nova autentica; a senha antiga não.
        assert!(service.authenticate_session(&old).is_none());
        assert!(service.authenticate_session(&second).is_none());
        assert!(service.authenticate_session(&fresh).is_some());
        assert!(matches!(
            service.login(ip_a(), "root", STRONG).unwrap_err(),
            ConsoleAuthError::InvalidCredentials
        ));
        assert!(service.login(ip_a(), "root", STRONG_2).is_ok());
    }

    #[test]
    fn legacy_2601_schema_migrates_without_losing_root_or_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");

        // 1) Banco no schema EXATO da fatia root (26.01): 6 colunas, root
        //    semeado e uma sessão viva criada pelo próprio código antigo
        //    (schema antigo aceita INSERT direto com as colunas da época).
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE console_users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                password_changed_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );
            CREATE TABLE console_sessions (
                id TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES console_users(id),
                token_hash TEXT NOT NULL UNIQUE,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );",
        )
        .unwrap();
        let hash = hash_password(STRONG).unwrap();
        conn.execute(
            "INSERT INTO console_users (username, password_hash, active, created_at, password_changed_at)
             VALUES ('root', ?1, 1, 1_700_000_000, 1_700_000_000)",
            raw_params![hash],
        )
        .unwrap();
        let token = format!("{SESSION_PREFIX}migracao-teste-0123456789abcdef");
        conn.execute(
            "INSERT INTO console_sessions (id, user_id, token_hash, created_at, expires_at)
             VALUES ('migrated-session', 1, ?1, 1_700_000_000, 9_999_999_999)",
            raw_params![hash_token(&token)],
        )
        .unwrap();
        drop(conn);

        // 2) Abertura com o código novo: migração idempotente (ALTER +
        //    defaults seguros), sem recriar tabela nem perder root/sessões.
        let service = ConsoleAuthService::open(&path).unwrap();
        assert!(service.has_root_user().unwrap());
        // Root segue autenticando com a senha original, e a sessão viva da
        // época segue resolviendo para o principal de root.
        assert!(service.login(ip_a(), "root", STRONG).is_ok());
        let principal = service.authenticate_session(&token).unwrap();
        assert!(principal.is_root);
        assert_eq!(principal.name, "root");
        // Metadados do root após a migração: role admin, is_root, `"*"`.
        let root = user_by_name(&service, "root");
        assert!(root.is_root);
        assert_eq!(root.role, "admin");
        assert_eq!(root.permissions, vec!["*".to_string()]);
        assert!(root.active);

        // 3) Novo usuário pode ser criado no banco migrado.
        let info = service
            .store
            .create_user_record(
                &root_actor(),
                &ConsoleUserCreate {
                    username: "alice".to_string(),
                    password: None,
                    role: None,
                    permissions: vec!["workers:read".to_string()],
                    namespaces: vec!["*".to_string()],
                    workers: vec!["*".to_string()],
                },
                &hash_password(OP_PASSWORD).unwrap(),
                1_700_001_000,
            )
            .unwrap();
        assert!(!info.is_root);
        assert_eq!(info.role, "operator");
        assert!(service.login(ip_a(), "alice", OP_PASSWORD).is_ok());

        // 4) Reabertura NÃO repete nem estoura a migração (idempotente):
        //    colunas únicas, dados intactos, sessão e root válidos.
        let columns: Vec<String> = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(console_users)").unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let expected = [
            "id",
            "username",
            "password_hash",
            "active",
            "must_change_password",
            "role",
            "is_root",
            "permissions",
            "namespaces",
            "workers",
            "created_at",
            "updated_at",
            "password_changed_at",
        ];
        for column in expected {
            assert!(columns.iter().any(|c| c == column), "faltando {column}");
        }
        assert_eq!(
            columns.len(),
            expected.len(),
            "coluna duplicada? {columns:?}"
        );
        let reopened = ConsoleAuthService::open(&path).unwrap();
        assert!(reopened.authenticate_session(&token).is_some());
        assert!(reopened.login(ip_a(), "root", STRONG).is_ok());
        assert!(reopened.login(ip_a(), "alice", OP_PASSWORD).is_ok());
        let root = user_by_name(&reopened, "root");
        assert_eq!(root.permissions, vec!["*".to_string()]);
        // NENHUM outro registro foi promovido a root/admin.
        let alice = user_by_name(&reopened, "alice");
        assert!(!alice.is_root);
        assert_eq!(alice.role, "operator");
    }

    #[test]
    fn limiter_is_per_real_ip_with_retry_after_and_sliding_window() {
        // Janela longa de propósito: cada login errado roda Argon2 real
        // (centenas de ms), e a janela de 1s do rascunho tornava o teste
        // flaky sob carga (as falhas deslizavam da janela antes da 4a checagem).
        let service =
            ConsoleAuthService::in_memory_with_limiter(Duration::from_secs(60), 3).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();

        for _ in 0..3 {
            assert!(matches!(
                service.login(ip_a(), "root", "wrong-pass-1!").unwrap_err(),
                ConsoleAuthError::InvalidCredentials
            ));
        }
        // IP A esgotado: até senha CORreta vira 429 (falha fechado por IP).
        match service.login(ip_a(), "root", STRONG) {
            Err(ConsoleAuthError::RateLimited(retry)) => {
                // Retry-After: mínimo de 1s, nunca acima da janela.
                assert!(retry >= Duration::from_secs(1));
                assert!(retry <= Duration::from_secs(60));
            }
            other => panic!("esperava RateLimited, veio {other:?}"),
        }
        // IP B segue livre: o budget é por IP real, não global.
        assert!(service.login(ip_b(), "root", STRONG).is_ok());
    }

    #[test]
    fn limiter_window_slides_and_releases_budget() {
        // Limiter puro (sem Argon2): o deslizamento da janela é determinístico.
        let limiter = LoginLimiter::new(Duration::from_secs(1), 3);
        let ip = IpAddr::from([10, 0, 0, 9]);
        for _ in 0..3 {
            limiter.record_failure(ip);
        }
        assert!(matches!(
            limiter.check(ip),
            Some(retry) if retry <= Duration::from_secs(1)
        ));
        // IP distinto continua livre.
        assert!(limiter.check(IpAddr::from([10, 0, 0, 10])).is_none());
        // A janela desliza: depois de 1,1s o budget limpa.
        std::thread::sleep(Duration::from_millis(1_100));
        assert!(limiter.check(ip).is_none());
    }

    #[test]
    fn limiter_sweep_keeps_bucket_memory_bounded() {
        let limiter = LoginLimiter::new(Duration::from_secs(3_600), 5);
        // Estoura o teto de buckets com IPs distintos (sem argon2: barato).
        for i in 0..=MAX_LIMITER_BUCKETS {
            let ip = IpAddr::from([10, 0, (i / 256) as u8, (i % 256) as u8]);
            limiter.record_failure(ip);
        }
        let buckets = limiter.lock();
        assert!(buckets.len() <= MAX_LIMITER_BUCKETS);
        drop(buckets);
        // `check` nunca cria bucket: IP que nunca falhou não vira entrada.
        let before = limiter.lock().len();
        limiter.check(IpAddr::from([127, 0, 0, 1]));
        assert_eq!(limiter.lock().len(), before);
    }

    #[test]
    fn session_list_limits_to_1000_and_flags_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let service = ConsoleAuthService::open(&path).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        // 1002 sessões vivas direto no banco (hash fake — sem gastar 1001
        // cálculos Argon2): `created_at` decrescente e a MAIS NOVA com o hash
        // de uma credencial de unidade (para checar `current`).
        let conn = rusqlite::Connection::open(&path).unwrap();
        let user_id: i64 = conn
            .query_row(
                "SELECT id FROM console_users WHERE username = 'root'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let now = now_epoch().unwrap() as i64;
        for i in 0..=1001 {
            conn.execute(
                "INSERT INTO console_sessions (id, user_id, token_hash, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                raw_params![
                    format!("{:032x}", i + 1),
                    user_id,
                    if i == 0 {
                        hash_token("ses-unit-caller")
                    } else {
                        format!("unit-{i:04x}")
                    },
                    now - i as i64,
                    now + 3_600,
                ],
            )
            .unwrap();
        }
        drop(conn);

        // Limite: 1000 voltam e `truncated` sinaliza que há mais; a ordem é
        // `created_at DESC` (a mais nova é a linha da credencial de unidade).
        let (sessions, truncated) = service.list_sessions(&actor_for(None)).unwrap();
        assert!(truncated, "esperado truncado com 1002 sessões vivas");
        assert_eq!(sessions.len(), SESSION_LIST_LIMIT);
        for (position, session) in sessions.iter().enumerate() {
            assert_eq!(session.created_at, now - position as i64);
            assert_eq!(session.username, "root");
            assert!(session.is_root);
            assert_eq!(session.role, "admin");
            assert!(session.expires_at > now);
            assert_eq!(session.id.len(), 32);
            assert!(!session.current, "credencial ausente não marca current");
        }
        // `current` pela credencial (comparação por hash no store): só a
        // linha dela sai marcada — e nenhuma linha devolve token/hash.
        let (sessions, truncated) = service
            .list_sessions(&actor_for(Some("ses-unit-caller")))
            .unwrap();
        assert!(truncated);
        assert_eq!(sessions.len(), SESSION_LIST_LIMIT);
        assert!(sessions[0].current);
        assert!(
            sessions[1..].iter().all(|session| !session.current),
            "apenas a sessão da credencial marca current"
        );
    }

    #[test]
    fn revoke_session_by_id_outcomes_and_atomic_self_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let service = ConsoleAuthService::open(&path).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        let now = now_epoch().unwrap() as i64;
        let own_id = format!("{:032x}", 1);
        let victim_id = format!("{:032x}", 2);
        let foreign_id = format!("{:032x}", 3);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let user_id: i64 = conn
            .query_row(
                "SELECT id FROM console_users WHERE username = 'root'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for (id, token_hash) in [
            (own_id.clone(), hash_token("ses-unit-own")),
            (victim_id.clone(), "unit-victim".to_string()),
            (foreign_id.clone(), "unit-foreign".to_string()),
        ] {
            conn.execute(
                "INSERT INTO console_sessions (id, user_id, token_hash, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                raw_params![id, user_id, token_hash, now, now + 3_600],
            )
            .unwrap();
        }
        drop(conn);
        let (sessions, truncated) = service.list_sessions(&actor_for(None)).unwrap();
        assert!(!truncated);
        assert_eq!(sessions.len(), 3);

        // Própria sessão do chamador: `OwnSession` e a linha NUNCA sai por
        // aqui (o predicado atômico a protege — o banco continua com 3).
        assert_eq!(
            service
                .revoke_session_by_id(&actor_for(Some("ses-unit-own")), &own_id)
                .unwrap(),
            RevokeSessionOutcome::OwnSession
        );
        let (after_own, _) = service
            .list_sessions(&actor_for(Some("ses-unit-own")))
            .unwrap();
        assert_eq!(after_own.len(), 3, "self-revoke não toca a linha");
        assert!(after_own.iter().any(|session| session.current));

        // Sessão alheia (chamador com sessão): revogada, exatamente uma
        // linha sai e as demais seguem vivas.
        assert_eq!(
            service
                .revoke_session_by_id(&actor_for(Some("ses-unit-own")), &victim_id)
                .unwrap(),
            RevokeSessionOutcome::Revoked
        );
        let (after_victim, _) = service
            .list_sessions(&actor_for(Some("ses-unit-own")))
            .unwrap();
        assert_eq!(after_victim.len(), 2);
        assert!(!after_victim.iter().any(|session| session.id == victim_id));

        // Chamador sem sessão (root token estático): revoga sem a guarda se
        // aplicar — e id desconhecido é `NotFound`, não erro de store.
        assert_eq!(
            service
                .revoke_session_by_id(&actor_for(None), &foreign_id)
                .unwrap(),
            RevokeSessionOutcome::Revoked
        );
        assert_eq!(
            service
                .revoke_session_by_id(&actor_for(None), &format!("{:032x}", 99))
                .unwrap(),
            RevokeSessionOutcome::NotFound
        );
    }

    // ------------------------------------------------------------------
    // Limite compartilhado de hashes: ocupação determinística dos slots e
    // slot preso até o fim do CÁLCULO (não do futuro que o espera).
    // ------------------------------------------------------------------

    /// Par de canais std para sincronizar trabalho bloqueado (closure da
    /// pool de blocking) com o teste: `Sender` para o trabalho, `Receiver`
    /// para o teste.
    fn signal_pair() -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
        std::sync::mpsc::channel()
    }

    /// Aguarda um sinal de canal std (o trabalho bloqueado roda na thread de
    /// blocking; o `spawn_blocking` sai do runtime para fazer o `recv`),
    /// com timeout para o teste nunca pendurar: a ordem é decidida por
    /// canais, nunca por sleep.
    async fn await_channel_signal(rx: std::sync::mpsc::Receiver<()>, label: &str) {
        match tokio::time::timeout(
            Duration::from_secs(10),
            tokio::task::spawn_blocking(move || rx.recv()),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(_))) => panic!("{label}: canal fechado sem sinal"),
            Ok(Err(err)) => panic!("{label}: thread do sinal falhou: {err:?}"),
            Err(_) => panic!("{label}: timeout esperando o sinal"),
        }
    }

    /// Ocupação determinística dos 2 slots (sem sobreposição casual do pool
    /// de blocking): com limite 2 e três cálculos presos por canais, dois
    /// começam, o terceiro espera o slot (`available_permits() == 0` e
    /// contagem em voo 2) e, ao liberar um, o terceiro começa mantendo o
    /// pico em 2.
    #[tokio::test]
    async fn two_hash_slots_are_held_deterministically_before_the_third_calculation_starts() {
        let service = Arc::new(
            ConsoleAuthService::in_memory()
                .unwrap()
                .with_hash_concurrency(2),
        );

        // Três cálculos presos por canais: sinalizam o início, bloqueiam
        // até a liberação e sinalizam o fim.
        let (rel0, rel0_rx) = signal_pair();
        let (rel1, rel1_rx) = signal_pair();
        let (rel2, rel2_rx) = signal_pair();
        let (st0, st0_rx) = signal_pair();
        let (st1, st1_rx) = signal_pair();
        let (st2, st2_rx) = signal_pair();
        let (dn0, dn0_rx) = signal_pair();
        let (dn1, dn1_rx) = signal_pair();
        let (dn2, dn2_rx) = signal_pair();
        let blocked = |st: std::sync::mpsc::Sender<()>,
                       rel: std::sync::mpsc::Receiver<()>,
                       dn: std::sync::mpsc::Sender<()>| {
            move || {
                st.send(()).expect("sinal de início");
                rel.recv().expect("liberação do cálculo");
                dn.send(()).expect("sinal de fim");
            }
        };

        let permit0 = service.acquire_hash_slot().await.expect("slot 1 livre");
        let permit1 = service.acquire_hash_slot().await.expect("slot 2 livre");
        let j0 = service.spawn_password_calculation(permit0, blocked(st0, rel0_rx, dn0));
        let j1 = service.spawn_password_calculation(permit1, blocked(st1, rel1_rx, dn1));

        await_channel_signal(st0_rx, "início do cálculo 0").await;
        await_channel_signal(st1_rx, "início do cálculo 1").await;

        // Dois em voo e nenhum slot livre: o terceiro ainda não pode entrar.
        assert_eq!(service.hash_slots().available_permits(), 0);
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 2);
        assert_eq!(service.max_observed_hash_concurrency(), 2);

        // O terceiro espera o slot enquanto os dois primeiros seguem presos.
        let svc = Arc::clone(&service);
        let permit2_task = tokio::spawn(async move { svc.acquire_hash_slot().await });

        // Libera o primeiro: o terceiro entra e o pico continua 2.
        rel0.send(()).expect("libera o cálculo 0");
        await_channel_signal(dn0_rx, "fim do cálculo 0").await;
        let permit2 = permit2_task
            .await
            .expect("task do slot")
            .expect("slot do cálculo 2");
        let j2 = service.spawn_password_calculation(permit2, blocked(st2, rel2_rx, dn2));
        await_channel_signal(st2_rx, "início do cálculo 2").await;
        assert_eq!(service.hash_slots().available_permits(), 0);
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 2);
        assert_eq!(service.max_observed_hash_concurrency(), 2);

        // Limpeza: libera os demais; tudo volta a 0 em voo e 2 slots livres.
        rel1.send(()).expect("libera o cálculo 1");
        rel2.send(()).expect("libera o cálculo 2");
        await_channel_signal(dn1_rx, "fim do cálculo 1").await;
        await_channel_signal(dn2_rx, "fim do cálculo 2").await;
        j0.await.expect("cálculo 0 terminou");
        j1.await.expect("cálculo 1 terminou");
        j2.await.expect("cálculo 2 terminou");
        assert_eq!(service.hash_slots().available_permits(), 2);
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 0);
        assert_eq!(service.max_observed_hash_concurrency(), 2);
    }

    /// O slot fica preso até o fim do CÁLCULO, não do futuro que o espera:
    /// com limite 1 e um cálculo preso por canal, o futuro que o aguarda é
    /// descartado no meio (cliente desconectou) e o semáforo continua sem
    /// permit livre enquanto o cálculo roda; ao liberar o cálculo, o permit
    /// volta.
    #[tokio::test]
    async fn hash_slot_stays_held_until_the_blocked_calculation_finishes_even_if_waiter_drops() {
        let service = Arc::new(
            ConsoleAuthService::in_memory()
                .unwrap()
                .with_hash_concurrency(1),
        );

        let (release, release_rx) = signal_pair();
        let (started, started_rx) = signal_pair();
        let (done, done_rx) = signal_pair();

        // Mesma sequência de `login_async` (slot antes, cálculo dentro) num
        // futuro que o teste descarta no meio.
        let svc = Arc::clone(&service);
        let waiter = tokio::spawn(async move {
            let permit = svc.acquire_hash_slot().await.expect("slot único livre");
            let join = svc.spawn_password_calculation(permit, move || {
                started.send(()).expect("sinal de início");
                release_rx.recv().expect("liberação do cálculo");
                done.send(()).expect("sinal de fim");
            });
            join.await
        });

        await_channel_signal(started_rx, "início do cálculo").await;
        assert_eq!(service.hash_slots().available_permits(), 0);
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 1);

        // Cliente desconectou: o futuro que esperava o cálculo é descartado.
        waiter.abort();
        let _ = waiter.await;

        // Slot continua preso: o cálculo ainda roda na pool de blocking.
        assert_eq!(service.hash_slots().available_permits(), 0);
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 1);

        // O cálculo termina; só então o permit volta.
        release.send(()).expect("libera o cálculo");
        await_channel_signal(done_rx, "fim do cálculo").await;
        // `done` sai de dentro de `work()`, antes de o helper soltar o guard e
        // o permit: espere o permit voltar ao semáforo antes de olhar os
        // contadores (o guard cai antes do permit).
        let permit = tokio::time::timeout(
            Duration::from_secs(5),
            Arc::clone(service.hash_slots()).acquire_owned(),
        )
        .await
        .expect("o permit volta quando o cálculo termina")
        .expect("semáforo aberto");
        assert_eq!(service.hash_in_flight.load(Ordering::Relaxed), 0);
        drop(permit);
        assert_eq!(service.hash_slots().available_permits(), 1);
    }

    /// Raw stored row (everything except display flag/role, which the
    /// display write may move): `(id, username, hash, active, must_change,
    /// permissions, namespaces, workers, created_at)`.
    fn raw_user_row(
        path: &std::path::Path,
        username: &str,
    ) -> (i64, String, String, bool, bool, String, String, String, i64) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.query_row(
            "SELECT id, username, password_hash, active, must_change_password,
                    permissions, namespaces, workers, created_at
             FROM console_users WHERE username = ?1 COLLATE NOCASE",
            params![username],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? == 1,
                    row.get::<_, bool>(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .unwrap()
    }

    fn raw_display(path: &std::path::Path, username: &str) -> (String, bool) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.query_row(
            "SELECT role, is_root FROM console_users WHERE username = ?1 COLLATE NOCASE",
            params![username],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .unwrap()
    }

    fn open_root_err(path: &std::path::Path, name: &str) -> CoreError {
        match ConsoleAuthService::open_with_root_username(path, name) {
            Ok(_) => panic!("opening with root '{name}' should have failed"),
            Err(err) => err,
        }
    }

    /// File DB with `root` seeded and `boss` as an operator (scoped, so a
    /// scope change on switch would show). Returns the tempdir guard.
    fn db_with_boss() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.db");
        let service = ConsoleAuthService::open(&path).unwrap();
        service.seed_root_if_empty(Some(STRONG)).unwrap();
        service
            .store
            .create_user_record(
                &root_actor(),
                &ConsoleUserCreate {
                    username: "boss".to_string(),
                    password: None,
                    role: None,
                    permissions: vec!["workers:read".to_string()],
                    namespaces: vec!["@acme".to_string()],
                    workers: vec!["hello".to_string()],
                },
                &hash_password(OP_PASSWORD).unwrap(),
                1_700_000_000,
            )
            .unwrap();
        // `must_change_password` is set on creation; clear it so the boss
        // can log in as an ordinary operator before the switch.
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE console_users SET must_change_password = 0 WHERE username = 'boss'",
                [],
            )
            .unwrap();
        }
        drop(service);
        (dir, path)
    }

    #[test]
    fn configured_root_name_takes_over_authority_and_keeps_old_root_common() {
        let (_dir, path) = db_with_boss();
        let boss_before = raw_user_row(&path, "boss");
        let root_before = raw_user_row(&path, "root");

        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        assert_eq!(service.root_username(), "boss");

        // The chosen account gets the root principal and presentation.
        let boss_token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        let boss_principal = service.authenticate_session(&boss_token).unwrap();
        assert!(boss_principal.is_root);
        assert_eq!(boss_principal.name, "boss");
        assert_eq!(boss_principal.role, "admin");
        assert_eq!(boss_principal.permissions, vec!["*".to_string()]);

        // The old root still logs in, as a common admin account.
        let root_token = service.login(ip_a(), "root", STRONG).unwrap();
        let root_principal = service.authenticate_session(&root_token).unwrap();
        assert!(!root_principal.is_root);
        assert_eq!(root_principal.role, "admin");

        let boss_info = user_by_name(&service, "boss");
        assert!(boss_info.is_root);
        assert_eq!(boss_info.role, "admin");
        let root_info = user_by_name(&service, "root");
        assert!(!root_info.is_root);
        assert_eq!(root_info.role, "admin");
        assert!(root_info.active);

        // Stored data (id, name, hash, active, must_change, scopes,
        // created_at) did not move; only display role/is_root did.
        assert_eq!(raw_user_row(&path, "boss"), boss_before);
        assert_eq!(raw_user_row(&path, "root"), root_before);
        // Only the flag moves on the chosen account: its stored role stays
        // `operator`; presentation still answers `admin` by name.
        assert_eq!(raw_display(&path, "boss"), ("operator".to_string(), true));
        assert_eq!(raw_display(&path, "root"), ("admin".to_string(), false));

        // Protection follows the chosen root: it cannot be changed, and the
        // new root can change the old root.
        let boss_actor = service
            .verified_actor(&boss_principal, Some(&boss_token))
            .unwrap();
        let boss_id = boss_info.id;
        let err = service
            .update_user(
                &boss_actor,
                boss_id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_eq!(err.code, "USER_IMMUTABLE");
        assert!(raw_user_row(&path, "boss").3, "chosen root stays active");
        // The old root keeps its stored `"*"` scopes (decision 6), which
        // are not a valid grant set: changing it needs an explicit valid
        // final set, as for any common account.
        let changed = service
            .update_user(
                &boss_actor,
                root_info.id,
                &ConsoleUserPatch {
                    role: Some("operator".to_string()),
                    permissions: Some(vec!["workers:read".to_string()]),
                    namespaces: Some(vec!["*".to_string()]),
                    workers: Some(vec!["*".to_string()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(changed.role, "operator");
        assert!(!changed.is_root);
        drop(service);
    }

    #[test]
    fn configured_root_name_matches_case_insensitively() {
        let (_dir, path) = db_with_boss();
        let service = ConsoleAuthService::open_with_root_username(&path, "BOSS").unwrap();
        let token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert!(principal.is_root);
        assert_eq!(principal.name, "boss");
        assert!(user_by_name(&service, "boss").is_root);
        assert!(!user_by_name(&service, "root").is_root);
    }

    #[test]
    fn configured_root_missing_account_fails_without_writing() {
        let (_dir, path) = db_with_boss();
        let before = std::fs::read(&path).unwrap();
        let err = open_root_err(&path, "ghost");
        assert!(
            err.message.contains("EDGER_ROOT_USERNAME"),
            "{}",
            err.message
        );
        assert!(err.message.contains("does not exist"), "{}", err.message);
        assert_eq!(std::fs::read(&path).unwrap(), before, "failed open wrote");
        // The DB still opens with the real account afterwards.
        assert!(ConsoleAuthService::open_with_root_username(&path, "boss").is_ok());
    }

    #[test]
    fn configured_root_inactive_account_fails_without_writing() {
        let (_dir, path) = db_with_boss();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE console_users SET active = 0 WHERE username = 'boss'",
                [],
            )
            .unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let err = open_root_err(&path, "boss");
        assert!(
            err.message.contains("EDGER_ROOT_USERNAME"),
            "{}",
            err.message
        );
        assert!(err.message.contains("inactive"), "{}", err.message);
        assert_eq!(std::fs::read(&path).unwrap(), before, "failed open wrote");
    }

    #[test]
    fn invalid_root_username_fails_before_opening() {
        for name in ["a", "bad name", "-boss", "boss!", ""] {
            assert!(validate_root_username(name).is_err(), "{name:?}");
        }
        assert!(validate_root_username("boss").is_ok());
        assert!(validate_root_username("BOSS-1").is_ok());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        let err = open_root_err(&path, "bad name");
        assert!(
            err.message.contains("EDGER_ROOT_USERNAME"),
            "{}",
            err.message
        );
        assert!(!path.exists(), "invalid name must not create the store");
    }

    #[test]
    fn returning_to_default_root_restores_authority() {
        let (_dir, path) = db_with_boss();
        drop(ConsoleAuthService::open_with_root_username(&path, "boss").unwrap());
        let service = ConsoleAuthService::open(&path).unwrap();
        let root_token = service.login(ip_a(), "root", STRONG).unwrap();
        assert!(service.authenticate_session(&root_token).unwrap().is_root);
        let boss_token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        assert!(!service.authenticate_session(&boss_token).unwrap().is_root);
        assert!(user_by_name(&service, "root").is_root);
        assert!(!user_by_name(&service, "boss").is_root);
    }

    #[test]
    fn session_opened_before_switch_uses_authority_at_visit_time() {
        let (_dir, path) = db_with_boss();
        let (root_token, boss_token) = {
            let service = ConsoleAuthService::open(&path).unwrap();
            (
                service.login(ip_a(), "root", STRONG).unwrap(),
                service.login(ip_a(), "boss", OP_PASSWORD).unwrap(),
            )
        };
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        assert!(service.authenticate_session(&boss_token).unwrap().is_root);
        assert!(!service.authenticate_session(&root_token).unwrap().is_root);
    }

    #[test]
    fn seed_is_never_used_for_a_custom_root_name() {
        let service = ConsoleAuthService::in_memory_with_root_username("boss").unwrap();
        assert!(!service.seed_root_if_empty(Some(STRONG)).unwrap());
        assert!(!service.has_root_user().unwrap());

        let (_dir, path) = db_with_boss();
        let before = raw_user_row(&path, "boss");
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        assert!(!service.seed_root_if_empty(Some(STRONG_2)).unwrap());
        assert_eq!(raw_user_row(&path, "boss"), before);
    }

    #[test]
    fn root_principal_is_the_synthetic_one_with_the_account_name() {
        let service = seeded();
        let token = service.login(ip_a(), "root", STRONG).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert_eq!(principal, root_principal());

        let (_dir, path) = db_with_boss();
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        let token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        let mut expected = root_principal();
        expected.name = "boss".to_string();
        assert_eq!(service.authenticate_session(&token).unwrap(), expected);
    }

    #[test]
    fn configured_root_on_missing_file_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.db");
        let err = open_root_err(&path, "boss");
        assert!(
            err.message.contains("EDGER_ROOT_USERNAME"),
            "{}",
            err.message
        );
        assert!(!path.exists(), "refused open must not create the file");
    }

    #[test]
    fn configured_root_on_legacy_schema_refuses_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE console_users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                password_changed_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO console_users (username, password_hash, active, created_at, password_changed_at)
             VALUES ('root', ?1, 1, 1_700_000_000, 1_700_000_000)",
            raw_params![hash_password(STRONG).unwrap()],
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let err = open_root_err(&path, "boss");
        assert!(err.message.contains("does not exist"), "{}", err.message);
        assert_eq!(std::fs::read(&path).unwrap(), before, "refused open wrote");
    }

    #[test]
    fn configured_root_on_legacy_schema_migrates_and_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE console_users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                password_changed_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            );",
        )
        .unwrap();
        for (username, password) in [("root", STRONG), ("boss", OP_PASSWORD)] {
            conn.execute(
                "INSERT INTO console_users (username, password_hash, active, created_at, password_changed_at)
                 VALUES (?1, ?2, 1, 1_700_000_000, 1_700_000_000)",
                raw_params![username, hash_password(password).unwrap()],
            )
            .unwrap();
        }
        drop(conn);
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        let token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        assert!(service.authenticate_session(&token).unwrap().is_root);
        assert!(user_by_name(&service, "boss").is_root);
        assert!(!user_by_name(&service, "root").is_root);
    }

    #[test]
    fn chosen_operator_keeps_its_role_and_scopes_after_returning_to_default() {
        let (_dir, path) = db_with_boss();
        let before = raw_user_row(&path, "boss");
        drop(ConsoleAuthService::open_with_root_username(&path, "boss").unwrap());
        let service = ConsoleAuthService::open(&path).unwrap();
        let info = user_by_name(&service, "boss");
        assert!(!info.is_root);
        assert_eq!(info.role, "operator");
        assert_eq!(info.permissions, vec!["workers:read".to_string()]);
        assert_eq!(info.namespaces, vec!["@acme".to_string()]);
        assert_eq!(info.workers, vec!["hello".to_string()]);
        let token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert!(!principal.is_root);
        assert_eq!(principal.role, "operator");
        assert_eq!(raw_user_row(&path, "boss"), before);
    }

    #[test]
    fn root_account_cannot_be_deleted_even_when_another_account_is_root() {
        let (_dir, path) = db_with_boss();
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        let boss_token = service.login(ip_a(), "boss", OP_PASSWORD).unwrap();
        let boss_principal = service.authenticate_session(&boss_token).unwrap();
        let boss_actor = service
            .verified_actor(&boss_principal, Some(&boss_token))
            .unwrap();
        let root_id = user_by_name(&service, "root").id;
        let boss_id = user_by_name(&service, "boss").id;
        // Deleting `root` is refused; the configured root is protected too.
        assert_eq!(
            service.delete_user(&boss_actor, root_id).unwrap_err().code,
            "USER_IMMUTABLE"
        );
        assert_eq!(
            service.delete_user(&boss_actor, boss_id).unwrap_err().code,
            "USER_IMMUTABLE"
        );
        // Disabling `root` stays allowed for the new root (with an explicit
        // valid final grant set, as for any common account).
        let disabled = service
            .update_user(
                &boss_actor,
                root_id,
                &ConsoleUserPatch {
                    disabled: Some(true),
                    permissions: Some(vec!["workers:read".to_string()]),
                    namespaces: Some(vec!["*".to_string()]),
                    workers: Some(vec!["*".to_string()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!disabled.active);
        assert!(!disabled.is_root);
    }

    /// The changes as the console sends them: only what changes, or the
    /// permissions as the list shows them.
    #[test]
    fn the_chosen_root_disables_and_demotes_the_old_one() {
        let (_dir, path) = db_with_boss();
        let service = ConsoleAuthService::open_with_root_username(&path, "boss").unwrap();
        let shown = user_by_name(&service, "root");
        assert_eq!(shown.permissions, edger_core::security::PERMISSION_CATALOG);
        let old_root = service.login(ip_a(), "root", STRONG).unwrap();
        let old_root = service.authenticate_session(&old_root).unwrap();
        assert_eq!(old_root.permissions, shown.permissions);

        let change = |patch: ConsoleUserPatch| {
            service
                .update_user(&root_actor(), shown.id, &patch)
                .unwrap()
        };
        let disabled = change(ConsoleUserPatch {
            disabled: Some(true),
            ..Default::default()
        });
        assert!(!disabled.active);
        let demoted = change(ConsoleUserPatch {
            role: Some("operator".to_string()),
            permissions: Some(shown.permissions.clone()),
            ..Default::default()
        });
        assert_eq!(demoted.role, "operator");
        drop(service);

        // Back to the default, `root` has what it had, but is not enabled.
        let service = ConsoleAuthService::open(&path).unwrap();
        let back = user_by_name(&service, "root");
        assert!(back.is_root && !back.active);
        assert_eq!(back.permissions, vec!["*".to_string()]);
    }

    #[test]
    fn is_root_column_does_not_grant_authority() {
        let service = seeded();
        let alice_id = operator_user_id(&service);
        // The column says root for a common account, written after opening.
        {
            let conn = service.store.conn.write().unwrap();
            conn.execute(
                "UPDATE console_users SET is_root = 1 WHERE username = 'alice'",
                [],
            )
            .unwrap();
        }
        let token = service.login(ip_a(), "alice", OP_PASSWORD).unwrap();
        let principal = service.authenticate_session(&token).unwrap();
        assert!(!principal.is_root);
        assert_eq!(principal.role, "operator");
        let info = user_by_name(&service, "alice");
        assert!(!info.is_root);
        assert_eq!(info.role, "operator");
        // Protections do not follow the column either: a root actor can
        // still change the account.
        let changed = service
            .update_user(
                &root_actor(),
                alice_id,
                &ConsoleUserPatch {
                    role: Some("admin".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(changed.role, "admin");
        assert!(!changed.is_root);
    }
}

#[cfg(test)]
#[path = "console_store_locked_tests.rs"]
mod locked_tests;
