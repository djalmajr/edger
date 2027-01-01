//! Admin API vocabulary. Pure response/request shapes only.

use crate::manifest::WorkerVisibility;
use crate::{ApiKeyPrincipal, ExecutionKind, KeyRateLimit};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminErrorResponse {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminCatalogItem {
    pub id: String,
    pub kind: String,
    pub owner: String,
    pub owner_kind: String,
    pub route: String,
    pub source: String,
    pub status: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminCatalogResponse {
    pub items: Vec<AdminCatalogItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminMutationResponse {
    pub code: String,
    pub message: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminSessionResponse {
    /// (EDG-118) Origin of the apps without a host of their own, with no final
    /// slash. `None` when they answer at the address of the console.
    #[serde(default)]
    pub apps_url: Option<String>,
    pub principal: ApiKeyPrincipal,
    pub must_change_password: bool,
    /// (EDG-43) The console of the apps is kept on the volume.
    #[serde(default)]
    pub saved_output_enabled: bool,
    pub tenant_routing_enabled: bool,
    pub weighted_routing_enabled: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOrigin {
    CoreBundled,
    CoreOverlay,
    User,
}

/// Where a visit reaches one version of an app (EDG-204): `{"path": "/shop"}` or
/// `{"host": "shop.example.com"}`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AppAddress {
    /// The name route, at the address of the apps (`appsUrl`) or of the console.
    Path(String),
    /// The own host of the app, at `/`.
    Host(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorkerInfo {
    pub kind: ExecutionKind,
    pub name: String,
    pub namespace: Option<String>,
    pub origin: WorkerOrigin,
    pub plugin_base: Option<String>,
    pub source: String,
    pub status: String,
    pub version: String,
    pub visibility: WorkerVisibility,
    /// Revisão CAS do diretório instalado; None para instalações pré-rastreio.
    pub revision: Option<String>,
    /// Versão pública instalada apenas para acesso versionado até promote.
    pub staged: bool,
    /// Ponteiro de promoção EXPLÍCITO do worker (mesmo valor em todas as
    /// versões do name; None = sem promote, o roteador cai na maior semver
    /// pública). É o que permite ao control plane de quem consome (Studio)
    /// detectar drift de default sem depender da resposta de uma mutação.
    pub default_version: Option<String>,
    /// `None` when no visit reaches this version: it is internal, or it answers
    /// only at the hosts of the app and another version is there. Like
    /// `default_version`, only the list of workers has it.
    #[serde(default)]
    pub address: Option<AppAddress>,
    /// (EDG-221) `None` for a site that EdgeR answers by itself: no process, and
    /// so no limit.
    #[serde(default)]
    pub limits: Option<AdminWorkerLimits>,
    /// (EDG-222) How many of the newest versions of the app stay when another one
    /// starts to answer; zero keeps them all. `None` for a core app.
    #[serde(default)]
    pub keep_versions: Option<u32>,
    pub health_check: Option<AdminWorkerHealthCheckInfo>,
}

/// What a version may use, with the default where the manifest says nothing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorkerLimits {
    /// Of each process. `None` for WASM, whose limit is not of the app.
    pub memory_mb: Option<u32>,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorkerHealthCheckInfo {
    pub path: String,
    pub method: String,
    pub mode: String,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorkersResponse {
    pub workers: Vec<AdminWorkerInfo>,
}

/// Uma API key como o admin a enxerga: preview, nunca o segredo.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminApiKeyInfo {
    pub id: u64,
    pub name: String,
    pub key_prefix: String,
    pub role: String,
    pub permissions: Vec<String>,
    pub namespaces: Vec<String>,
    pub workers: Vec<String>,
    /// `null` = key sem lista de hosts, diferente de lista vazia.
    #[serde(default)]
    pub hosts: Option<Vec<String>>,
    /// Epoch em segundos, como o resto do vocabulário do store.
    pub created_at: u64,
    pub last_used_at: Option<u64>,
    pub expires_at: Option<u64>,
    pub revoked_at: Option<u64>,
    /// (EDG-65) Until when the secret from before the last rotation still
    /// works. Present after that moment too: it says when it ended.
    #[serde(default)]
    pub previous_valid_until: Option<u64>,
    /// (EDG-63) `null` is a key without a limit.
    #[serde(default)]
    pub rate_limit: Option<KeyRateLimit>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminApiKeysResponse {
    pub keys: Vec<AdminApiKeyInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyRequest {
    pub name: String,
    pub permissions: Vec<String>,
    #[serde(default = "star_scope")]
    pub namespaces: Vec<String>,
    #[serde(default = "star_scope")]
    pub workers: Vec<String>,
    /// Hosts que a key pode dar a um app que ainda não é dono deles: exato,
    /// `*.exemplo.com` ou `*`. Ausente ou `null` segue o escopo de `workers`;
    /// vazia não permite nenhum host novo.
    #[serde(default)]
    pub hosts: Option<Vec<String>>,
    pub expires_at: Option<u64>,
    /// `operator` por default. A autorização vem das permissions; `role` é
    /// guardado e mostrado, mas não autoriza nenhuma rota de chave.
    pub role: Option<String>,
    /// (EDG-63) Ausente ou `null`: sem limite de uso.
    #[serde(default)]
    pub rate_limit: Option<KeyRateLimit>,
}

/// What an existing key can change. A field that is left out stays as it is.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateApiKeyRequest {
    pub permissions: Option<Vec<String>>,
    /// `null` takes the limit away, which is not the same as no field.
    #[serde(default, deserialize_with = "present")]
    pub rate_limit: Option<Option<KeyRateLimit>>,
}

fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<KeyRateLimit>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

/// (EDG-65) How long the previous secret of a rotated key works when the
/// request does not say: one day.
pub const DEFAULT_ROTATION_GRACE_SECS: u64 = 86_400;
/// The longest grace: seven days.
pub const MAX_ROTATION_GRACE_SECS: u64 = 7 * 86_400;

/// Body of the rotation of a key. An empty body is the default grace.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RotateApiKeyRequest {
    /// `0` ends the previous secret at once.
    #[serde(default = "default_rotation_grace")]
    pub grace_seconds: u64,
}

impl Default for RotateApiKeyRequest {
    fn default() -> Self {
        Self {
            grace_seconds: DEFAULT_ROTATION_GRACE_SECS,
        }
    }
}

fn default_rotation_grace() -> u64 {
    DEFAULT_ROTATION_GRACE_SECS
}

fn star_scope() -> Vec<String> {
    vec!["*".into()]
}

/// Resposta do create e da troca do segredo: a ÚNICA vez que `raw_key` existe fora do hash.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminApiKeyCreatedResponse {
    pub key: AdminApiKeyInfo,
    pub raw_key: String,
}
