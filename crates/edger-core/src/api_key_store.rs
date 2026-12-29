//! Contrato PURO do store de API keys — a implementação (SQLite) mora no
//! orchestrator. Ressuscitado do `edger-ext-auth` removido no Epic 17.A: a
//! objeção da época era persistência em K8s, e hoje o PVC de user workers
//! existe por padrão no chart.

use crate::admin::AdminApiKeyInfo;
use crate::{ApiKeyPrincipal, CoreError, KeyRateLimit};

/// Parâmetros de inserção — o hash é responsabilidade da implementação; o
/// trait fala em `raw_key` para o contrato de hash morar num lugar só.
pub struct NewApiKey<'a> {
    pub raw_key: &'a str,
    pub name: &'a str,
    pub role: &'a str,
    pub permissions: &'a [String],
    pub namespaces: &'a [String],
    pub workers: &'a [String],
    /// `None` is stored as no list, which is not an empty one.
    pub hosts: Option<&'a [String]>,
    pub expires_at: Option<u64>,
    pub rate_limit: Option<KeyRateLimit>,
}

/// What an edit changes; `None` leaves it as it is.
#[derive(Clone, Copy, Default)]
pub struct ApiKeyChange<'a> {
    pub permissions: Option<&'a [String]>,
    pub rate_limit: Option<Option<KeyRateLimit>>,
}

pub trait ApiKeyStore: Send + Sync {
    /// Principal vivo para a key crua — `None` cobre inexistente, revogada e
    /// expirada (o chamador não distingue de propósito: 401 é 401).
    fn lookup_by_key(&self, raw_key: &str) -> Result<Option<ApiKeyPrincipal>, CoreError>;
    fn list_keys(&self) -> Result<Vec<AdminApiKeyInfo>, CoreError>;
    fn get_key(&self, id: u64) -> Result<Option<AdminApiKeyInfo>, CoreError>;
    /// Retorna KEY_REVOKED para keys terminais.
    fn update_key(&self, id: u64, change: ApiKeyChange<'_>) -> Result<AdminApiKeyInfo, CoreError>;
    /// (EDG-65) Replaces the secret. The previous one works until
    /// `previous_valid_until`, and the one before it stops at once. `Err` with
    /// KEY_REVOKED or KEY_EXPIRED for a key that no longer works.
    fn rotate_key(
        &self,
        id: u64,
        raw_key: &str,
        previous_valid_until: Option<u64>,
    ) -> Result<AdminApiKeyInfo, CoreError>;
    fn insert_key(&self, new_key: NewApiKey<'_>) -> Result<u64, CoreError>;
    /// Revogação TERMINAL (sem reativação). `false` = id inexistente.
    fn revoke_key(&self, id: u64) -> Result<bool, CoreError>;
    /// Remoção definitiva; exige revogação prévia (`KEY_NOT_REVOKED`).
    fn delete_key(&self, id: u64) -> Result<bool, CoreError>;
    fn touch_last_used(&self, id: u64) -> Result<(), CoreError>;
}
