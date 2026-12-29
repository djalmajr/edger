//! API keys persistentes do control plane: SQLite no PVC + service com cache.
//!
//! Ressuscita o `SqliteApiKeyStore` do `edger-ext-auth` removido no Epic 17.A
//! (a objeção era persistência em K8s; hoje o PVC de user workers é padrão) e
//! o moderniza: escopo por worker, `last_used_at`, e revogação TERMINAL
//! (`revoked_at`, sem reativação — padrão tenancit) com delete exigindo
//! revogação prévia. O hash é o mesmo contrato da época
//! (`sha256("edger-auth-v1:" || raw)`), hex.
//!
//! Runtime no padrão apigate: lookup por hash servido de um cache em memória
//! com TTL, limpo inteiro em qualquer mutação; `last_used` com throttle para
//! o hot path não virar write amplification.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use edger_core::admin::UpdateApiKeyRequest;
use edger_core::{
    normalize_host_scope, validate_key_grant, validate_rate_limit_grant, validate_scope_entries,
    AdminApiKeyCreatedResponse, AdminApiKeyInfo, ApiKeyChange, ApiKeyPrincipal, ApiKeyStore,
    CoreError, CreateApiKeyRequest, KeyRateLimit, NewApiKey, RotateApiKeyRequest, ScopeKind,
    MAX_ROTATION_GRACE_SECS, PERMISSION_CATALOG,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::boot_wait::set_wait;
use crate::key_rate_limit::KeyRateLimiter;
use crate::sqlite_store::{StoreConnection, WAIT};

/// Prefixo discriminante (padrão `lwc_` do Studio): é ele que decide se um
/// Bearer toca o SQLite — JWTs de OIDC nunca pagam o lookup.
pub const API_KEY_PREFIX: &str = "egk_";

const CACHE_TTL: Duration = Duration::from_secs(60);
const TOUCH_THROTTLE: Duration = Duration::from_secs(60);

pub struct SqliteApiKeyStore {
    conn: StoreConnection,
    /// Caminho do arquivo de banco (None em memória). O export de estado (D36)
    /// usa o caminho para excluir o arquivo bruto do zip e para apontar a
    /// cópia consistente produzida por `VACUUM INTO`.
    path: Option<PathBuf>,
}

impl SqliteApiKeyStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let path = path.as_ref();
        let mut conn = Connection::open(path).map_err(db_err)?;
        set_wait(&mut conn, WAIT).map_err(db_err)?;
        Self::init_schema(&mut conn)?;
        Ok(Self {
            conn: StoreConnection::with_reader(conn, path).map_err(db_err)?,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn in_memory() -> Result<Self, CoreError> {
        let mut conn = Connection::open_in_memory().map_err(db_err)?;
        Self::init_schema(&mut conn)?;
        Ok(Self {
            conn: StoreConnection::in_memory(conn),
            path: None,
        })
    }

    /// Caminho do arquivo de banco, se o store persiste em arquivo.
    pub fn db_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Cópia consistente do banco em `target` (D36): `VACUUM INTO` produz um
    /// arquivo completo e válido do ponto de vista transacional, executado
    /// pela própria conexão (segurando o Mutex do store). O destino deve
    /// ainda não existir; o caller usa um caminho temporário.
    pub fn export_to(&self, target: &Path) -> Result<(), CoreError> {
        let conn = self.conn.write()?;
        conn.execute(
            "VACUUM INTO ?1",
            params![target.to_string_lossy().into_owned()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn init_schema(conn: &mut Connection) -> Result<(), CoreError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS api_keys (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                key_hash TEXT NOT NULL UNIQUE,
                key_prefix TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT 'operator',
                permissions TEXT NOT NULL,
                namespaces TEXT NOT NULL,
                workers TEXT NOT NULL DEFAULT '["*"]',
                expires_at INTEGER,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                last_used_at INTEGER,
                revoked_at INTEGER,
                hosts TEXT,
                previous_hash TEXT,
                previous_valid_until INTEGER,
                rate_per_minute INTEGER,
                rate_burst INTEGER
            );
            "#,
        )
        .map_err(db_err)?;
        Self::add_later_columns(conn)?;
        Self::migrate_permissions(conn)?;
        Ok(())
    }

    /// The columns that came after the first table: `hosts` (EDG-103), the
    /// secret from before a rotation (EDG-65) and the limit (EDG-63). They are nullable and without a
    /// default, so an existing key stays without them and the previous binary,
    /// which names its columns, keeps reading and writing the table. The check
    /// and the change share one write transaction, so two processes opening the
    /// same file do not add a column twice.
    fn add_later_columns(conn: &mut Connection) -> Result<(), CoreError> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        for (name, kind) in [
            ("hosts", "TEXT"),
            ("previous_hash", "TEXT"),
            ("previous_valid_until", "INTEGER"),
            ("rate_per_minute", "INTEGER"),
            ("rate_burst", "INTEGER"),
        ] {
            let present: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM pragma_table_info('api_keys') WHERE name = ?1)",
                    [name],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            if !present {
                tx.execute_batch(&format!("ALTER TABLE api_keys ADD COLUMN {name} {kind}"))
                    .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    /// Migração de dados para o catálogo v1 (PRAGMA user_version): as keys
    /// criadas antes das permissões de arquivos e do toggle mantêm as
    /// capacidades que as antigas davam — `workers:read` segue listando e
    /// baixando arquivos, `workers:install` segue subindo, `workers:promote`
    /// segue ligando/desligando. `files:delete` NUNCA é concedida: era
    /// capacidade inexistente. Idempotente — com user_version >= 1 é no-op.
    /// A versão é lida na transação que grava: duas instâncias que abrem o
    /// mesmo arquivo não migram as mesmas linhas.
    fn migrate_permissions(conn: &mut Connection) -> Result<(), CoreError> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let user_version: i64 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(db_err)?;
        if user_version >= 1 {
            return Ok(());
        }
        let rows: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare("SELECT id, permissions FROM api_keys")
                .map_err(db_err)?;
            let collected = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db_err)?;
            collected.collect::<Result<Vec<_>, _>>().map_err(db_err)?
        };
        let mut migrated = 0;
        for (id, permissions_json) in rows {
            let permissions: Vec<String> =
                serde_json::from_str(&permissions_json).map_err(json_err)?;
            let next = migrate_permissions_list(&permissions);
            if next != permissions {
                migrated += 1;
                tx.execute(
                    "UPDATE api_keys SET permissions = ?2 WHERE id = ?1",
                    params![id, serde_json::to_string(&next).map_err(json_err)?],
                )
                .map_err(db_err)?;
            }
        }
        tx.execute_batch("PRAGMA user_version = 1")
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        if migrated > 0 {
            tracing::info!(migrated, "api key permissions migrated to catalog v1");
        }
        Ok(())
    }

    fn hash_key(raw_key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"edger-auth-v1:");
        hasher.update(raw_key.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn key_prefix(raw_key: &str) -> String {
        raw_key.chars().take(12).collect()
    }
}

/// `perm' = perm ∪ {files:read se workers:read} ∪ {files:write se
/// workers:install} ∪ {workers:toggle se workers:promote}`, deduplicada
/// (inclusive de permissões legadas repetidas — `validate_key_grant` aceita
/// entradas repetidas e elas persistem) e na ordem do catálogo; as
/// desconhecidas (se houver) ficam no fim, em ordem original. `files:delete`
/// nunca entra: era capacidade inexistente.
fn migrate_permissions_list(permissions: &[String]) -> Vec<String> {
    let owned: Vec<&str> = permissions.iter().map(String::as_str).collect();
    let mut migrated: Vec<&str> = Vec::new();
    for permission in &owned {
        if !migrated.contains(permission) {
            migrated.push(permission);
        }
    }
    for (source, target) in [
        ("workers:read", "files:read"),
        ("workers:install", "files:write"),
        ("workers:promote", "workers:toggle"),
    ] {
        if owned.contains(&source) && !migrated.contains(&target) {
            migrated.push(target);
        }
    }
    migrated.sort_by_key(|permission| {
        PERMISSION_CATALOG
            .iter()
            .position(|candidate| *candidate == *permission)
            .unwrap_or(usize::MAX)
    });
    migrated.into_iter().map(str::to_string).collect()
}

type KeyRow = (
    u64,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<KeyRateLimit>,
);

const KEY_COLUMNS: &str = "id, name, key_prefix, role, permissions, namespaces, workers, \
     expires_at, created_at, last_used_at, revoked_at, hosts, previous_valid_until, \
     rate_per_minute, rate_burst";

fn map_key_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KeyRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get::<_, Option<u32>>(13)?
            .zip(row.get(14)?)
            .map(|(per_minute, burst)| KeyRateLimit { per_minute, burst }),
    ))
}

fn info_from_row(row: KeyRow) -> Result<AdminApiKeyInfo, CoreError> {
    let (
        id,
        name,
        key_prefix,
        role,
        permissions_json,
        namespaces_json,
        workers_json,
        expires_at,
        created_at,
        last_used_at,
        revoked_at,
        hosts_json,
        previous_valid_until,
        rate_limit,
    ) = row;
    Ok(AdminApiKeyInfo {
        id,
        name,
        key_prefix,
        role,
        permissions: serde_json::from_str(&permissions_json).map_err(json_err)?,
        namespaces: serde_json::from_str(&namespaces_json).map_err(json_err)?,
        workers: serde_json::from_str(&workers_json).map_err(json_err)?,
        hosts: hosts_json
            .map(|hosts| serde_json::from_str(&hosts))
            .transpose()
            .map_err(json_err)?,
        created_at: created_at as u64,
        last_used_at: last_used_at.map(|v| v as u64),
        expires_at: expires_at.map(|v| v as u64),
        revoked_at: revoked_at.map(|v| v as u64),
        previous_valid_until: previous_valid_until.map(|v| v as u64),
        rate_limit,
    })
}

impl ApiKeyStore for SqliteApiKeyStore {
    fn lookup_by_key(&self, raw_key: &str) -> Result<Option<ApiKeyPrincipal>, CoreError> {
        let hash = Self::hash_key(raw_key);
        let conn = self.conn.read()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {KEY_COLUMNS}, key_hash = ?1 FROM api_keys
                 WHERE (key_hash = ?1 OR previous_hash = ?1) AND revoked_at IS NULL"
            ))
            .map_err(db_err)?;
        let found = stmt
            .query_row(params![hash], |row| {
                Ok((map_key_row(row)?, row.get::<_, bool>(15)?))
            })
            .optional()
            .map_err(db_err)?;
        let Some((row, current)) = found else {
            return Ok(None);
        };
        let mut info = info_from_row(row)?;
        if !current {
            // (EDG-65) The deadline of the previous secret is the one of the
            // principal, so the cache ends it too.
            let Some(until) = info.previous_valid_until else {
                return Ok(None);
            };
            info.expires_at = Some(info.expires_at.map_or(until, |own| own.min(until)));
        }
        if let Some(exp) = info.expires_at {
            if exp < now_epoch()? {
                return Ok(None);
            }
        }
        Ok(Some(ApiKeyPrincipal {
            id: info.id,
            name: info.name,
            key_prefix: info.key_prefix,
            role: info.role,
            permissions: info.permissions,
            namespaces: info.namespaces,
            workers: info.workers,
            hosts: info.hosts,
            is_root: false,
            expires_at: info.expires_at,
            rate_limit: info.rate_limit,
        }))
    }

    fn list_keys(&self) -> Result<Vec<AdminApiKeyInfo>, CoreError> {
        let conn = self.conn.read()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {KEY_COLUMNS} FROM api_keys ORDER BY id ASC"
            ))
            .map_err(db_err)?;
        let rows = stmt.query_map([], map_key_row).map_err(db_err)?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(info_from_row(row.map_err(db_err)?)?);
        }
        Ok(keys)
    }

    fn get_key(&self, id: u64) -> Result<Option<AdminApiKeyInfo>, CoreError> {
        let conn = self.conn.read()?;
        let mut stmt = conn
            .prepare(&format!("SELECT {KEY_COLUMNS} FROM api_keys WHERE id = ?1"))
            .map_err(db_err)?;
        let mut rows = stmt.query_map(params![id], map_key_row).map_err(db_err)?;
        match rows.next() {
            Some(row) => Ok(Some(info_from_row(row.map_err(db_err)?)?)),
            None => Ok(None),
        }
    }

    fn update_key(&self, id: u64, change: ApiKeyChange<'_>) -> Result<AdminApiKeyInfo, CoreError> {
        let permissions_json = change
            .permissions
            .map(serde_json::to_string)
            .transpose()
            .map_err(json_err)?;
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(db_err)?;
        let revoked_at: Option<i64> = tx
            .query_row(
                "SELECT revoked_at FROM api_keys WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("api key {id} not found")))?;
        if revoked_at.is_some() {
            return Err(CoreError::new(
                "KEY_REVOKED",
                "revoked api keys cannot be edited",
            ));
        }
        if let Some(permissions_json) = permissions_json {
            tx.execute(
                "UPDATE api_keys SET permissions = ?2 WHERE id = ?1",
                params![id, permissions_json],
            )
            .map_err(db_err)?;
        }
        if let Some(limit) = change.rate_limit {
            tx.execute(
                "UPDATE api_keys SET rate_per_minute = ?2, rate_burst = ?3 WHERE id = ?1",
                params![
                    id,
                    limit.map(|limit| limit.per_minute),
                    limit.map(|limit| limit.burst)
                ],
            )
            .map_err(db_err)?;
        }
        let key = {
            let mut stmt = tx
                .prepare(&format!("SELECT {KEY_COLUMNS} FROM api_keys WHERE id = ?1"))
                .map_err(db_err)?;
            let row = stmt.query_row(params![id], map_key_row).map_err(db_err)?;
            info_from_row(row)?
        };
        tx.commit().map_err(db_err)?;
        Ok(key)
    }

    fn rotate_key(
        &self,
        id: u64,
        raw_key: &str,
        previous_valid_until: Option<u64>,
    ) -> Result<AdminApiKeyInfo, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(db_err)?;
        let key = tx
            .query_row(
                &format!("SELECT {KEY_COLUMNS} FROM api_keys WHERE id = ?1"),
                params![id],
                map_key_row,
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("api key {id} not found")))?;
        let key = info_from_row(key)?;
        refuse_ended_key(&key)?;
        // Without a grace nothing of the previous secret stays.
        tx.execute(
            "UPDATE api_keys SET key_prefix = ?3, previous_valid_until = ?4,
                previous_hash = CASE WHEN ?4 IS NULL THEN NULL ELSE key_hash END,
                key_hash = ?2
             WHERE id = ?1",
            params![
                id,
                Self::hash_key(raw_key),
                Self::key_prefix(raw_key),
                previous_valid_until.map(|until| until as i64)
            ],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(AdminApiKeyInfo {
            key_prefix: Self::key_prefix(raw_key),
            previous_valid_until,
            ..key
        })
    }

    fn insert_key(&self, new_key: NewApiKey<'_>) -> Result<u64, CoreError> {
        let hash = Self::hash_key(new_key.raw_key);
        let prefix = Self::key_prefix(new_key.raw_key);
        let permissions_json = serde_json::to_string(new_key.permissions).map_err(json_err)?;
        let namespaces_json = serde_json::to_string(new_key.namespaces).map_err(json_err)?;
        let workers_json = serde_json::to_string(new_key.workers).map_err(json_err)?;
        let hosts_json = new_key
            .hosts
            .map(serde_json::to_string)
            .transpose()
            .map_err(json_err)?;
        let conn = self.conn.write()?;
        conn.execute(
            "INSERT INTO api_keys (name, key_hash, key_prefix, role, permissions, namespaces, workers, expires_at, hosts, rate_per_minute, rate_burst)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                new_key.name,
                hash,
                prefix,
                new_key.role,
                permissions_json,
                namespaces_json,
                workers_json,
                new_key.expires_at.map(|v| v as i64),
                hosts_json,
                new_key.rate_limit.map(|limit| limit.per_minute),
                new_key.rate_limit.map(|limit| limit.burst)
            ],
        )
        .map_err(db_err)?;
        Ok(conn.last_insert_rowid() as u64)
    }

    fn revoke_key(&self, id: u64) -> Result<bool, CoreError> {
        let now = now_epoch()? as i64;
        let conn = self.conn.write()?;
        // Idempotente: revogar de novo não reescreve o timestamp original.
        let changed = conn
            .execute(
                "UPDATE api_keys SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                params![id, now],
            )
            .map_err(db_err)?;
        if changed > 0 {
            return Ok(true);
        }
        let mut stmt = conn
            .prepare("SELECT 1 FROM api_keys WHERE id = ?1")
            .map_err(db_err)?;
        stmt.exists(params![id]).map_err(db_err)
    }

    fn delete_key(&self, id: u64) -> Result<bool, CoreError> {
        let mut conn = self.conn.write()?;
        let tx = conn.write().map_err(db_err)?;
        let found: Option<Option<i64>> = tx
            .query_row(
                "SELECT revoked_at FROM api_keys WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let Some(revoked_at) = found else {
            return Ok(false);
        };
        if revoked_at.is_none() {
            return Err(CoreError::new(
                "KEY_NOT_REVOKED",
                "revoke the key before deleting it",
            ));
        }
        tx.execute("DELETE FROM api_keys WHERE id = ?1", params![id])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    fn touch_last_used(&self, id: u64) -> Result<(), CoreError> {
        let now = now_epoch()? as i64;
        let conn = self.conn.write()?;
        conn.execute(
            "UPDATE api_keys SET last_used_at = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(db_err)?;
        Ok(())
    }
}

/// A key that no longer works has no secret to replace.
fn refuse_ended_key(key: &AdminApiKeyInfo) -> Result<(), CoreError> {
    if key.revoked_at.is_some() {
        return Err(CoreError::new(
            "KEY_REVOKED",
            "revoked api keys cannot be rotated",
        ));
    }
    if key
        .expires_at
        .is_some_and(|at| at < now_epoch().unwrap_or(0))
    {
        return Err(CoreError::new(
            "KEY_EXPIRED",
            "the api key has expired: create another one",
        ));
    }
    Ok(())
}

/// O serviço que o resto do orchestrator enxerga: autenticação com cache e o
/// ciclo de gestão com a anti-escalada aplicada ANTES do insert.
pub struct ApiKeyService {
    store: SqliteApiKeyStore,
    cache: RwLock<HashMap<String, (ApiKeyPrincipal, Instant, u64)>>,
    cache_generation: AtomicU64,
    last_touch: RwLock<HashMap<u64, Instant>>,
    rate_limiter: KeyRateLimiter,
    #[cfg(test)]
    after_store_lookup: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ApiKeyService {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        Ok(Self::from_store(SqliteApiKeyStore::open(path)?))
    }

    pub fn in_memory() -> Result<Self, CoreError> {
        Ok(Self::from_store(SqliteApiKeyStore::in_memory()?))
    }

    fn from_store(store: SqliteApiKeyStore) -> Self {
        Self {
            store,
            cache: RwLock::new(HashMap::new()),
            cache_generation: AtomicU64::new(0),
            last_touch: RwLock::new(HashMap::new()),
            rate_limiter: KeyRateLimiter::default(),
            #[cfg(test)]
            after_store_lookup: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn rate_limiter(&self) -> &KeyRateLimiter {
        &self.rate_limiter
    }

    /// Principal vivo para a credencial, ou None (inexistente/revogada/
    /// expirada — indistinguíveis de propósito: 401 é 401).
    pub fn authenticate(&self, raw_key: &str) -> Option<ApiKeyPrincipal> {
        match self.try_authenticate(raw_key) {
            Ok(principal) => principal,
            Err(err) => {
                tracing::warn!(code = %err.code, "api key lookup failed: {}", err.message);
                None
            }
        }
    }

    /// Authenticate while preserving store failures for HTTP control-plane
    /// callers that must distinguish database errors from invalid keys.
    pub fn try_authenticate(&self, raw_key: &str) -> Result<Option<ApiKeyPrincipal>, CoreError> {
        let principal = match self.cached(raw_key)? {
            Some(known) => known,
            None => self.look_up(raw_key)?,
        };
        if let Some(principal) = &principal {
            if self.touch_is_due(principal.id) {
                self.touch(principal.id);
            }
        }
        Ok(principal)
    }

    /// [`Self::try_authenticate`] for asynchronous code. The date of the last use
    /// never holds the answer: it is written when nothing else is.
    pub(crate) async fn try_authenticate_async(
        self: &Arc<Self>,
        raw_key: &str,
    ) -> Result<Option<ApiKeyPrincipal>, CoreError> {
        let principal = match self.cached(raw_key)? {
            Some(known) => known,
            None => {
                let raw_key = raw_key.to_owned();
                self.reading(move |keys| keys.look_up(&raw_key)).await?
            }
        };
        if let Some(id) = principal.as_ref().map(|principal| principal.id) {
            if self.touch_is_due(id) {
                if let Some(turn) = self.store.conn.free_write_turn() {
                    let keys = Arc::clone(self);
                    turn.run_aside(move || {
                        keys.touch(id);
                        Ok(())
                    })
                    .await;
                }
            }
        }
        Ok(principal)
    }

    /// Run `work`, which only reads, away from the threads of the runtime.
    pub(crate) async fn reading<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        let (turn, keys) = (self.store.conn.read_turn().await?, Arc::clone(self));
        turn.run(move || work(&keys)).await
    }

    /// The same for `work` that writes.
    pub(crate) async fn writing<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        let (turn, keys) = (self.store.conn.write_turn().await?, Arc::clone(self));
        turn.run(move || work(&keys)).await
    }

    /// What the memory says about the key: `Some(None)` is a key that expired,
    /// and `None` that the store has to say.
    fn cached(&self, raw_key: &str) -> Result<Option<Option<ApiKeyPrincipal>>, CoreError> {
        let cache_key = SqliteApiKeyStore::hash_key(raw_key);
        let lookup_generation = self.cache_generation.load(Ordering::SeqCst);
        if let Ok(cache) = self.cache.read() {
            if let Some((principal, at, generation)) = cache.get(&cache_key) {
                if *generation == lookup_generation && at.elapsed() < CACHE_TTL {
                    // (EDG-35) The cached principal must not outlive the
                    // key's absolute expiration: the store's
                    // `lookup_by_key` re-checks `expires_at` on every cold
                    // lookup, but the cache used to serve the entry up to
                    // the TTL without re-validating the deadline. Same
                    // clock and same comparison as the store (expired
                    // when `expires_at < now`); the entry is rejected AND
                    // removed so the next lookup does not serve it again.
                    if let Some(expires_at) = principal.expires_at {
                        if expires_at < now_epoch()? {
                            drop(cache);
                            if let Ok(mut cache) = self.cache.write() {
                                cache.remove(&cache_key);
                            }
                            return Ok(Some(None));
                        }
                    }
                    let principal = principal.clone();
                    drop(cache);
                    if self.cache_generation.load(Ordering::SeqCst) == lookup_generation {
                        return Ok(Some(Some(principal)));
                    }
                }
            }
        }
        Ok(None)
    }

    fn look_up(&self, raw_key: &str) -> Result<Option<ApiKeyPrincipal>, CoreError> {
        let cache_key = SqliteApiKeyStore::hash_key(raw_key);
        let lookup_generation = self.cache_generation.load(Ordering::SeqCst);
        let Some(principal) = self.store.lookup_by_key(raw_key)? else {
            return Ok(None);
        };
        #[cfg(test)]
        if let Some(hook) = self
            .after_store_lookup
            .lock()
            .ok()
            .and_then(|mut hook| hook.take())
        {
            hook();
        }
        if let Ok(mut cache) = self.cache.write() {
            if self.cache_generation.load(Ordering::SeqCst) == lookup_generation {
                cache.insert(
                    cache_key,
                    (principal.clone(), Instant::now(), lookup_generation),
                );
            }
        }
        Ok(Some(principal))
    }

    fn touch_is_due(&self, id: u64) -> bool {
        self.last_touch.read().map_or(true, |touched| {
            touched
                .get(&id)
                .is_none_or(|at| at.elapsed() >= TOUCH_THROTTLE)
        })
    }

    fn touch(&self, id: u64) {
        if let Ok(mut touched) = self.last_touch.write() {
            touched.insert(id, Instant::now());
        }
        if let Err(err) = self.store.touch_last_used(id) {
            tracing::warn!(code = %err.code, "api key touch failed: {}", err.message);
        }
    }

    /// Every key is read again from the store on its next use.
    pub(crate) fn clear_cache(&self) {
        self.cache_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut cache) = self.cache.write() {
            cache.clear();
        }
    }

    pub fn create(
        &self,
        creator: &ApiKeyPrincipal,
        request: CreateApiKeyRequest,
    ) -> Result<AdminApiKeyCreatedResponse, CoreError> {
        let name = request.name.trim();
        if name.is_empty() || name.len() > 80 {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "name must be 1-80 characters",
            ));
        }
        let hosts = request
            .hosts
            .as_deref()
            .map(normalize_host_scope)
            .transpose()?;
        validate_scope_entries(ScopeKind::Namespace, &request.namespaces, &[])?;
        validate_scope_entries(ScopeKind::Worker, &request.workers, &[])?;
        validate_key_grant(
            creator,
            &request.permissions,
            &request.namespaces,
            &request.workers,
            hosts.as_deref(),
        )?;
        validate_rate_limit_grant(creator, request.rate_limit)?;
        if let Some(expires_at) = request.expires_at {
            if expires_at <= now_epoch()? {
                return Err(CoreError::new(
                    "VALIDATION_ERROR",
                    "expiresAt must be in the future",
                ));
            }
        }
        let raw_key = generate_api_key();
        let role = request.role.as_deref().unwrap_or("operator");
        let id = self.store.insert_key(NewApiKey {
            raw_key: &raw_key,
            name,
            role,
            permissions: &request.permissions,
            namespaces: &request.namespaces,
            workers: &request.workers,
            hosts: hosts.as_deref(),
            expires_at: request.expires_at,
            rate_limit: request.rate_limit,
        })?;
        let key = self
            .store
            .get_key(id)?
            .ok_or_else(|| CoreError::new("STORE_ERROR", "inserted key vanished"))?;
        Ok(AdminApiKeyCreatedResponse { key, raw_key })
    }

    pub fn update(
        &self,
        editor: &ApiKeyPrincipal,
        id: u64,
        request: &UpdateApiKeyRequest,
    ) -> Result<AdminApiKeyInfo, CoreError> {
        if request.permissions.is_none() && request.rate_limit.is_none() {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                "nothing to change: send permissions or rateLimit",
            ));
        }
        let existing = self
            .store
            .get_key(id)?
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("api key {id} not found")))?;
        if existing.revoked_at.is_some() {
            return Err(CoreError::new(
                "KEY_REVOKED",
                "revoked api keys cannot be edited",
            ));
        }
        validate_key_grant(
            editor,
            request
                .permissions
                .as_deref()
                .unwrap_or(&existing.permissions),
            &existing.namespaces,
            &existing.workers,
            existing.hosts.as_deref(),
        )?;
        validate_rate_limit_grant(editor, request.rate_limit.unwrap_or(existing.rate_limit))?;
        let updated = self.store.update_key(
            id,
            ApiKeyChange {
                permissions: request.permissions.as_deref(),
                rate_limit: request.rate_limit,
            },
        )?;
        self.clear_cache();
        Ok(updated)
    }

    /// (EDG-65) A new secret for the key, shown only here. Who rotates gets a
    /// credential with all that the key may do, so it has to be able to create
    /// one like it.
    pub fn rotate(
        &self,
        editor: &ApiKeyPrincipal,
        id: u64,
        request: &RotateApiKeyRequest,
    ) -> Result<AdminApiKeyCreatedResponse, CoreError> {
        if request.grace_seconds > MAX_ROTATION_GRACE_SECS {
            return Err(CoreError::new(
                "VALIDATION_ERROR",
                format!("graceSeconds must be at most {MAX_ROTATION_GRACE_SECS}"),
            ));
        }
        let existing = self
            .store
            .get_key(id)?
            .ok_or_else(|| CoreError::new("NOT_FOUND", format!("api key {id} not found")))?;
        refuse_ended_key(&existing)?;
        validate_key_grant(
            editor,
            &existing.permissions,
            &existing.namespaces,
            &existing.workers,
            existing.hosts.as_deref(),
        )?;
        validate_rate_limit_grant(editor, existing.rate_limit)?;
        let previous_valid_until = match request.grace_seconds {
            0 => None,
            grace => Some(now_epoch()? + grace),
        };
        let raw_key = generate_api_key();
        let key = self.store.rotate_key(id, &raw_key, previous_valid_until)?;
        self.clear_cache();
        Ok(AdminApiKeyCreatedResponse { key, raw_key })
    }

    pub fn list(&self) -> Result<Vec<AdminApiKeyInfo>, CoreError> {
        self.store.list_keys()
    }

    /// `false` = id inexistente. Revogação é terminal e derruba o cache.
    pub fn revoke(&self, id: u64) -> Result<bool, CoreError> {
        let found = self.store.revoke_key(id)?;
        self.clear_cache();
        self.rate_limiter.forget(id);
        Ok(found)
    }

    /// `false` = id inexistente; key viva devolve `KEY_NOT_REVOKED`.
    pub fn delete(&self, id: u64) -> Result<bool, CoreError> {
        let found = self.store.delete_key(id)?;
        self.clear_cache();
        Ok(found)
    }

    /// Caminho do arquivo de banco do store, se persistir em arquivo (D36).
    pub fn db_path(&self) -> Option<PathBuf> {
        self.store.db_path().map(|path| path.to_path_buf())
    }

    /// Cópia consistente do banco em `target` via `VACUUM INTO` (D36).
    pub fn export_db(&self, target: &Path) -> Result<(), CoreError> {
        self.store.export_to(target)
    }
}

/// `egk_` + 64 hex (~244 bits de dois UUIDv4). O prefixo de exibição são os
/// 12 primeiros chars — `egk_` + 8 hex.
fn generate_api_key() -> String {
    format!(
        "{API_KEY_PREFIX}{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

fn now_epoch() -> Result<u64, CoreError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|err| CoreError::new("STORE_ERROR", err.to_string()))
}

fn db_err(err: rusqlite::Error) -> CoreError {
    CoreError::new("STORE_ERROR", err.to_string())
}

fn json_err(err: serde_json::Error) -> CoreError {
    CoreError::new("STORE_ERROR", err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite_store::testing::while_another_writes;
    use edger_core::root_principal;
    use std::sync::mpsc::{self, Receiver, SyncSender};

    fn pause_next_lookup_before_cache_publish(
        service: &ApiKeyService,
    ) -> (Receiver<()>, SyncSender<()>) {
        let (lookup_done_tx, lookup_done_rx) = mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = mpsc::sync_channel(0);
        *service.after_store_lookup.lock().unwrap() = Some(Box::new(move || {
            lookup_done_tx.send(()).unwrap();
            resume_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("test resumes the paused lookup");
        }));
        (lookup_done_rx, resume_tx)
    }

    fn permissions_only(permissions: Vec<String>) -> UpdateApiKeyRequest {
        UpdateApiKeyRequest {
            permissions: Some(permissions),
            rate_limit: None,
        }
    }

    fn request(name: &str, permissions: &[&str]) -> CreateApiKeyRequest {
        CreateApiKeyRequest {
            name: name.into(),
            permissions: permissions.iter().map(|p| p.to_string()).collect(),
            namespaces: vec!["*".into()],
            workers: vec!["*".into()],
            hosts: None,
            expires_at: None,
            role: None,
            rate_limit: None,
        }
    }

    #[test]
    fn permission_migration_upgrades_legacy_base_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let permissions_a = vec!["workers:read".to_string()];
        let permissions_b = vec!["workers:install".to_string(), "workers:promote".to_string()];
        let permissions_c = vec!["observability:read".to_string()];
        let permissions_d = vec!["workers:read".to_string(), "workers:read".to_string()];
        {
            let store = SqliteApiKeyStore::open(&path).unwrap();
            for (name, raw_key, permissions) in [
                ("leitor", "legacy-a", &permissions_a),
                ("instalador", "legacy-b", &permissions_b),
                ("revogada", "legacy-c", &permissions_c),
                ("duplicada", "legacy-d", &permissions_d),
            ] {
                store
                    .insert_key(NewApiKey {
                        name,
                        raw_key,
                        role: "operator",
                        permissions,
                        namespaces: &["*".to_string()],
                        workers: &["*".to_string()],
                        hosts: None,
                        expires_at: None,
                        rate_limit: None,
                    })
                    .unwrap();
            }
            // Keys revogadas também migram: revoga uma e confere o efeito.
            let id = store
                .list_keys()
                .unwrap()
                .into_iter()
                .find(|key| key.name == "revogada")
                .unwrap()
                .id;
            assert!(store.revoke_key(id).unwrap());
            // Simula a base legacy: linhas antigas com user_version zerado.
            store
                .conn
                .write()
                .unwrap()
                .execute_batch("PRAGMA user_version = 0")
                .unwrap();
        }

        // Reabrir roda a migração dentro de uma transação.
        let store = SqliteApiKeyStore::open(&path).unwrap();
        let migrated = store.list_keys().unwrap();
        let by_name = |name: &str| migrated.iter().find(|key| key.name == name).unwrap();
        assert_eq!(
            by_name("leitor").permissions,
            vec!["workers:read".to_string(), "files:read".to_string()]
        );
        assert_eq!(
            by_name("instalador").permissions,
            vec![
                "workers:install".to_string(),
                "workers:promote".to_string(),
                "workers:toggle".to_string(),
                "files:write".to_string(),
            ]
        );
        // Sem fonte, nada entra — e files:delete nunca é concedida.
        assert_eq!(by_name("revogada").permissions, permissions_c);
        // Duplicatas legadas são normalizadas na migração.
        assert_eq!(
            by_name("duplicada").permissions,
            vec!["workers:read".to_string(), "files:read".to_string()]
        );

        // Idempotente: a segunda abertura não muda nada.
        drop(store);
        let store = SqliteApiKeyStore::open(&path).unwrap();
        let again = store.list_keys().unwrap();
        assert_eq!(again, migrated);
    }

    #[test]
    fn create_authenticate_roundtrip_with_prefix_and_scopes() {
        let service = ApiKeyService::in_memory().unwrap();
        let mut req = request("studio", &["workers:read", "workers:invoke"]);
        req.workers = vec!["p-abc*".into()];
        let created = service.create(&root_principal(), req).unwrap();

        assert!(created.raw_key.starts_with(API_KEY_PREFIX));
        assert_eq!(created.key.key_prefix.len(), 12);
        assert!(created.raw_key.starts_with(&created.key.key_prefix));

        let principal = service.authenticate(&created.raw_key).unwrap();
        assert_eq!(principal.name, "studio");
        assert!(!principal.is_root);
        assert_eq!(principal.workers, vec!["p-abc*".to_string()]);
        assert!(service.authenticate("egk_nope").is_none());
    }

    #[test]
    fn a_scope_that_no_app_can_match_is_refused_only_when_it_is_new() {
        let service = ApiKeyService::in_memory().unwrap();
        for (namespaces, workers) in [
            (vec!["acme"], vec!["*"]),
            (vec!["*"], vec!["[unclosed{bad"]),
            (vec!["*"], vec!["shop", ""]),
            (vec!["*"], vec![]),
            (vec![], vec!["*"]),
        ] {
            let mut req = request("bad", &["workers:read"]);
            req.namespaces = namespaces.iter().map(|entry| entry.to_string()).collect();
            req.workers = workers.iter().map(|entry| entry.to_string()).collect();
            let error = service.create(&root_principal(), req).unwrap_err();
            assert_eq!(error.code, "VALIDATION_ERROR", "{namespaces:?} {workers:?}");
        }
        assert!(service.list().unwrap().is_empty());

        // One stored by a previous version keeps its other changes.
        let id = service
            .store
            .insert_key(NewApiKey {
                raw_key: "egk_old",
                name: "old",
                role: "operator",
                permissions: &["workers:read".to_string()],
                namespaces: &["*".to_string()],
                workers: &["my shop".to_string()],
                hosts: None,
                expires_at: None,
                rate_limit: None,
            })
            .unwrap();
        let updated = service
            .update(
                &root_principal(),
                id,
                &permissions_only(vec!["files:read".into()]),
            )
            .unwrap();
        assert_eq!(updated.workers, vec!["my shop".to_string()]);
    }

    #[test]
    fn hash_contract_is_stable() {
        // O contrato herdado do edger-ext-auth: mudar o sal/formato invalida
        // TODAS as keys persistidas de uma instância.
        assert_eq!(
            SqliteApiKeyStore::hash_key("abc"),
            "75fe4f6b75102946867aa82c39d36ab6153adde7bc57d2c9866d409e21174307"
        );
    }

    #[test]
    fn revoke_is_terminal_and_delete_requires_it() {
        let service = ApiKeyService::in_memory().unwrap();
        let created = service
            .create(&root_principal(), request("ci", &["workers:read"]))
            .unwrap();
        let id = created.key.id;

        // Key viva não deleta.
        let err = service.delete(id).unwrap_err();
        assert_eq!(err.code, "KEY_NOT_REVOKED");

        assert!(service.revoke(id).unwrap());
        // Revogada não autentica mais (cache foi limpo junto).
        assert!(service.authenticate(&created.raw_key).is_none());
        // Revoke de novo é idempotente e continua achando o id.
        assert!(service.revoke(id).unwrap());
        assert!(service.delete(id).unwrap());
        assert!(!service.revoke(id).unwrap());
        assert!(!service.delete(id).unwrap());
    }

    #[test]
    fn cache_invalidation_prevents_paused_lookup_from_republishing_old_grants() {
        let service = std::sync::Arc::new(ApiKeyService::in_memory().unwrap());
        let created = service
            .create(
                &root_principal(),
                request("mutable", &["workers:read", "workers:invoke"]),
            )
            .unwrap();
        let id = created.key.id;
        let raw_key = created.raw_key;

        // The store read completes with both grants, then the lookup pauses
        // before it can acquire the cache write lock and publish that result.
        let (lookup_done, resume) = pause_next_lookup_before_cache_publish(&service);
        let lookup_service = std::sync::Arc::clone(&service);
        let lookup_key = raw_key.clone();
        let lookup = std::thread::spawn(move || lookup_service.try_authenticate(&lookup_key));
        lookup_done
            .recv_timeout(Duration::from_secs(5))
            .expect("lookup reached the pre-publish pause");

        service
            .update(
                &root_principal(),
                id,
                &permissions_only(vec!["workers:read".into()]),
            )
            .unwrap();
        resume.send(()).unwrap();
        let pre_edit_result = lookup.join().unwrap().unwrap().unwrap();
        assert!(pre_edit_result
            .permissions
            .contains(&"workers:invoke".to_string()));

        // The old result was returned only to its already-running caller; it
        // was not cached. A new authentication reads the reduced grants.
        let after_edit = service.try_authenticate(&raw_key).unwrap().unwrap();
        assert_eq!(after_edit.permissions, vec!["workers:read"]);

        // Repeat the interleaving for revocation and make sure the paused
        // principal cannot survive as a usable cache entry.
        service.clear_cache();
        let (lookup_done, resume) = pause_next_lookup_before_cache_publish(&service);
        let lookup_service = std::sync::Arc::clone(&service);
        let lookup_key = raw_key.clone();
        let lookup = std::thread::spawn(move || lookup_service.try_authenticate(&lookup_key));
        lookup_done
            .recv_timeout(Duration::from_secs(5))
            .expect("lookup reached the pre-publish pause before revoke");

        assert!(service.revoke(id).unwrap());
        assert!(service.delete(id).unwrap());
        resume.send(()).unwrap();
        assert!(lookup.join().unwrap().unwrap().is_some());
        assert!(service.try_authenticate(&raw_key).unwrap().is_none());
    }

    fn rotate(
        service: &ApiKeyService,
        id: u64,
        grace_seconds: u64,
    ) -> Result<AdminApiKeyCreatedResponse, CoreError> {
        service.rotate(
            &root_principal(),
            id,
            &RotateApiKeyRequest { grace_seconds },
        )
    }

    /// Moves the end of the previous secret into the past, as time would.
    fn end_grace(service: &ApiKeyService) {
        service
            .store
            .conn
            .write()
            .unwrap()
            .execute("UPDATE api_keys SET previous_valid_until = 1", [])
            .unwrap();
        service.clear_cache();
    }

    #[test]
    fn a_rotated_key_works_with_both_secrets_until_the_grace_ends() {
        let service = ApiKeyService::in_memory().unwrap();
        let first = service
            .create(&root_principal(), request("ci", &["workers:read"]))
            .unwrap();
        // In the cache from before the rotation, where it had no end.
        assert_eq!(
            service.authenticate(&first.raw_key).unwrap().expires_at,
            None
        );

        let second = rotate(&service, first.key.id, 3600).unwrap();
        assert_ne!(second.raw_key, first.raw_key);
        assert!(second.raw_key.starts_with(&second.key.key_prefix));
        let until = second.key.previous_valid_until.unwrap();
        assert!(until.abs_diff(now_epoch().unwrap() + 3600) <= 5);
        assert_eq!(service.list().unwrap(), vec![second.key.clone()]);

        let old = service.authenticate(&first.raw_key).unwrap();
        let new = service.authenticate(&second.raw_key).unwrap();
        assert_eq!((old.id, new.id), (first.key.id, first.key.id));
        assert_eq!(old.permissions, new.permissions);
        // The end goes with the principal, so the cache applies it too.
        assert_eq!((old.expires_at, new.expires_at), (Some(until), None));

        end_grace(&service);
        assert!(service.authenticate(&first.raw_key).is_none());
        assert!(service.authenticate(&second.raw_key).is_some());
    }

    #[test]
    fn only_the_last_two_secrets_of_a_key_ever_work() {
        let service = ApiKeyService::in_memory().unwrap();
        let first = service
            .create(&root_principal(), request("ci", &["workers:read"]))
            .unwrap();
        let id = first.key.id;
        let second = rotate(&service, id, 3600).unwrap();
        let third = rotate(&service, id, 3600).unwrap();
        assert!(service.authenticate(&first.raw_key).is_none());
        assert!(service.authenticate(&second.raw_key).is_some());
        assert!(service.authenticate(&third.raw_key).is_some());

        // Without a grace the other two stop at once.
        let fourth = rotate(&service, id, 0).unwrap();
        assert_eq!(fourth.key.previous_valid_until, None);
        assert!(service.authenticate(&second.raw_key).is_none());
        assert!(service.authenticate(&third.raw_key).is_none());
        assert!(service.authenticate(&fourth.raw_key).is_some());

        // A revocation ends the previous one as well, in its grace.
        let fifth = rotate(&service, id, 3600).unwrap();
        assert!(service.revoke(id).unwrap());
        assert!(service.authenticate(&fourth.raw_key).is_none());
        assert!(service.authenticate(&fifth.raw_key).is_none());
    }

    #[test]
    fn a_rotation_never_makes_a_key_live_longer() {
        let service = ApiKeyService::in_memory().unwrap();
        let mut req = request("curta", &["workers:read"]);
        let end = now_epoch().unwrap() + 1000;
        req.expires_at = Some(end);
        let first = service.create(&root_principal(), req).unwrap();
        let id = first.key.id;
        let second = rotate(&service, id, MAX_ROTATION_GRACE_SECS).unwrap();
        for raw_key in [&first.raw_key, &second.raw_key] {
            let principal = service.authenticate(raw_key).unwrap();
            assert_eq!(principal.expires_at, Some(end));
        }

        assert_eq!(
            rotate(&service, id, MAX_ROTATION_GRACE_SECS + 1)
                .unwrap_err()
                .code,
            "VALIDATION_ERROR"
        );
        assert_eq!(rotate(&service, 999, 0).unwrap_err().code, "NOT_FOUND");
        service
            .store
            .conn
            .write()
            .unwrap()
            .execute("UPDATE api_keys SET expires_at = 1", [])
            .unwrap();
        assert_eq!(rotate(&service, id, 0).unwrap_err().code, "KEY_EXPIRED");
        assert!(service.revoke(id).unwrap());
        assert_eq!(rotate(&service, id, 0).unwrap_err().code, "KEY_REVOKED");
    }

    /// Who rotates holds the new secret, so it needs all that the key may do.
    #[test]
    fn only_who_could_create_the_key_rotates_it() {
        let service = ApiKeyService::in_memory().unwrap();
        let strong = service
            .create(
                &root_principal(),
                request("strong", &["workers:read", "workers:install"]),
            )
            .unwrap();
        let manager = service
            .create(
                &root_principal(),
                request("manager", &["keys:manage", "workers:read"]),
            )
            .unwrap();
        let manager_principal = service.authenticate(&manager.raw_key).unwrap();
        let request = RotateApiKeyRequest::default();
        assert_eq!(
            service
                .rotate(&manager_principal, strong.key.id, &request)
                .unwrap_err()
                .code,
            "KEY_GRANT_DENIED"
        );
        assert!(service.authenticate(&strong.raw_key).is_some());
        // Its own key it does.
        assert!(service
            .rotate(&manager_principal, manager.key.id, &request)
            .is_ok());
    }

    #[test]
    fn expired_key_does_not_authenticate() {
        let service = ApiKeyService::in_memory().unwrap();
        let mut req = request("curta", &["workers:read"]);
        req.expires_at = Some(now_epoch().unwrap() + 1000);
        let created = service.create(&root_principal(), req).unwrap();
        // Expira "por fora" para não depender de relógio no teste.
        service
            .store
            .conn
            .write()
            .unwrap()
            .execute("UPDATE api_keys SET expires_at = 1", [])
            .unwrap();
        service.clear_cache();
        assert!(service.authenticate(&created.raw_key).is_none());
    }

    /// (EDG-35) A key warmed into the cache before it expires is rejected
    /// (and its entry removed) once its absolute expiration passes inside
    /// the 60 s cache TTL — the cache path used to serve the entry up to
    /// the TTL without re-validating the cached `expires_at` deadline.
    /// The deadline is the snapshot taken when the entry was cached (the
    /// store row is immutable for `expires_at`), so the test uses a
    /// genuinely short-lived key and the real clock.
    #[test]
    fn cached_key_is_rejected_and_removed_after_it_expires() {
        let service = ApiKeyService::in_memory().unwrap();
        // 5 s lifetime, enough for the first use on a busy machine: the deadline passes INSIDE the 60 s cache TTL, so
        // the warmed entry must be rejected by the re-check.
        let mut req = request("curta-cache", &["workers:read"]);
        req.expires_at = Some(now_epoch().unwrap() + 5);
        let created = service.create(&root_principal(), req).unwrap();

        // Warming: the first authentication (while the key is valid)
        // caches the principal.
        let principal = service.authenticate(&created.raw_key).unwrap();
        assert!(principal.expires_at.is_some());

        // The deadline passes (epoch-second granularity: wait past the
        // next second boundary, with margin); the entry is still inside
        // the 60 s cache TTL.
        std::thread::sleep(std::time::Duration::from_millis(6_000));

        // The warmed entry must be rejected — not served — and the entry
        // removed so the next lookup does not serve it either.
        assert!(
            service
                .try_authenticate(&created.raw_key)
                .unwrap()
                .is_none(),
            "a warmed entry must not outlive the key's expiration"
        );
        assert!(service
            .try_authenticate(&created.raw_key)
            .unwrap()
            .is_none());
    }

    #[test]
    fn create_enforces_anti_escalation_via_grant() {
        let service = ApiKeyService::in_memory().unwrap();
        let creator = service
            .create(
                &root_principal(),
                request("gerente", &["keys:manage", "workers:read"]),
            )
            .unwrap();
        let manager = service.authenticate(&creator.raw_key).unwrap();

        let err = service
            .create(&manager, request("escalada", &["workers:install"]))
            .unwrap_err();
        assert_eq!(err.code, "KEY_GRANT_DENIED");

        let ok = service
            .create(&manager, request("leitura", &["workers:read"]))
            .unwrap();
        assert!(ok.raw_key.starts_with(API_KEY_PREFIX));
    }

    #[test]
    fn expires_at_in_the_past_is_rejected() {
        let service = ApiKeyService::in_memory().unwrap();
        let mut req = request("velha", &["workers:read"]);
        req.expires_at = Some(1);
        let err = service.create(&root_principal(), req).unwrap_err();
        assert_eq!(err.code, "VALIDATION_ERROR");
    }

    /// The table and the statements of the binary before `hosts` (EDG-103),
    /// frozen here: they are the contract with a file written by it, and with
    /// a rollback to it.
    const PREVIOUS_TABLE: &str = r#"
        CREATE TABLE api_keys (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            key_hash TEXT NOT NULL UNIQUE,
            key_prefix TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'operator',
            permissions TEXT NOT NULL,
            namespaces TEXT NOT NULL,
            workers TEXT NOT NULL DEFAULT '["*"]',
            expires_at INTEGER,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            last_used_at INTEGER,
            revoked_at INTEGER
        );
        PRAGMA user_version = 1;
    "#;
    const PREVIOUS_INSERT: &str = "INSERT INTO api_keys (name, key_hash, key_prefix, role, permissions, namespaces, workers, expires_at)
             VALUES (?1, ?2, 'egk_', 'operator', '[\"workers:install\"]', '[\"*\"]', '[\"loja\"]', NULL)";
    const PREVIOUS_LOOKUP: &str = "SELECT id, name, key_prefix, role, permissions, namespaces, workers, \
             expires_at, created_at, last_used_at, revoked_at FROM api_keys WHERE key_hash = ?1 AND revoked_at IS NULL";

    #[test]
    fn a_store_from_before_the_hosts_column_keeps_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(PREVIOUS_TABLE).unwrap();
        old.execute(
            PREVIOUS_INSERT,
            params!["antiga", SqliteApiKeyStore::hash_key("egk_antiga")],
        )
        .unwrap();
        drop(old);

        // Opening twice adds the column once.
        for _ in 0..2 {
            let service = ApiKeyService::open(&path).unwrap();
            let principal = service.authenticate("egk_antiga").unwrap();
            assert_eq!(principal.workers, vec!["loja"]);
            assert_eq!(principal.hosts, None);
            assert_eq!(service.list().unwrap()[0].hosts, None);
        }
    }

    /// Two processes may open the file of the previous version at once.
    #[test]
    fn concurrent_openers_add_the_hosts_column_once() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("keys.db");
            let old = Connection::open(&path).unwrap();
            old.execute_batch(PREVIOUS_TABLE).unwrap();
            drop(old);
            let gate = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        gate.wait();
                        ApiKeyService::open(&path).unwrap();
                    });
                }
            });
        }
    }

    #[test]
    fn the_previous_binary_still_reads_and_writes_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let service = ApiKeyService::open(&path).unwrap();
        let mut req = request("nova", &["workers:install"]);
        req.hosts = Some(vec!["*.loja.test".into()]);
        let created = service.create(&root_principal(), req).unwrap();
        drop(service);

        let old = Connection::open(&path).unwrap();
        let name: String = old
            .query_row(
                PREVIOUS_LOOKUP,
                params![SqliteApiKeyStore::hash_key(&created.raw_key)],
                |row| row.get(1),
            )
            .unwrap();
        assert_eq!(name, "nova");
        old.execute(
            PREVIOUS_INSERT,
            params!["antiga", SqliteApiKeyStore::hash_key("egk_antiga")],
        )
        .unwrap();
        drop(old);

        // Back to this version: the list is kept, and the key the previous
        // binary created has none.
        let service = ApiKeyService::open(&path).unwrap();
        let hosts = |raw: &str| service.authenticate(raw).unwrap().hosts;
        assert_eq!(hosts(&created.raw_key), Some(vec!["*.loja.test".into()]));
        assert_eq!(hosts("egk_antiga"), None);
    }

    /// The second answer comes from the cache and carries the same list.
    #[test]
    fn a_cached_principal_keeps_the_absent_the_empty_and_the_filled_list() {
        let service = ApiKeyService::in_memory().unwrap();
        for hosts in [None, Some(vec![]), Some(vec!["loja.test".to_string()])] {
            let mut req = request("cache", &["workers:install"]);
            req.hosts = hosts.clone();
            let created = service.create(&root_principal(), req).unwrap();
            assert_eq!(created.key.hosts, hosts);
            for _ in 0..2 {
                let principal = service.authenticate(&created.raw_key).unwrap();
                assert_eq!(principal.hosts, hosts);
            }
        }
    }

    /// A list that does not parse never becomes the absence of one.
    #[test]
    fn a_damaged_list_does_not_authenticate() {
        let service = ApiKeyService::in_memory().unwrap();
        let created = service
            .create(&root_principal(), request("k", &["workers:install"]))
            .unwrap();
        let conn = service.store.conn.write().unwrap();
        conn.execute("UPDATE api_keys SET hosts = '[\"loja'", [])
            .unwrap();
        drop(conn);
        assert_eq!(
            service.try_authenticate(&created.raw_key).unwrap_err().code,
            "STORE_ERROR"
        );
    }

    fn insert(store: &SqliteApiKeyStore, name: &str) -> Result<u64, CoreError> {
        store.insert_key(NewApiKey {
            name,
            raw_key: name,
            role: "operator",
            permissions: &["workers:read".to_string()],
            namespaces: &["*".to_string()],
            workers: &["*".to_string()],
            hosts: None,
            expires_at: None,
            rate_limit: None,
        })
    }

    #[test]
    fn each_change_of_a_key_waits_for_the_other_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let store = SqliteApiKeyStore::open(&path).unwrap();
        let id = while_another_writes(&path, || insert(&store, "one")).unwrap();
        let permissions = ["workers:read".to_string()];
        let change = ApiKeyChange {
            permissions: Some(&permissions),
            rate_limit: None,
        };
        while_another_writes(&path, || store.update_key(id, change)).unwrap();
        while_another_writes(&path, || store.touch_last_used(id)).unwrap();
        assert!(while_another_writes(&path, || store.revoke_key(id)).unwrap());
    }

    #[test]
    fn a_removal_of_a_key_waits_for_the_other_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let store = SqliteApiKeyStore::open(&path).unwrap();
        let id = insert(&store, "one").unwrap();
        assert_eq!(store.delete_key(id).unwrap_err().code, "KEY_NOT_REVOKED");
        store.revoke_key(id).unwrap();
        assert!(while_another_writes(&path, || store.delete_key(id)).unwrap());
        assert!(!store.delete_key(id).unwrap());
    }

    #[test]
    fn the_permission_migration_waits_for_the_other_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let store = SqliteApiKeyStore::open(&path).unwrap();
        insert(&store, "one").unwrap();
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA user_version = 0").unwrap();
        while_another_writes(&path, || SqliteApiKeyStore::migrate_permissions(&mut conn)).unwrap();
        let key = &store.list_keys().unwrap()[0];
        assert_eq!(key.permissions, ["workers:read", "files:read"]);
    }

    /// The date of the last use is written apart: a key works while another
    /// instance writes, and stops working with the answer of its revocation.
    #[tokio::test]
    async fn a_key_works_while_another_instance_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.db");
        let service = Arc::new(ApiKeyService::open(&path).unwrap());
        let created = service
            .create(&root_principal(), request("k", &["workers:read"]))
            .unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        for _ in 0..3 {
            let asked = Instant::now();
            let found = service.try_authenticate_async(&created.raw_key).await;
            assert!(found.unwrap().is_some());
            assert!(asked.elapsed() < Duration::from_secs(1));
            service.clear_cache();
        }
        other.execute_batch("COMMIT").unwrap();
        let id = created.key.id;
        assert!(service.writing(move |keys| keys.revoke(id)).await.unwrap());
        let found = service.try_authenticate_async(&created.raw_key).await;
        assert!(found.unwrap().is_none());
    }
}
