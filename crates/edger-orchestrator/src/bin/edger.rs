//! edger main binary — HTTP listener with health/readiness + pipeline (story 05.01–06.02).
//!
//! Arguments: `admin`, `--version` and `--help`; without one it is the server, and
//! any other is refused (`cli_args.rs`).
//!
//! Environment:
//! - `PORT` — listen port (default `3000`)
//! - `RUNTIME_WORKER_DIRS` — `:` separated user-worker roots (default `workers/examples`)
//! - `EDGER_CORE_WORKER_DIR` — immutable bundled core workers (default `workers/core`)
//! - `EDGER_CORE_WORKER_OVERLAY_DIR` — administrator-installed core overlays
//!   (default `.edger/core-worker-overlays`)
//! - `ROOT_API_KEY` — control-plane root key (optional)
//! - `EDGER_ROOT_KEY_FILE` — file-backed control-plane root key (takes precedence over `ROOT_API_KEY`)
//! - `EDGER_API_KEYS_DB` — SQLite das api-keys persistentes (default `.edger/api-keys.db`; só inicializa com auth configurada; o console por senha usa o MESMO arquivo)
//! - `EDGER_ROOT_PASSWORD_FILE` — arquivo com a senha inicial do root da console (semeia o root SOMENTE quando o usuário `root` não existe — operadores pré-existentes não bloqueiam a semente; arquivo configurado e inválido/vazio/fora da política de força falha o boot; nunca usa o root token como senha nem cria senha default)
//! - `EDGER_ROOT_USERNAME` — nome da conta do console que é a root (default `root`); um nome diferente tem de existir e estar ativo antes do início, e a semente de senha é ignorada para ele
//! - `EDGER_OIDC_ISSUER` — opt-in control-plane OIDC issuer; unset disables OIDC
//! - `EDGER_OIDC_AUDIENCE` — required audience when `EDGER_OIDC_ISSUER` is set
//! - `EDGER_OIDC_NAMESPACES_CLAIM` — optional dotted namespace claim path (default `namespaces`)
//! - `EDGER_OIDC_ROLES_CLAIM` — optional dotted role claim path, e.g. `realm_access.roles` or `groups`
//! - `EDGER_OIDC_ADMIN_ROLE` — optional role that marks an OIDC principal as root
//! - `EDGER_OIDC_REQUIRED_ROLE` — optional role required inside `EDGER_OIDC_ROLES_CLAIM`
//! - `EDGER_CRON_ENABLED` — enable manifest `cron[]` jobs (default true)
//! - `EDGER_TENANT_ROUTING_ENABLED` — opt in to tenant allowlists (default false)
//! - `EDGER_WEIGHTED_ROUTING_ENABLED` — opt in to weighted version selection (default false)
//! - `EDGER_TENANCIT_IDENTIFY_URL` — exact Tenancit Consumer API `/v1/identify` URL
//! - `EDGER_TENANCIT_TOKEN_FILE` — file containing the `tenant:identify` API client token
//! - `EDGER_COMPRESSION` — `on` (default) | `off`: data-plane compression
//!   layer (brotli + gzip); `off` mounts no layer (no 406, no Vary from it)
//! - `EDGER_COMPRESSION_MIN_BYTES` — minimum compressible body size (default 1024)
//! - `EDGER_COMPRESSION_LEVEL` — `default` (default) | `fastest` | `best` | integer
//!   (`best` is brotli quality 11 — expensive for dynamic/streaming bodies)
//! - `EDGER_AUTO_DISABLE_OLD_VERSIONS` — `on` (default) | `off`: when the
//!   default version of an app changes, keep enabled only the new default and
//!   the previous one (EDG-98)
//! - `EDGER_KEEP_VERSIONS` — how many of the newest versions of an app stay on
//!   the disk when another one starts to answer (default 5, 0 for all; EDG-222)
//! - `EDGER_RESERVED_HOSTS` — comma-separated hosts no app may declare in
//!   `hosts` (default empty), such as the console host; an invalid item
//!   aborts the boot (EDG-103)
//! - `EDGER_APPS_URL` — one origin, such as `https://apps.example.com`, where
//!   the apps without `hosts` answer instead of the console address (default
//!   empty); needs `EDGER_RESERVED_HOSTS`, and an invalid value aborts the
//!   boot (EDG-118)
//! - `EDGER_BUNDLE_TIMEOUT_MS` — time limit of one worker bundle, all of its
//!   subprocesses included (default `120000`; zero is invalid) (EDG-108)
//! - `EDGER_BUNDLE_MEMORY_MB` — memory limit of the bundler process group
//!   (default `2048`, or half of the container memory limit when that is
//!   less; zero is invalid; Linux only) (EDG-108)
//! - `EDGER_JS_RUNTIME` — engine of the JS apps of the whole installation:
//!   `deno` (default; `process`, the value of the image, is the same),
//!   `bridge` (emergency fallback, one Deno process per request) or
//!   `workerd` (experimental: apps built for Cloudflare Workers) (EDG-152)
//! - `EDGER_WORKERD_BIN` — the workerd binary, used only with
//!   `EDGER_JS_RUNTIME=workerd` (default: `workerd` on `PATH`); one that does
//!   not run aborts the boot (EDG-152)
//! - `EDGER_SPARE` — `on` keeps a second process loaded, which takes the place
//!   of the first one when it ends or hangs (default `off`; Linux only)
//!   (EDG-164)
//! - `EDGER_APP_SECRETS_DB` — SQLite do cofre de segredos de app (EDG-38;
//!   default `<primeiro diretório de workers>/.edger/app-secrets.db`) — o
//!   valor dos segredos fica cifrado (ChaCha20-Poly1305) com a chave mestra
//!   abaixo e é injetado só no env do processo do worker que declara o nome
//!   (ou, nos workers WASM — EDG-52 — só no WASI env do Store fresco de
//!   cada request daquele worker)
//! - `EDGER_SECRETS_KEY_FILE` — chave mestra do cofre de segredos (EDG-38):
//!   32 bytes em base64 ou crus. Sem ela o cofre fica INDISPONÍVEL: as rotas
//!   de segredos respondem 503 `SECRETS_UNAVAILABLE`, nada é injetado e um
//!   `warn` sai no boot
//! - `EDGER_SECRETS_KV_URL` — an external vault with the KV v2 engine (OpenBao,
//!   HashiCorp Vault), where the value of a secret may be (EDG-69; default:
//!   none). The other `EDGER_SECRETS_KV_*` are in
//!   `planning/edger/docs/external-secrets.md`; an invalid or incomplete
//!   configuration aborts the boot
//! - `EDGER_STREAM_MAX_DURATION_MS` — total response-stream duration limit in
//!   milliseconds (default `300000`; `0` disables; manifest `streamTimeout`
//!   overrides this value)
//! - `EDGER_WEBSOCKET_MAX_CONNECTIONS` — open WebSockets of the apps on workerd
//!   (default `1024`; `0` accepts none), and
//!   `EDGER_WEBSOCKET_MAX_CONNECTIONS_PER_APP` — of one app (default `256`)
//!   (EDG-216)
//!
//! Unless noted, invalid values log a warning and fall back to the default.

use anyhow::Context;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[path = "edger/managed_database_boot.rs"]
mod managed_database_boot;

use edger_core::ExecutionKind;
use edger_isolation::cgroup::ContainerMemory;
use edger_isolation::deno::{stop_bundling, BundleLimits};
use edger_isolation::workerd::{
    check_workerd_binary, workerd_slot_survives, WorkerdData, WorkerdNetwork, WorkerdRuntime,
    WorkerdStreams,
};
use edger_isolation::{
    ConsoleLogContext, ConsoleLogSender, ConsoleStream, DenoIsolate, DenoProcessIsolate,
    MemoryGuard, StreamDetachBudget,
};
use edger_orchestrator::boot_wait::BootWait;
use edger_orchestrator::cli_args::{self, Asked};
use edger_orchestrator::compression::{CompressionConfig, MIN_COMPRESSIBLE_BYTES};
use edger_orchestrator::deploy::{
    boot_release_ended, finish_boot, prewarm_at_standby_boot, release_and_prewarm_at_boot,
    stop_boot,
};
use edger_orchestrator::handover::{BootRole, Handover, LoadedState};
use edger_orchestrator::instance::{InstanceLink, ToGuardian};
use edger_orchestrator::log_writer;
use edger_orchestrator::observability::{
    OperationalEventInput, OperationalEventLevel, OperationalEventSource, OperationalStore,
};
use edger_orchestrator::old_versions;
use edger_orchestrator::spare::{self, SpareSetting};
use edger_orchestrator::tenant_identity::TenantIdentityClient;
use edger_orchestrator::workerd_data::{
    copies_kept_from_env, copy_every_from_env, give_data_back, DataFolders, DefaultVersionOwner,
    Keeper,
};
use edger_orchestrator::{
    absolute_program, assemble_wasm_isolate, bind_ip_from_env, build_pipeline,
    init_tracing_from_env, load_manifests_at_boot_with_engine, parse_runtime_worker_dirs,
    port_from_env, serve, server::serve_on, ControlAuth, CronSchedulerConfig, JsEngine,
    OrchestratorState, ReservedHosts, ServerConfig, ServerState,
};
use edger_worker::{
    IsolateFactory, LifecycleEventSender, PoolConfig, WorkerLifecycleEvent,
    WorkerLifecycleEventKind, WorkerPool,
};

/// Builds the backend of each app. The JS/TS one is the engine of the
/// installation ([`JsEngine`]).
struct RuntimeIsolateFactory {
    console_sender: Option<ConsoleLogSender>,
    js_engine: JsEngine,
    /// (EDG-152) ONE for the whole `edger` process: the slots of a version share
    /// its process. `None` with another engine.
    workerd: Option<Arc<WorkerdRuntime>>,
    stream_detach_max_bytes: u64,
    stream_detach_budget: Arc<StreamDetachBudget>,
    /// EDG-9 abandon-drain limits (per isolate process, mirrored by the
    /// pool's completion wait): `0` in either one disables the drain.
    abandon_drain_max_bytes: u64,
    abandon_drain_max_ms: u64,
    stream_max_duration_ms: u64,
    /// (EDG-38) Cofre de segredos de app: quando presente, o backend de
    /// processo injeta no spawn cada nome de `config.secrets` resolvido
    /// daqui — `None` = cofre indisponível (nada é injetado; um warn por
    /// worker e nome).
    app_secret_resolver: Option<Arc<dyn edger_core::AppSecretResolver>>,
    /// (EDG-38/EDG-52) Egress guard: ONE service for the whole `edger`
    /// process (the per-version concurrency limit and the metrics are
    /// shared by all the processes of a version). The process backend
    /// hands it one listener per worker process of a version with
    /// `egress.enabled` (the typed `Arc` coerces to the sink); the WASM
    /// backend binds the SAME instance as the guest HTTP transport of
    /// the `edger_http_v1.fetch` import (EDG-52 07c).
    egress_guard: Arc<edger_orchestrator::EgressGuard>,
    managed: Option<edger_orchestrator::sqld_managed_config::SqldManagedEnabled>,
    /// (EDG-111) ONE for the whole `edger` process: it chooses among all the
    /// Deno processes when the container is running out of memory.
    memory_guard: Arc<MemoryGuard>,
}

/// `EDGER_STREAM_DETACH_MAX_BYTES` default: 8 MiB per-response buffered tail.
const DEFAULT_STREAM_DETACH_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// `EDGER_STREAM_DETACH_TOTAL_BYTES` default: 64 MiB process-wide budget.
const DEFAULT_STREAM_DETACH_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// `EDGER_STREAM_MAX_DURATION_MS` default: five minutes per streamed response.
const DEFAULT_STREAM_MAX_DURATION_MS: u64 = 300_000;

/// `EDGER_HTTP_DRAIN_MS` default: ten seconds for the HTTP server to finish
/// its in-flight connections after the shutdown signal.
const DEFAULT_HTTP_DRAIN_MS: u64 = 10_000;

/// The HTTP drain limit from the raw `EDGER_HTTP_DRAIN_MS` value (EDG-55):
/// unset is the default, `0` disables the limit (`None`: wait as long as it
/// takes), a number is milliseconds. The flag is true when the value was
/// invalid (non-numeric, negative, empty) and the default was used instead.
fn http_drain_limit(raw: Option<&str>) -> (Option<std::time::Duration>, bool) {
    let (millis, invalid) = match raw {
        None => (DEFAULT_HTTP_DRAIN_MS, false),
        Some(value) => match value.trim().parse::<u64>() {
            Ok(parsed) => (parsed, false),
            Err(_) => (DEFAULT_HTTP_DRAIN_MS, true),
        },
    };
    let limit = (millis > 0).then(|| std::time::Duration::from_millis(millis));
    (limit, invalid)
}

/// Read `EDGER_HTTP_DRAIN_MS`; an invalid value logs a `warn` and uses the
/// default, like `EDGER_STREAM_MAX_DURATION_MS`.
fn http_drain_limit_from_env() -> Option<std::time::Duration> {
    let raw = std::env::var("EDGER_HTTP_DRAIN_MS").ok();
    let (limit, invalid) = http_drain_limit(raw.as_deref());
    if invalid {
        tracing::warn!(
            var = "EDGER_HTTP_DRAIN_MS",
            default = DEFAULT_HTTP_DRAIN_MS,
            "invalid EDGER_HTTP_DRAIN_MS; using the default"
        );
    }
    limit
}

/// Parse a detach-bytes env var: invalid values (including empty or negative
/// text) fall back to the default with a warning; `0` is a valid disable.
fn stream_detach_env(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => match value.trim().parse::<u64>() {
            Ok(parsed) => parsed,
            Err(_) => {
                tracing::warn!(var = name, default, "invalid {name}; using the default");
                default
            }
        },
        Err(_) => default,
    }
}

impl RuntimeIsolateFactory {
    fn from_env(
        js_engine: JsEngine,
        console_sender: Option<ConsoleLogSender>,
        app_secrets: Option<Arc<edger_orchestrator::app_secrets::AppSecretVault>>,
        egress_guard: Arc<edger_orchestrator::EgressGuard>,
        managed: Option<edger_orchestrator::sqld_managed_config::SqldManagedEnabled>,
        memory_guard: Arc<MemoryGuard>,
        workerd_data: Option<WorkerdData>,
    ) -> Self {
        let stream_detach_max_bytes = stream_detach_env(
            "EDGER_STREAM_DETACH_MAX_BYTES",
            DEFAULT_STREAM_DETACH_MAX_BYTES,
        );
        let stream_detach_total_bytes = stream_detach_env(
            "EDGER_STREAM_DETACH_TOTAL_BYTES",
            DEFAULT_STREAM_DETACH_TOTAL_BYTES,
        );
        // EDG-9: the reader keeps discarding an abandoned response to a
        // clean end frame, bounded by both limits; `0` disables the drain
        // (the pre-EDG-9 socket_poisoned recycle).
        let abandon_drain_max_bytes = stream_detach_env(
            "EDGER_STREAM_ABANDON_DRAIN_MAX_BYTES",
            edger_core::STREAM_ABANDON_DRAIN_MAX_BYTES_DEFAULT,
        );
        let abandon_drain_max_ms = stream_detach_env(
            "EDGER_STREAM_ABANDON_DRAIN_MAX_MS",
            edger_core::STREAM_ABANDON_DRAIN_MAX_MS_DEFAULT,
        );
        let stream_max_duration_ms = stream_detach_env(
            "EDGER_STREAM_MAX_DURATION_MS",
            DEFAULT_STREAM_MAX_DURATION_MS,
        );
        let stream_detach_budget = Arc::new(StreamDetachBudget::new(stream_detach_total_bytes));
        let app_secret_resolver =
            app_secrets.map(|vault| -> Arc<dyn edger_core::AppSecretResolver> { vault });
        let workerd = (js_engine == JsEngine::Workerd).then(|| {
            let streams = WorkerdStreams {
                detach_max_bytes: stream_detach_max_bytes,
                budget: Arc::clone(&stream_detach_budget),
                max_duration_default_ms: stream_max_duration_ms,
            };
            let runtime = WorkerdRuntime::new(workerd_binary_from_env(), streams)
                .with_console(console_sender.clone())
                .with_app_secrets(app_secret_resolver.clone())
                .with_memory_guard(Arc::clone(&memory_guard))
                .with_network(WorkerdNetwork::new(
                    std::env::var("EDGER_WORKERD_ALLOW_NET").ok().as_deref(),
                    egress_guard.address_check(),
                ));
            Arc::new(match workerd_data {
                Some(data) => runtime.with_data(data),
                None => runtime,
            })
        });
        Self {
            console_sender,
            js_engine,
            workerd,
            stream_detach_max_bytes,
            stream_detach_budget,
            abandon_drain_max_bytes,
            abandon_drain_max_ms,
            stream_max_duration_ms,
            app_secret_resolver,
            egress_guard,
            managed,
            memory_guard,
        }
    }
}

/// Kinds whose backend is the WASM isolate: the plain `wasm` module and the
/// fullstack kind with `adapter: wasm` (EDG-53 11b).
fn uses_wasm_assembly(kind: &ExecutionKind) -> bool {
    match kind {
        ExecutionKind::WasmModule { .. } => true,
        ExecutionKind::Fullstack { adapter } => {
            adapter == edger_core::execution::WASM_FULLSTACK_ADAPTER
        }
        _ => false,
    }
}

impl IsolateFactory for RuntimeIsolateFactory {
    fn create_isolate(&self, worker_ref: &edger_core::WorkerRef) -> Box<dyn edger_core::Isolate> {
        match &worker_ref.kind {
            // (EDG-53 11b) `WasmModule` and `fullstack` + `adapter: wasm` take
            // this ONE assembly with the SAME `WorkerRef` (never converted to
            // another kind): for the fullstack kind the pipeline hands the
            // isolate only the API calls (already converted to the WASM
            // entrypoint by the fullstack dispatch) and no JS process is
            // spawned. The ten JS/TS adapters keep their process backend below.
            kind if uses_wasm_assembly(kind) => {
                if let Some(managed) = &self.managed {
                    return Box::new(
                        edger_orchestrator::managed_database_isolate::ManagedDatabaseIsolate::wasm(
                            worker_ref,
                            Arc::clone(managed.service()),
                            Arc::clone(&self.egress_guard),
                            managed.data_origin(),
                        ),
                    );
                }
                // (EDG-52 07c) the shared factory assembly: this branch and
                // the integration tests run the SAME code — the app secrets
                // binding with the trusted `WorkerRef` identity and the
                // egress guard as the guest HTTP transport, bound only with
                // the per-call grant AND this process's guard instance. The
                // `Box::new` is only the factory's type erasure of the
                // concrete isolate the shared assembly returns.
                Box::new(assemble_wasm_isolate(
                    worker_ref,
                    self.app_secret_resolver.as_ref().map(Arc::clone),
                    Some(Arc::clone(&self.egress_guard)),
                ))
            }
            // (EDG-152) A managed database of the app refuses the start, as in
            // the bridge: nothing would reach it from workerd.
            _ if self.workerd.is_some() => {
                let workerd = self.workerd.as_ref().expect("just checked");
                let inner = Box::new(workerd.isolate(worker_ref));
                match &self.managed {
                    Some(managed) => Box::new(edger_orchestrator::managed_database_isolate::ManagedDatabaseIsolate::bridge(
                        inner, worker_ref, Arc::clone(managed.service()),
                    )),
                    None => inner,
                }
            }
            _ if self.js_engine == JsEngine::Deno => {
                let app = ConsoleLogContext {
                    namespace: worker_ref.namespace.clone(),
                    worker: worker_ref.name.clone(),
                    version: worker_ref.version.clone(),
                };
                let isolate = match self.console_sender.as_ref() {
                    Some(sender) => DenoProcessIsolate::with_console(sender.clone(), app),
                    None => DenoProcessIsolate::for_app(app),
                };
                // (EDG-38) segredos de app: resolvidos do cofre e injetados
                // só no env do processo Deno, no spawn (o nome do worker vem
                // do `WorkerRef` — o `WorkerConfig` não o carrega).
                let isolate = match &self.app_secret_resolver {
                    Some(resolver) => {
                        isolate.with_app_secrets(worker_ref.name.clone(), Arc::clone(resolver))
                    }
                    None => isolate,
                };
                // (EDG-38) guarda de saída: o socket, as permissões e as
                // variáveis só existem quando o backend consegue abrir o
                // listener daquele processo.
                let isolate = isolate.with_egress(
                    self.egress_guard.clone(),
                    worker_ref.name.clone(),
                    worker_ref.version.clone(),
                    worker_ref.namespace.clone(),
                );
                let isolate = isolate
                    .with_memory_guard(
                        Arc::clone(&self.memory_guard),
                        worker_ref.name.clone(),
                        worker_ref.version.clone(),
                        worker_ref.namespace.clone(),
                    )
                    .with_stream_detach(
                        self.stream_detach_max_bytes,
                        Arc::clone(&self.stream_detach_budget),
                    )
                    // EDG-9: on consumer loss, drain the abandoned response
                    // (discard-mode to a clean end frame) instead of
                    // poisoning the socket and recycling the process.
                    .with_abandon_drain_limits(
                        self.abandon_drain_max_bytes,
                        self.abandon_drain_max_ms,
                    )
                    .with_stream_max_duration_default_ms(self.stream_max_duration_ms);
                match &self.managed {
                    Some(managed) => Box::new(
                        edger_orchestrator::managed_database_isolate::ManagedDatabaseIsolate::deno(
                            isolate,
                            worker_ref,
                            Arc::clone(managed.service()),
                            Arc::clone(&self.egress_guard),
                            managed.data_origin(),
                        ),
                    ),
                    None => Box::new(isolate),
                }
            }
            _ => {
                // (EDG-38) modo bridge (legacy emergency fallback): a
                // injeção de segredos de app acontece no backend de
                // processo; aqui o valor NÃO chega ao worker. Um warn por
                // nome declarado, para o operador saber que a variável
                // aparecerá ausente.
                if self.app_secret_resolver.is_some() {
                    for name in &worker_ref.config.secrets {
                        tracing::warn!(
                            worker = %worker_ref.name,
                            secret = %name,
                            "app secret is not injected in bridge mode (EDGER_JS_RUNTIME=bridge): the worker will see the variable as absent; secrets are injected by the process backend only"
                        );
                    }
                }
                // (EDG-38) o guarda de saída também é só do backend de
                // processo: no bridge nem o socket nem as variáveis existem.
                if worker_ref.config.egress.is_some() {
                    edger_isolation::warn_egress_unavailable_once(
                        &worker_ref.name,
                        &worker_ref.version,
                        "EDGER_JS_RUNTIME=bridge has no egress guard (only the persistent process runtime serves it)",
                    );
                }
                let inner = Box::new(DenoIsolate::new());
                match &self.managed {
                    Some(managed) => Box::new(edger_orchestrator::managed_database_isolate::ManagedDatabaseIsolate::bridge(
                        inner, worker_ref, Arc::clone(managed.service()),
                    )),
                    None => inner,
                }
            }
        }
    }

    fn retire(&self, name: &str, version: Option<&str>) {
        if let Some(workerd) = &self.workerd {
            workerd.retire(name, version);
        }
    }

    fn renew(&self, name: &str, version: Option<&str>) {
        if let Some(workerd) = &self.workerd {
            workerd.renew(name, version);
        }
    }

    fn may_start(&self, worker_ref: &edger_core::WorkerRef) -> bool {
        self.workerd
            .as_ref()
            .is_none_or(|workerd| workerd.may_start(worker_ref))
    }

    fn survives(
        &self,
        worker_ref: &edger_core::WorkerRef,
        err: &edger_core::IsolationError,
    ) -> bool {
        self.workerd.is_some()
            && !uses_wasm_assembly(&worker_ref.kind)
            && workerd_slot_survives(err)
    }

    fn shares_start(&self, worker_ref: &edger_core::WorkerRef) -> bool {
        self.workerd.is_some() && !uses_wasm_assembly(&worker_ref.kind)
    }
}

/// `EDGER_WORKERD_BIN`, or `workerd` on `PATH`.
fn workerd_binary_from_env() -> PathBuf {
    let binary = non_empty_env("EDGER_WORKERD_BIN").unwrap_or_else(|| "workerd".into());
    absolute_program(
        Path::new(&binary),
        &std::env::var_os("PATH").unwrap_or_default(),
    )
}

/// (EDG-160) How long the start waits, in all, for another instance that uses
/// its databases. The apps have that much less of their time at the start.
const BOOT_STORES_WAIT: Duration = Duration::from_secs(60);
const VAULT: &str = "app secrets vault";
const CONSOLE: &str = "console database";
const REGISTRY: &str = "managed database registry";

/// Without a store that is only busy this instance would run with less than it
/// has: it ends instead, for the next start to try again.
fn still_in_time(wait: &BootWait, store: &str) -> anyhow::Result<()> {
    if wait.is_over() {
        anyhow::bail!(
            "the {store} is still in use by another instance after {} s",
            BOOT_STORES_WAIT.as_secs()
        );
    }
    Ok(())
}

/// How long the exit waits for a killed bundler to disappear (EDG-108).
const BUNDLE_STOP_WAIT: Duration = Duration::from_secs(3);

/// The runtime waits for its blocking threads when `main` returns, and a bundle
/// runs in one: every way out of `main`, an error included, stops it first.
struct StopBundlingOnExit;

impl Drop for StopBundlingOnExit {
    fn drop(&mut self) {
        stop_bundling(BUNDLE_STOP_WAIT);
    }
}

/// Listen for the shutdown signal from the start of the boot. The receiver
/// resolves on a signal that arrives after the boot. During it there is nothing
/// to drain: the running bundle is killed, because its process group does not
/// get the signal of the terminal or of the container, a `release` command in
/// progress has a bounded time to end, and the process exits with the code of a
/// death by that signal.
fn listen_for_shutdown() -> tokio::sync::oneshot::Receiver<()> {
    let (signalled, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let exit_code = shutdown_signal().await;
        if !stop_boot() {
            let _ = signalled.send(());
            return;
        }
        tracing::info!("the signal arrived during the boot; exiting");
        stop_bundling(BUNDLE_STOP_WAIT);
        boot_release_ended().await;
        log_writer::finish();
        std::process::exit(exit_code);
    });
    receiver
}

/// Dropped last, after the runtime: nothing logs any more, a panic included.
struct FinishLogOnExit;

impl Drop for FinishLogOnExit {
    fn drop(&mut self) {
        log_writer::finish();
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match cli_args::asked(&args) {
        Asked::Serve => {}
        // `edger admin` is a client of the local Admin API: no tracing, no
        // database, no volume, no leader lock, and never a guardian.
        Asked::Admin => return edger_orchestrator::admin_cli::run(args.into_iter().skip(1)),
        // A reader that went away is not an error of who asked.
        Asked::Text(text) => {
            let _ = std::io::stdout().write_all(text.as_bytes());
            return ExitCode::SUCCESS;
        }
        Asked::Refused(text) => {
            let _ = std::io::stderr().write_all(text.as_bytes());
            return ExitCode::from(2);
        }
    }
    // First, and before any other thread: see `instance.rs`.
    let instance = InstanceLink::from_args();
    let _finish_log = FinishLogOnExit;
    let setting = SpareSetting::from_env();
    let ended = match instance {
        Err(error) => Err(anyhow::anyhow!("cannot reach the guardian: {error}")),
        Ok(None) if setting == SpareSetting::On => match spare::guard() {
            Ok(code) => return ExitCode::from(code),
            Err(error) => Err(error),
        },
        Ok(instance) => {
            edger_isolation::end_processes_with_edger();
            if let Some(link) = &instance {
                log_writer::label_lines(&link.number().to_string());
            }
            run(instance, setting)
        }
    };
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log_writer::stderr_line(&format!("Error: {error:?}"));
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn run(instance: Option<InstanceLink>, setting: SpareSetting) -> anyhow::Result<()> {
    let _tracing = init_tracing_from_env()?;
    if let Some(link) = &instance {
        link.listen()?;
    }
    if setting == SpareSetting::Invalid {
        tracing::warn!(
            var = SpareSetting::VAR,
            "invalid value (expected on or off); using the default (off)"
        );
    }
    let _stop_bundling = StopBundlingOnExit;
    let shutdown = listen_for_shutdown();
    // Read now so an invalid value is reported at boot, not at the first bundle.
    BundleLimits::from_env();
    // (EDG-152) Before anything is written to the volume: without its engine
    // this installation would serve no app.
    let js_engine = JsEngine::from_env();
    if js_engine == JsEngine::Workerd {
        let version = check_workerd_binary(&workerd_binary_from_env())
            .await
            .map_err(|err| anyhow::anyhow!("EDGER_JS_RUNTIME=workerd: {}", err.message))?;
        tracing::info!(version = %version, "JS apps run on workerd (experimental)");
    }
    let auth = ControlAuth::from_env()?;
    // (EDG-64) The root key is text in memory; never let it surface in a
    // log, an event or an error answer.
    if let Some(root_key) = auth.root_key_for_internal_clients() {
        edger_orchestrator::known_secrets::register_known_secret(&root_key);
    }
    let reserved_hosts = reserved_hosts_from_env()?;
    let managed_settings =
        edger_orchestrator::sqld_managed_config::sqld_managed_settings_from_env()?;
    let configured = matches!(
        &managed_settings,
        edger_orchestrator::sqld_managed_config::SqldManagedSettings::Configured(_)
    );

    let port = port_from_env();
    let config = ServerConfig::from_bind(bind_ip_from_env().map_err(anyhow::Error::msg)?, port);
    let server = ServerState::new_unready();
    if let Some(link) = &instance {
        server.set_instance(link.clone());
    }
    // EDG-6: data-plane compression settings are read once at boot and
    // mounted by `build_pipeline` (the first `set_compression_config` wins).
    server.set_compression_config(compression_config_from_env());
    server.set_auto_disable_old_versions(auto_disable_old_versions_from_env());
    server.set_keep_versions(old_versions::keep_from(
        std::env::var_os(old_versions::KEEP_VARIABLE)
            .map(|value| value.to_string_lossy().into_owned())
            .as_deref(),
    ));
    if opt_in_flag("EDGER_TENANT_ROUTING_ENABLED")? {
        configure_tenant_identity(&server)?;
        server.enable_tenant_routing();
    }
    if opt_in_flag("EDGER_WEIGHTED_ROUTING_ENABLED")? {
        server.enable_weighted_routing();
    }
    let console_sender = start_console_capture(&server);
    let lifecycle_sender = start_lifecycle_capture(&server);
    // Cofre de segredos de app (EDG-38): chave mestra de
    // `EDGER_SECRETS_KEY_FILE` (32 bytes em base64 ou crus) + banco em
    // `EDGER_APP_SECRETS_DB` (default `<primeiro diretório de workers>/.edger/
    // app-secrets.db`). Sem a chave o cofre fica INDISPONÍVEL: as rotas
    // respondem 503 `SECRETS_UNAVAILABLE`, nada é injetado e sai um `warn` no
    // boot. Falha de open do store também falha fechada (warn, instância
    // segue servindo) — o valor nunca vai para o log.
    let worker_dirs = worker_dirs_from_env();
    let core_worker_dir = core_worker_dir_from_env();
    if configured {
        for root in worker_dirs.iter().chain(std::iter::once(&core_worker_dir)) {
            root.canonicalize()
                .context("managed sqld requires existing worker roots")?;
        }
    }
    // (EDG-115) Before anything is written to the volume. An error from here on
    // ends the process, and the kernel releases the lock.
    let role = match instance.as_ref().filter(|link| link.starts_as_spare()) {
        Some(link) => BootRole::spare(&worker_dirs, &server.leadership(), link.takeover().clone()),
        None => BootRole::take(&worker_dirs, &server.leadership()),
    };
    // (EDG-234) A standby forwards the visits of apps that keep data on
    // workerd to the leader over the socket next to the lock.
    if js_engine == JsEngine::Workerd {
        if let Some(lock) =
            edger_orchestrator::leadership::LeaderLock::for_worker_roots(&worker_dirs)
        {
            server.set_leader_socket(lock.socket_path());
        }
        server.set_forward_metrics(edger_orchestrator::leader_forward::ForwardMetrics::new());
    }
    // (EDG-187) Only the leader leaves what an interrupted swap left, and
    // before the index reads it: a previous version restored here is served.
    if !role.is_standby() {
        let mut roots: Vec<PathBuf> = worker_dirs.clone();
        roots.push(core_overlay_dir_from_env());
        if role.has_the_lock() {
            edger_orchestrator::interrupted_swaps::clean_interrupted_swaps(&roots);
            edger_orchestrator::interrupted_uploads::clean_interrupted_uploads(&roots);
            // After them, which can put a version back (EDG-92).
            roots.push(core_worker_dir.clone());
            if let Some(first_root) = worker_dirs.first() {
                edger_orchestrator::deno_cache_cleanup::clean_stale_deno_cache(first_root, &roots);
            }
        } else {
            edger_orchestrator::interrupted_swaps::report_interrupted_swaps(&roots);
            edger_orchestrator::interrupted_uploads::report_interrupted_uploads(&roots);
        }
    }
    // (EDG-43) Also on standby: each instance writes only to files of its own.
    if console_sender.is_some() {
        keep_the_output(&server, &worker_dirs);
    }
    // (EDG-218) The visits are gated by their own option alone: turning the
    // console capture off (`EDGER_CONSOLE_LOGS_ENABLED=false`) does not turn
    // the access statistics off.
    keep_the_visits(&server, &worker_dirs);
    let boot_wait = BootWait::new(BOOT_STORES_WAIT);
    let mut master_evidence = None;
    let app_secrets: Option<std::sync::Arc<edger_orchestrator::app_secrets::AppSecretVault>> = {
        let db_path = std::env::var("EDGER_APP_SECRETS_DB")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                worker_dirs
                    .first()
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from("workers/examples"))
                    .join(".edger/app-secrets.db")
            });
        if let Some(parent) = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            // (F6) o diretório `.edger/` do cofre, quando criado pelo EdgeR,
            // nasce 0700: só o dono do processo lê o caminho do banco.
            #[cfg(unix)]
            let parent_pre_existed = parent.exists();
            if let Err(err) = std::fs::create_dir_all(parent) {
                tracing::warn!(path = %parent.display(), error = %err, "app secrets dir not creatable");
            }
            #[cfg(unix)]
            if !parent_pre_existed {
                use std::os::unix::fs::PermissionsExt;
                if let Err(err) =
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                {
                    tracing::warn!(path = %parent.display(), error = %err, "app secrets dir mode 0700 not settable");
                }
            }
        }
        match non_empty_env("EDGER_SECRETS_KEY_FILE").map(PathBuf::from) {
            None => {
                tracing::warn!("app secrets vault is unavailable: EDGER_SECRETS_KEY_FILE is not set; the admin routes answer 503 SECRETS_UNAVAILABLE and no secret is injected");
                None
            }
            Some(key_path) => {
                match edger_orchestrator::app_secrets::load_master_key_file(&key_path) {
                    Err(err) => {
                        tracing::warn!(path = %key_path.display(), code = %err.code, "app secrets vault unavailable: {err}");
                        None
                    }
                    Ok(key) => {
                        // (EDG-64) The vault master in its textual (base64)
                        // form, when the key file used one.
                        edger_orchestrator::known_secrets::register_known_secret(
                            &base64::Engine::encode(
                                &base64::engine::general_purpose::STANDARD,
                                key.as_ref(),
                            ),
                        );
                        if configured {
                            let path = if key_path.is_absolute() {
                                key_path.clone()
                            } else {
                                std::env::current_dir()?.join(&key_path)
                            };
                            master_evidence = Some(
                                edger_orchestrator::sqld_managed_config::SqldVaultMasterEvidence::new(
                                    key.clone(), path,
                                ),
                            );
                        }
                        let opened = boot_wait.on(VAULT, || {
                            edger_orchestrator::app_secrets::AppSecretVault::open(&db_path, key)
                        });
                        still_in_time(&boot_wait, VAULT)?;
                        match opened {
                            Ok(vault) => {
                                tracing::info!(path = %db_path.display(), "app secrets vault ready");
                                Some(std::sync::Arc::new(vault))
                            }
                            Err(err) => {
                                tracing::warn!(path = %db_path.display(), code = %err.code, "app secrets vault unavailable: {err}");
                                None
                            }
                        }
                    }
                }
            }
        }
    };
    // (EDG-69) Before any app starts: a secret may have its value there.
    let external = edger_orchestrator::external_secrets::external_secrets(non_empty_env)?;
    match (&app_secrets, external) {
        (Some(vault), Some(external)) => {
            vault.set_provider(external);
            tracing::info!("external secrets vault configured");
        }
        (None, Some(_)) => tracing::warn!(
            "the external secrets vault is not used: the references are in the app secrets vault, which is unavailable"
        ),
        _ => {}
    }
    if let Some(vault) = &app_secrets {
        server.set_app_secrets(std::sync::Arc::clone(vault));
    }
    // (EDG-221) Histórico de mudanças de cada app: o arquivo vive sempre em
    // `<primeiro diretório de workers>/.edger/deployments.db`. Sem chave
    // mestra para configurar: o store é sempre ligado, e o arquivo nasce na
    // primeira mudança registrada, não no boot.
    let deployments_db = worker_dirs
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("workers/examples"))
        .join(".edger/deployments.db");
    server.set_deployments(edger_orchestrator::deployments::DeploymentStore::new_at(
        deployments_db,
    ));
    let core_overlay_dir = core_overlay_dir_from_env();
    let index = load_manifests_at_boot_with_engine(
        std::slice::from_ref(&core_worker_dir),
        Some(&core_overlay_dir),
        &worker_dirs,
        reserved_hosts,
        js_engine,
    )?;
    let managed = if configured {
        let vault = app_secrets
            .as_ref()
            .context("managed sqld requires an available app vault")?;
        let evidence = master_evidence.context("managed sqld requires a loaded vault master")?;
        let roots = managed_database_boot::protection_roots(
            &worker_dirs,
            &core_worker_dir,
            &core_overlay_dir,
            &index,
        )?;
        let loaded = edger_orchestrator::sqld_managed_config::load_sqld_managed_at_boot(
            managed_settings,
            Arc::clone(vault),
            evidence,
            roots,
            Some(boot_wait.clone()),
        )
        .await;
        still_in_time(&boot_wait, REGISTRY)?;
        match loaded? {
            edger_orchestrator::sqld_managed_config::SqldManagedRuntime::Enabled(enabled) => {
                Some(enabled)
            }
            edger_orchestrator::sqld_managed_config::SqldManagedRuntime::Off => {
                anyhow::bail!("managed sqld unexpectedly disabled")
            }
        }
    } else {
        None
    };
    if let Some(enabled) = &managed {
        server.set_sqld_managed(Arc::clone(enabled.service()), enabled.data_origin());
    }
    // (EDG-115) Before any process starts, and with the vault and the managed
    // database registered; only an instance on standby compares it later.
    let loaded = if role.is_standby() {
        LoadedState::read(&index, &server).await
    } else {
        LoadedState::default()
    };
    // EDG-9: the pool's completion wait must mirror the isolates'
    // `EDGER_STREAM_ABANDON_DRAIN_MAX_MS` (the drain's own deadline is
    // measured from the consumer loss, which happens before the body's drop
    // observes it; the pool adds its small grace on top). `0` in either
    // limit disables the drain AND the pool's relay wait (immediate
    // recycle, `socket_poisoned` sub-cause).
    // (EDG-38) Guarda de saída: UMA instância por processo `edger`, com a
    // configuração de operador lida uma vez (`EDGER_EGRESS_BLOCK_CIDRS`,
    // `EDGER_NODE_IP`, `EDGER_EGRESS_ALLOW_CIDRS` só de dev) e os eventos
    // `worker.egress` no store operacional do servidor.
    let egress_guard = edger_orchestrator::egress_guard::EgressGuard::new(
        edger_orchestrator::egress_guard::EgressGuardConfig::from_env(),
    )
    .with_event_store(server.operational_events());
    // Os contadores `edger_egress_*` saem no `/metrics`.
    server.set_egress_metrics(egress_guard.metrics().clone());
    // (EDG-55) Broker SSE do host: UMA instância por processo, com os tetos
    // lidos uma vez (`EDGER_SSE_MAX_CONNECTIONS`,
    // `EDGER_SSE_MAX_CONNECTIONS_PER_APP`, `EDGER_SSE_HEARTBEAT_MS`). Com
    // `EDGER_SSE_MAX_CONNECTIONS=0` ele existe mas recusa toda assinatura
    // (`SSE_UNAVAILABLE`) e não cria o tick.
    let sse_broker = edger_orchestrator::sse_broker::SseBroker::new(
        edger_orchestrator::sse_broker::SseLimits::from_env(),
    );
    server.set_sse_broker(Arc::clone(&sse_broker));
    // (EDG-216) Read now, so that a value that is not valid is said at the start.
    server.web_sockets();
    // (EDG-153) Next to the leader lock: when the first root is itself an app,
    // its data are out of its reach.
    let crons = env_flag_default_true("EDGER_CRON_ENABLED");
    let data_root = worker_dirs
        .first()
        .filter(|_| js_engine == JsEngine::Workerd)
        .and_then(|root| edger_orchestrator::manifest_loader::operational_state_root(root));
    let workerd_data = data_root.as_ref().map(|root| {
        let owner = DefaultVersionOwner::new(
            index.clone(),
            server.leadership(),
            server.operational_events(),
        );
        WorkerdData::new(root, Arc::new(owner), crons)
    });
    let data_folders = data_root.map(DataFolders::new);
    if let Some(folders) = &data_folders {
        server.set_data_folders(folders.clone());
        tokio::spawn(folders.clone().measure());
    }
    let isolate_factory = RuntimeIsolateFactory::from_env(
        js_engine,
        console_sender,
        app_secrets,
        Arc::new(egress_guard),
        managed,
        start_memory_guard(&server, ContainerMemory::default(), instance.as_ref()),
        workerd_data,
    );
    // Only the process backends (Deno and workerd) use the detach pipeline
    // (and therefore feed the counters of the shared budget). With the legacy
    // bridge backend there is no budget snapshot to expose, so the
    // stream-detach /metrics block must stay absent.
    if isolate_factory.js_engine != JsEngine::Bridge {
        server.set_stream_detach_budget(Arc::clone(&isolate_factory.stream_detach_budget));
    }
    let abandon_drain = edger_worker::AbandonDrainLimits {
        max_bytes: isolate_factory.abandon_drain_max_bytes,
        max_ms: isolate_factory.abandon_drain_max_ms,
    };
    if let Some(workerd) = &isolate_factory.workerd {
        server.set_workerd(Arc::clone(workerd));
    }
    let isolate_factory = Arc::new(isolate_factory);
    let pool = WorkerPool::with_factory_and_lifecycle_abandon_drain(
        PoolConfig::default(),
        Arc::clone(&isolate_factory) as Arc<dyn IsolateFactory>,
        Some(lifecycle_sender),
        abandon_drain,
    );
    // (EDG-160) Before the apps: their time at the start is less what these waited.
    // Console por senha (root user + sessões `ses-` persistentes): mesmo
    // arquivo de banco das api-keys. A semente vem de EDGER_ROOT_PASSWORD_FILE
    // (somente quando o usuário `root` não existe — operadores pré-existentes
    // não bloqueiam a semente); arquivo configurado e inválido/vazio/fora da
    // política de força falha o boot — nunca senha default nem root
    // token como senha.
    //
    // (EDG-58) With another account as the root the file is not even read.
    let root_username = root_username_from_env()?;
    let custom_root =
        !root_username.eq_ignore_ascii_case(edger_orchestrator::console_auth::ROOT_USERNAME);
    let console_seed = match non_empty_env("EDGER_ROOT_PASSWORD_FILE").map(PathBuf::from) {
        Some(_) if custom_root => {
            tracing::warn!(
                "EDGER_ROOT_PASSWORD_FILE ignored: EDGER_ROOT_USERNAME names an existing account"
            );
            None
        }
        Some(path) => match edger_orchestrator::console_auth::load_seed_password(&path) {
            Ok(seed) => seed,
            Err(err) => anyhow::bail!("EDGER_ROOT_PASSWORD_FILE: {err}"),
        },
        None => None,
    };
    let db_path = std::env::var("EDGER_API_KEYS_DB")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".edger/api-keys.db"));
    if custom_root {
        // Before anything opens the file: the store of the keys shares it, and
        // would create or migrate it for a start that is then refused.
        let checked = boot_wait.on(CONSOLE, || {
            edger_orchestrator::ConsoleAuthService::check_root_username(&db_path, &root_username)
        });
        still_in_time(&boot_wait, CONSOLE)?;
        if let Err(err) = checked {
            anyhow::bail!("{err}");
        }
    }
    if let Some(parent) = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Err(err) = std::fs::create_dir_all(parent) {
            tracing::warn!(path = %parent.display(), error = %err, "api keys dir not creatable");
        }
    }

    // Keys persistentes (egk_) e console por senha: só fazem sentido com
    // credencial configurada (root key/OIDC ou senha semeada) — em open mode
    // fresco tudo já é root e os stores nem inicializam. Falha de open vira
    // warn, não crash: uma instância sem o PVC continua servindo com root.
    let auth = if auth.is_open_without_console() {
        // Open mode (sem root key/OIDC): a senha é credencial — o wiring do
        // console decide seed/adoção/falha (nunca degrada para open).
        let wired = boot_wait.on(CONSOLE, || {
            wire_console_open_mode(auth, &db_path, console_seed.as_deref(), &root_username)
        });
        still_in_time(&boot_wait, CONSOLE)?;
        wired?
    } else {
        let opened = boot_wait.on(CONSOLE, || {
            edger_orchestrator::api_keys::ApiKeyService::open(&db_path)
        });
        still_in_time(&boot_wait, CONSOLE)?;
        let auth = match opened {
            Ok(service) => {
                tracing::info!(path = %db_path.display(), "api key store ready");
                auth.with_key_service(std::sync::Arc::new(service))
            }
            Err(err) => {
                tracing::warn!(path = %db_path.display(), code = %err.code, "api key store unavailable: {}", err.message);
                auth
            }
        };
        let opened = boot_wait.on(CONSOLE, || {
            edger_orchestrator::ConsoleAuthService::open_with_root_username(
                &db_path,
                &root_username,
            )
        });
        still_in_time(&boot_wait, CONSOLE)?;
        match opened {
            Ok(service) => {
                if custom_root {
                    // The chosen root already exists (open validated it); the
                    // seed is never used for it.
                    boot_wait.on(CONSOLE, || {
                        auth.with_console_service(std::sync::Arc::new(service))
                    })
                } else {
                    let seeded = boot_wait.on(CONSOLE, || {
                        service.seed_root_if_empty(console_seed.as_deref())
                    });
                    still_in_time(&boot_wait, CONSOLE)?;
                    match seeded {
                        Ok(true) => {
                            tracing::info!(path = %db_path.display(), "console root user seeded from EDGER_ROOT_PASSWORD_FILE");
                        }
                        Ok(false) => {
                            if console_seed.is_some() {
                                tracing::warn!(
                                    "root user already present; EDGER_ROOT_PASSWORD_FILE ignored"
                                );
                            }
                        }
                        Err(err) => anyhow::bail!("cannot seed console root user: {err}"),
                    }
                    boot_wait.on(CONSOLE, || {
                        auth.with_console_service(std::sync::Arc::new(service))
                    })
                }
            }
            Err(err) => {
                if custom_root || console_seed.is_some() {
                    // A configured root account (or an explicit password) must
                    // not degrade silently to open mode: fail closed.
                    anyhow::bail!("cannot open console store at {}: {err}", db_path.display());
                }
                tracing::warn!(path = %db_path.display(), code = %err.code, "console store unavailable: {}", err.message);
                auth
            }
        }
    };

    let pool_index = index.clone();
    pool.set_enabled_predicate(move |worker| {
        pool_index.is_worker_enabled(&worker.name, &worker.version)
    });
    server.mark_ready(pool.clone());
    // Run each worker's release command (migrations) once per version before
    // serving, then prewarm. The failure of one app stays in that app (EDG-105).
    // On standby the releases are left to the leader (EDG-115).
    if role.is_standby() {
        prewarm_at_standby_boot(
            &index,
            &pool,
            &server.operational_events(),
            boot_wait.waited(),
        )
        .await;
    } else {
        release_and_prewarm_at_boot(
            &index,
            &pool,
            &server.operational_events(),
            boot_wait.waited(),
        )
        .await;
    }
    let workerd = isolate_factory.workerd.clone();
    if let Some(workerd) = &workerd {
        let factory = Arc::clone(&isolate_factory) as Arc<dyn IsolateFactory>;
        let keeper = Keeper::new(
            index.clone(),
            server.leadership(),
            Arc::clone(workerd),
            factory,
            crons,
        );
        tokio::spawn(keeper.run());
    }

    if auth.is_open() {
        tracing::warn!(
            "control-plane auth is open because neither ROOT_API_KEY, EDGER_ROOT_KEY_FILE, OIDC, nor a seeded console root is configured"
        );
    }

    let state = OrchestratorState {
        server: server.clone(),
        pool,
        index,
        auth,
    };
    let app = build_pipeline(state.clone());
    // EDG-26: the cron scheduler reconciles its jobs from the living index
    // (only the version the unversioned route resolves to contributes), so
    // no registration list is collected at boot here anymore.
    // (EDG-115) Only the leader runs it.
    let cron = crons.then(|| CronSchedulerConfig::new(state.auth.root_key_for_internal_clients()));
    let handover = Arc::new(Handover::start(role, loaded, state.clone(), app.clone(), cron).await);
    // Not before: a start that fails gives the lock back without waiting for a change.
    if let Some(folders) = data_folders {
        if let (Some(every), Some(runtime)) = (copy_every_from_env(), &isolate_factory.workerd) {
            let folders = folders.clone().keeping_scheduled(copies_kept_from_env());
            tokio::spawn(folders.copy_every(
                every,
                Arc::clone(runtime),
                server.leadership(),
                server.operational_events(),
            ));
        }
        tokio::spawn(folders.clear_leftovers(server.leadership()));
    }

    // No sinal, a liderança é entregue primeiro (EDG-115): alterações novas são
    // recusadas, as em curso terminam, o cron para e a trava é solta. Só então o
    // servidor deixa de aceitar conexões; até lá ele segue atendendo visitas.
    //
    // O desligamento graceful do axum espera as conexões abertas acabarem, e
    // uma conexão SSE nunca acaba sozinha: o broker encerra os streams antes de
    // o servidor esperar por eles (EDG-55).
    //
    // Um cliente que parou de ler mantém uma escrita pendente no socket e o
    // broker não consegue destravá-la; o relógio de `EDGER_HTTP_DRAIN_MS`
    // começa no sinal e, ao vencer, o desligamento segue (broker, pool) e as
    // conexões restantes morrem com o processo. O mesmo limite vale para as
    // alterações em curso, então ele e o prazo do cron são tudo o que a entrega
    // da liderança acrescenta antes do pool.
    let drain_limit = http_drain_limit_from_env();
    let sse_shutdown = Arc::clone(&sse_broker);
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    let (stepped_down_tx, stepped_down_rx) = tokio::sync::oneshot::channel::<()>();
    finish_boot().await;
    // A task of its own: the drain deadline drops the server, not this.
    let stepping_down = Arc::clone(&handover);
    let stepped_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let given_back = Arc::clone(&stepped_down);
    tokio::spawn(async move {
        if shutdown.await.is_err() {
            std::future::pending::<()>().await;
        }
        let _ = signalled_tx.send(());
        // The role changes at the first poll of the first one. An app that keeps
        // data answers `WORKERD_DATA_BUSY` from here on.
        tokio::join!(stepping_down.step_down(drain_limit), async {
            if let Some(workerd) = &workerd {
                give_data_back(workerd).await;
            }
        });
        sse_shutdown.shutdown();
        given_back.store(true, std::sync::atomic::Ordering::Release);
        let _ = stepped_down_tx.send(());
    });
    let stepped_down_rx = async move {
        if stepped_down_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let events = server.operational_events();
    let serve_future = async move {
        let Some(link) = instance else {
            return serve(config, app, stepped_down_rx).await;
        };
        let listener = tokio::net::TcpListener::from_std(link.listener()?)?;
        if link.starts_as_spare() {
            link.say(ToGuardian::Ready);
        }
        let mut stepped_down_rx = Box::pin(stepped_down_rx);
        tokio::select! {
            () = &mut stepped_down_rx => return Ok(()),
            () = link.wait_to_accept(&events) => {}
        }
        serve_on(config.addr, listener, app, stepped_down_rx).await
    };
    tokio::pin!(serve_future);
    let serve_result = match drain_limit {
        None => serve_future.await,
        Some(limit) => {
            let deadline = async move {
                if signalled_rx.await.is_ok() {
                    tokio::time::sleep(limit).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                result = &mut serve_future => result,
                () = deadline => {
                    let drain_ms = limit.as_millis() as u64;
                    if stepped_down.load(std::sync::atomic::Ordering::Acquire) {
                        tracing::warn!(
                            drain_ms,
                            "HTTP drain deadline reached; closing the remaining connections"
                        );
                    } else {
                        tracing::warn!(
                            drain_ms,
                            "HTTP drain deadline reached while a change, a job or a process with the data of an app was still ending; closing the server"
                        );
                    }
                    Ok(())
                }
            }
        }
    };
    // Waits for the one of the signal, or is the first when the server failed.
    handover.step_down(drain_limit).await;
    sse_broker.shutdown();
    // The requests had their drain: a bundle still running, or in line, must
    // not hold the pool or the exit (EDG-108).
    stop_bundling(BUNDLE_STOP_WAIT);
    tracing::info!("HTTP server stopped; shutting down the worker pool");
    // Await the graceful worker drain (beforeunload + waitUntil) before exiting so
    // platform shutdown/scale-down runs the same cleanup as a TTL/idle recycle.
    if let Some(drain) = server.shutdown_pool() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), drain).await;
    }
    // (EDG-43) What the apps said at their end.
    if let Some(saved) = server.operational_events().saved_output() {
        saved.finish();
    }
    serve_result
}

fn configure_tenant_identity(server: &ServerState) -> anyhow::Result<()> {
    let endpoint = std::env::var("EDGER_TENANCIT_IDENTIFY_URL")
        .context("EDGER_TENANCIT_IDENTIFY_URL is required when tenant routing is enabled")?;
    let token_file = std::env::var("EDGER_TENANCIT_TOKEN_FILE")
        .context("EDGER_TENANCIT_TOKEN_FILE is required when tenant routing is enabled")?;
    let endpoint = reqwest::Url::parse(&endpoint).context("invalid Tenancit identify URL")?;
    let token = std::fs::read_to_string(&token_file).context("cannot read Tenancit token file")?;
    let token = token.trim_end_matches(['\r', '\n']);
    let client = TenantIdentityClient::new(endpoint, token).map_err(anyhow::Error::msg)?;
    server.set_tenant_identity_client(client);
    Ok(())
}

fn opt_in_flag(name: &str) -> anyhow::Result<bool> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(_) => anyhow::bail!("{name} must be true or false"),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => anyhow::bail!("{name} must be true or false"),
        },
    }
}

/// Read the `EDGER_COMPRESSION*` envs into a `CompressionConfig` (EDG-6).
/// Unset variables keep the defaults; an invalid value logs a `warn` and
/// falls back to the default of that variable (boot never fails on them).
fn compression_config_from_env() -> CompressionConfig {
    let mut config = CompressionConfig::default();
    if let Ok(raw) = std::env::var("EDGER_COMPRESSION") {
        match CompressionConfig::parse_enabled(&raw) {
            Some(enabled) => config.enabled = enabled,
            None => tracing::warn!(
                var = "EDGER_COMPRESSION",
                value = %raw,
                "invalid value (expected on or off); using the default (on)"
            ),
        }
    }
    if let Ok(raw) = std::env::var("EDGER_COMPRESSION_MIN_BYTES") {
        match raw.trim().parse::<u64>() {
            Ok(parsed) => config.min_bytes = parsed,
            Err(_) => tracing::warn!(
                var = "EDGER_COMPRESSION_MIN_BYTES",
                value = %raw,
                "invalid value (expected a non-negative integer); using the default ({MIN_COMPRESSIBLE_BYTES})"
            ),
        }
    }
    if let Ok(raw) = std::env::var("EDGER_COMPRESSION_LEVEL") {
        match CompressionConfig::parse_level(&raw) {
            Some(level) => config.level = level,
            None => tracing::warn!(
                var = "EDGER_COMPRESSION_LEVEL",
                value = %raw,
                "invalid value (expected default, fastest, best or an integer); using the default"
            ),
        }
    }
    config
}

/// Read `EDGER_AUTO_DISABLE_OLD_VERSIONS` (EDG-98): `on` (default) or `off`,
/// case-insensitive. An invalid value logs a `warn` and keeps the default.
fn auto_disable_old_versions_from_env() -> bool {
    let Ok(raw) = std::env::var("EDGER_AUTO_DISABLE_OLD_VERSIONS") else {
        return true;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            tracing::warn!(
                var = "EDGER_AUTO_DISABLE_OLD_VERSIONS",
                value = %raw,
                "invalid value (expected on or off); using the default (on)"
            );
            true
        }
    }
}

/// Read `EDGER_RESERVED_HOSTS` (EDG-103) and `EDGER_APPS_URL` (EDG-118).
/// Unlike the tuning variables, an invalid value is an error: a dropped item
/// would leave that host open, and a dropped address the apps with the console.
fn reserved_hosts_from_env() -> anyhow::Result<ReservedHosts> {
    let read = |name: &str| match std::env::var(name) {
        Ok(raw) => Ok(raw),
        Err(std::env::VarError::NotPresent) => Ok(String::new()),
        Err(std::env::VarError::NotUnicode(raw)) => {
            anyhow::bail!("{name}: invalid value {raw:?}: not UTF-8")
        }
    };
    Ok(ReservedHosts::parse(&read(ReservedHosts::VAR)?)?
        .with_apps_url(&read(ReservedHosts::APPS_URL_VAR)?)?)
}

/// (EDG-111) Without a memory limit in the container only the limit of each
/// app (`memoryMb`) applies.
fn start_memory_guard(
    server: &ServerState,
    container: ContainerMemory,
    instance: Option<&InstanceLink>,
) -> Arc<MemoryGuard> {
    let events = server.operational_events();
    let guard = MemoryGuard::new(container, move |kill| {
        events.record_memory_kill(kill);
    });
    if let Some(link) = instance {
        guard.share_with(Arc::new(link.clone()));
    }
    match guard.start() {
        Ok(true) => tracing::info!("watching the memory of the container"),
        Ok(false) => tracing::info!("the container has no memory limit to watch"),
        Err(err) => tracing::warn!(
            error = %err,
            "the memory of the container is not watched: the thread did not start"
        ),
    }
    guard
}

fn start_console_capture(server: &ServerState) -> Option<ConsoleLogSender> {
    if !env_flag_default_true("EDGER_CONSOLE_LOGS_ENABLED") {
        return None;
    }
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1_024);
    let events = server.operational_events();
    tokio::spawn(async move {
        while let Some(record) = receiver.recv().await {
            record_console_event(&events, record);
        }
    });
    Some(sender)
}

/// A volume that does not take the output never stops the boot.
fn keep_the_output(server: &ServerState, worker_dirs: &[PathBuf]) {
    use edger_orchestrator::saved_output::{SavedOutput, SavedOutputSettings};

    let Some(settings) = SavedOutputSettings::from_env() else {
        return;
    };
    let Some(first_root) = worker_dirs.first() else {
        tracing::warn!("the console output is not kept: there is no worker directory");
        return;
    };
    match SavedOutput::start(first_root, settings) {
        Ok(saved) => server.operational_events().keep_output(saved),
        Err(error) => tracing::warn!(%error, "the console output cannot be kept on the volume"),
    }
}

/// (EDG-218) Per-app access statistics, kept on the volume. The module off
/// (`EDGER_ACCESS_STATS=off`) leaves the server without a handle: the route
/// answers the zeros and the middleware passes every request through.
fn keep_the_visits(server: &ServerState, worker_dirs: &[PathBuf]) {
    use edger_orchestrator::access_stats::{AccessStats, AccessStatsSettings};

    let Some(settings) = AccessStatsSettings::from_env() else {
        return;
    };
    let Some(first_root) = worker_dirs.first() else {
        tracing::warn!("the access statistics are not kept: there is no worker directory");
        return;
    };
    server.set_access_stats(AccessStats::start(first_root, settings));
}

fn start_lifecycle_capture(server: &ServerState) -> LifecycleEventSender {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(256);
    let events = server.operational_events();
    tokio::spawn(async move {
        while let Some(record) = receiver.recv().await {
            record_lifecycle_event(&events, record);
        }
    });
    sender
}

fn record_lifecycle_event(events: &OperationalStore, record: WorkerLifecycleEvent) {
    let (kind, level, outcome) = match record.kind {
        WorkerLifecycleEventKind::DrainStarted => (
            "process.drain.started",
            OperationalEventLevel::Info,
            "started",
        ),
        WorkerLifecycleEventKind::DrainCompleted => (
            "process.drain.completed",
            OperationalEventLevel::Info,
            "completed",
        ),
        WorkerLifecycleEventKind::DrainTimedOut => (
            "process.drain.timed_out",
            OperationalEventLevel::Warn,
            "timed_out",
        ),
        WorkerLifecycleEventKind::Terminated => (
            "process.terminated",
            OperationalEventLevel::Info,
            record.reason,
        ),
        WorkerLifecycleEventKind::StreamMaxDuration => (
            "stream.max_duration",
            OperationalEventLevel::Warn,
            record.detail.unwrap_or("stream_error"),
        ),
        WorkerLifecycleEventKind::StreamFrameTimeout => (
            "stream.frame_timeout",
            OperationalEventLevel::Warn,
            record.detail.unwrap_or("stream_error"),
        ),
        // (EDG-19) One warmup outcome: `ok` is info, a non-2xx/3xx answer
        // (`status`) or a dispatch error (`failed`) is warn. The answered
        // HTTP status rides the structured `status` field.
        WorkerLifecycleEventKind::Warmup => (
            "worker.warmup",
            match record.reason {
                "ok" => OperationalEventLevel::Info,
                _ => OperationalEventLevel::Warn,
            },
            record.reason,
        ),
    };
    // (EDG-9) Preserve the reason and the drain sub-cause on the
    // operational surface (the old fields above stay untouched): the REUSE
    // reason (`stream_abandoned_drained`) rides the `DrainCompleted`
    // event's code, and the RECYCLE sub-cause (`bytes_limit`,
    // `time_limit`, `stream_error`, `socket_poisoned`) rides the
    // `Terminated` event's code — its outcome is already the real reason
    // (`stream_abandoned_recycled`).
    let code = match record.kind {
        WorkerLifecycleEventKind::DrainCompleted => Some(record.reason.to_string()),
        WorkerLifecycleEventKind::Terminated => record.detail.map(|detail| detail.to_string()),
        _ => None,
    };
    // (EDG-9 slice 2, amended) A `DrainCompleted` also carries the drain
    // sub-cause (`cancelled` for the cancel end): the reason keeps its
    // code slot, so the sub-cause rides the message — the SAME plain
    // detail string `Terminated` puts in its code — and the message no
    // longer depends solely on `drained_count` (which is `None` for
    // stream-abandon drains).
    // (EDG-17) A frame-timeout cut carries its per-frame read timeout in
    // the structured `timeout_ms` field; the message keeps the
    // human-readable form (the `duration_ms` field already holds the
    // stream age at the cut).
    let message = if let Some(timeout_ms) = record.timeout_ms {
        Some(format!("per-frame timeout {timeout_ms} ms"))
    } else if matches!(record.kind, WorkerLifecycleEventKind::DrainCompleted) {
        record.detail.map(|detail| detail.to_string()).or_else(|| {
            record
                .drained_count
                .map(|count| format!("drained waitUntil promises: {count}"))
        })
    } else {
        record
            .drained_count
            .map(|count| format!("drained waitUntil promises: {count}"))
    };
    events.record(OperationalEventInput {
        source: OperationalEventSource::Drain,
        kind: kind.into(),
        level,
        namespace: record.worker_ref.namespace,
        worker: Some(record.worker_ref.name),
        version: Some(record.worker_ref.version),
        process_id: record.process_id,
        request_id: record.request_id,
        trace_id: None,
        outcome: Some(outcome.into()),
        status: record.status,
        duration_ms: record.duration_ms,
        timeout_ms: record.timeout_ms,
        code,
        message,
        truncated: None,
        dropped_count: None,
        method: None,
        path: None,
        content_type: None,
    });
}

fn record_console_event(events: &OperationalStore, record: edger_isolation::ConsoleLogRecord) {
    events.record(OperationalEventInput {
        source: OperationalEventSource::Console,
        kind: "console".into(),
        level: match record.stream {
            ConsoleStream::Stdout => OperationalEventLevel::Info,
            ConsoleStream::Stderr => OperationalEventLevel::Error,
        },
        namespace: record.context.namespace,
        worker: Some(record.context.worker),
        version: Some(record.context.version),
        process_id: Some(record.process_id),
        request_id: None,
        trace_id: None,
        outcome: None,
        status: None,
        duration_ms: None,
        timeout_ms: None,
        code: None,
        message: Some(record.message),
        truncated: record.truncated.then_some(true),
        dropped_count: (record.dropped_before > 0).then_some(record.dropped_before),
        method: None,
        path: None,
        content_type: None,
    });
}

/// Wait for SIGTERM or SIGINT; returns the exit code of a death by that signal.
#[cfg(unix)]
async fn shutdown_signal() -> i32 {
    use tokio::signal::unix::{signal, SignalKind};

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(error) => {
            tracing::warn!(%error, "failed to install SIGTERM handler; waiting for SIGINT only");
            wait_for_sigint().await;
            return SIGINT_EXIT_CODE;
        }
    };

    tokio::select! {
        _ = wait_for_sigint() => SIGINT_EXIT_CODE,
        _ = terminate.recv() => {
            tracing::info!("SIGTERM received; starting graceful shutdown");
            128 + 15
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> i32 {
    wait_for_sigint().await;
    SIGINT_EXIT_CODE
}

const SIGINT_EXIT_CODE: i32 = 128 + 2;

async fn wait_for_sigint() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => tracing::info!("SIGINT received; starting graceful shutdown"),
        Err(error) => {
            tracing::warn!(%error, "failed to wait for SIGINT; shutdown signal disabled");
            std::future::pending::<()>().await;
        }
    }
}

fn worker_dirs_from_env() -> Vec<PathBuf> {
    std::env::var("RUNTIME_WORKER_DIRS")
        .ok()
        .map(|raw| parse_runtime_worker_dirs(&raw))
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| vec![PathBuf::from("workers/examples")])
}

fn core_worker_dir_from_env() -> PathBuf {
    non_empty_env("EDGER_CORE_WORKER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("workers/core"))
}

fn core_overlay_dir_from_env() -> PathBuf {
    non_empty_env("EDGER_CORE_WORKER_OVERLAY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".edger/core-worker-overlays"))
}

fn env_flag_default_true(name: &str) -> bool {
    non_empty_env(name)
        .map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// (EDG-58) The configured console root account. Absent or empty means the
/// default; a value that is not valid UTF-8 fails the boot naming the
/// variable instead of silently falling back to the default.
fn root_username_from_env() -> anyhow::Result<String> {
    root_username_setting(std::env::var("EDGER_ROOT_USERNAME"))
}

fn root_username_setting(
    value: std::result::Result<String, std::env::VarError>,
) -> anyhow::Result<String> {
    match value {
        Ok(value) => {
            let trimmed = value.trim().to_string();
            Ok(if trimmed.is_empty() {
                edger_orchestrator::console_auth::ROOT_USERNAME.to_string()
            } else {
                trimmed
            })
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("EDGER_ROOT_USERNAME: value is not valid UTF-8")
        }
        _ => Ok(edger_orchestrator::console_auth::ROOT_USERNAME.to_string()),
    }
}

/// Wiring do console em open mode (sem root key/OIDC) — P1: nenhuma degradação
/// silenciosa para API admin aberta.
///
/// - Semente válida (`EDGER_ROOT_PASSWORD_FILE`): a senha é a única
///   credencial — cria/abre o store e semeia o root; o gate fecha. Store ou
///   seed que falhe neste modo falha o boot (NUNCA segue aberto).
/// - Sem semente e DB existente: adota o store se ele ABRIR e RESPONDER a
///   consulta; erro de open/consulta do banco pré-existente falha o boot.
///   Com root no banco o gate fecha; sem root continua open (sem credencial
///   de senha nenhuma).
/// - Sem arquivo e sem semente: open mode legado preservado (nenhuma
///   credencial configurada).
fn wire_console_open_mode(
    auth: ControlAuth,
    db_path: &Path,
    seed: Option<&str>,
    root_username: &str,
) -> anyhow::Result<ControlAuth> {
    let custom_root =
        !root_username.eq_ignore_ascii_case(edger_orchestrator::console_auth::ROOT_USERNAME);
    if custom_root {
        // (EDG-58) The chosen root must already exist and be active; the
        // seed is never used for it. The open validates it and fails the
        // boot, naming EDGER_ROOT_USERNAME, before serving.
        let service =
            edger_orchestrator::ConsoleAuthService::open_with_root_username(db_path, root_username)
                .map_err(|err| {
                    anyhow::anyhow!("cannot open console store at {}: {err}", db_path.display())
                })?;
        return Ok(auth.with_console_service(Arc::new(service)));
    }
    if let Some(seed) = seed {
        let service = edger_orchestrator::ConsoleAuthService::open(db_path).map_err(|err| {
            anyhow::anyhow!("cannot open console store at {}: {err}", db_path.display())
        })?;
        match service.seed_root_if_empty(Some(seed)) {
            Ok(true) => {
                tracing::info!(
                    path = %db_path.display(),
                    "console root user seeded from EDGER_ROOT_PASSWORD_FILE; control-plane auth is not open"
                );
            }
            Ok(false) => {
                tracing::warn!("root user already present; EDGER_ROOT_PASSWORD_FILE ignored");
            }
            Err(err) => {
                anyhow::bail!("cannot seed console root user: {err}")
            }
        }
        return Ok(auth.with_console_service(Arc::new(service)));
    }
    if !db_path.exists() {
        // Open mode legado: sem arquivo, sem semente, sem root key/OIDC.
        return Ok(auth);
    }
    let service = edger_orchestrator::ConsoleAuthService::open(db_path).map_err(|err| {
        anyhow::anyhow!(
            "cannot open existing console store at {}: {err}",
            db_path.display()
        )
    })?;
    match service.has_root_user() {
        Ok(true) => {
            tracing::warn!(
                path = %db_path.display(),
                "console root user present; control-plane auth is not open"
            );
            Ok(auth.with_console_service(Arc::new(service)))
        }
        Ok(false) => {
            // Store sem root: não há credencial de senha — segue open.
            Ok(auth)
        }
        Err(err) => {
            tracing::warn!(code = %err.code, "console root user check failed: {}", err.message);
            anyhow::bail!(
                "cannot verify console root user at {}: {err}",
                db_path.display()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    /// EDG-111: what the binary starts really watches the container and reports
    /// to the events of the server.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_memory_guard_of_the_binary_watches_the_container() {
        use edger_core::Isolate;

        let dir = tempfile::tempdir().unwrap();
        let mb = |mb: u64| (mb * 1024 * 1024).to_string();
        std::fs::write(dir.path().join("memory.max"), mb(1000)).unwrap();
        std::fs::write(dir.path().join("memory.current"), mb(905)).unwrap();
        std::fs::write(dir.path().join("memory.stat"), "").unwrap();
        std::fs::write(
            dir.path().join("index.ts"),
            "Deno.serve(() => new Response('ok'));",
        )
        .unwrap();
        let server = ServerState::new_unready();
        let guard = start_memory_guard(&server, ContainerMemory::at(dir.path()), None);
        let mut config = edger_core::parse_worker_config(&edger_core::WorkerManifest::default());
        config.worker_dir = Some(dir.path().to_path_buf());
        let mut app = DenoProcessIsolate::new()
            .with_per_worker_deno_cache_root(dir.path().join("deno-cache"))
            .with_memory_guard(guard, "app", "1.0.0", None);
        // It may fall while it still loads.
        let _ = app.prepare(&config).await;

        let events = server.operational_events();
        let killed = || {
            let page = events.query(Default::default());
            page.events.iter().any(|event| {
                event.kind == "worker.memory_limit" && event.outcome.as_deref() == Some("container")
            })
        };
        let started = std::time::Instant::now();
        while !killed() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "nobody watches the container"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn the_http_drain_limit_defaults_disables_with_zero_and_flags_invalid_values() {
        use std::time::Duration;
        // Unset: the default, ten seconds, not invalid.
        assert_eq!(
            http_drain_limit(None),
            (Some(Duration::from_millis(10_000)), false)
        );
        // A number is milliseconds (whitespace tolerated).
        assert_eq!(
            http_drain_limit(Some("250")),
            (Some(Duration::from_millis(250)), false)
        );
        assert_eq!(
            http_drain_limit(Some(" 1500 ")),
            (Some(Duration::from_millis(1500)), false)
        );
        // `0` turns the limit off: no deadline, and it is not an invalid value.
        assert_eq!(http_drain_limit(Some("0")), (None, false));
        // Invalid: the default with the invalid flag (the caller logs a warn).
        for bad in ["", "abc", "-1", "1.5", "10s", "99999999999999999999999"] {
            assert_eq!(
                http_drain_limit(Some(bad)),
                (Some(Duration::from_millis(10_000)), true),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn env_flag_default_true_handles_common_false_values() {
        let _guard = env_lock().lock().unwrap();

        for value in ["0", "false", "no", "off"] {
            std::env::set_var("EDGER_CRON_ENABLED", value);
            assert!(!env_flag_default_true("EDGER_CRON_ENABLED"));
        }

        std::env::remove_var("EDGER_CRON_ENABLED");
        assert!(env_flag_default_true("EDGER_CRON_ENABLED"));
    }

    #[test]
    fn tenant_and_weighted_routing_are_explicit_opt_ins() {
        let _guard = env_lock().lock().unwrap();
        for name in [
            "EDGER_TENANT_ROUTING_ENABLED",
            "EDGER_WEIGHTED_ROUTING_ENABLED",
        ] {
            std::env::remove_var(name);
            assert!(!opt_in_flag(name).unwrap());
            std::env::set_var(name, "true");
            assert!(opt_in_flag(name).unwrap());
            std::env::set_var(name, "0");
            assert!(!opt_in_flag(name).unwrap());
            std::env::set_var(name, "maybe");
            assert!(opt_in_flag(name).is_err());
            std::env::remove_var(name);
        }
    }

    // --- EDG-6: compression env reading --------------------------------------

    fn clear_compression_envs() {
        std::env::remove_var("EDGER_COMPRESSION");
        std::env::remove_var("EDGER_COMPRESSION_MIN_BYTES");
        std::env::remove_var("EDGER_COMPRESSION_LEVEL");
    }

    #[test]
    fn compression_env_unset_keeps_defaults() {
        let _guard = env_lock().lock().unwrap();
        clear_compression_envs();
        assert_eq!(compression_config_from_env(), CompressionConfig::default());
    }

    #[test]
    fn compression_env_valid_values_are_applied() {
        let _guard = env_lock().lock().unwrap();
        clear_compression_envs();
        std::env::set_var("EDGER_COMPRESSION", "off");
        std::env::set_var("EDGER_COMPRESSION_MIN_BYTES", "4096");
        std::env::set_var("EDGER_COMPRESSION_LEVEL", "best");
        assert_eq!(
            compression_config_from_env(),
            CompressionConfig {
                enabled: false,
                min_bytes: 4096,
                level: tower_http::compression::CompressionLevel::Best,
            }
        );
        // Precise level via integer.
        std::env::set_var("EDGER_COMPRESSION", "ON");
        std::env::set_var("EDGER_COMPRESSION_LEVEL", "11");
        assert_eq!(
            compression_config_from_env(),
            CompressionConfig {
                enabled: true,
                min_bytes: 4096,
                level: tower_http::compression::CompressionLevel::Precise(11),
            }
        );
        clear_compression_envs();
    }

    #[test]
    fn compression_env_invalid_values_fall_back_to_defaults() {
        let _guard = env_lock().lock().unwrap();
        clear_compression_envs();
        std::env::set_var("EDGER_COMPRESSION", "maybe");
        std::env::set_var("EDGER_COMPRESSION_MIN_BYTES", "-3");
        std::env::set_var("EDGER_COMPRESSION_LEVEL", "maximum");
        assert_eq!(compression_config_from_env(), CompressionConfig::default());
        clear_compression_envs();
    }

    #[test]
    fn compression_env_invalid_values_mix_with_valid_ones() {
        let _guard = env_lock().lock().unwrap();
        clear_compression_envs();
        std::env::set_var("EDGER_COMPRESSION", "off");
        std::env::set_var("EDGER_COMPRESSION_MIN_BYTES", "not-a-number");
        std::env::set_var("EDGER_COMPRESSION_LEVEL", "fastest");
        assert_eq!(
            compression_config_from_env(),
            CompressionConfig {
                enabled: false,
                min_bytes: MIN_COMPRESSIBLE_BYTES,
                level: tower_http::compression::CompressionLevel::Fastest,
            }
        );
        clear_compression_envs();
    }

    // --- EDG-98: version retention env reading ------------------------------

    #[test]
    fn auto_disable_old_versions_env_defaults_on_and_off_disables() {
        const VAR: &str = "EDGER_AUTO_DISABLE_OLD_VERSIONS";
        let _guard = env_lock().lock().unwrap();
        std::env::remove_var(VAR);
        assert!(auto_disable_old_versions_from_env());
        for (raw, expected) in [
            ("off", false),
            (" OFF ", false),
            ("on", true),
            ("false", true),
            ("", true),
        ] {
            std::env::set_var(VAR, raw);
            assert_eq!(auto_disable_old_versions_from_env(), expected, "{raw:?}");
        }
        std::env::remove_var(VAR);
    }

    // --- P1: open mode + senha como credencial (wire_console_open_mode) ---

    const STRONG_PW: &str = "Str0ng!Passw0rd";
    const STRONG_PW_2: &str = "An0ther!Passw0rd";

    fn open_mode_auth() -> ControlAuth {
        ControlAuth::new(edger_orchestrator::ControlAuthConfig::default())
    }

    #[test]
    fn root_username_setting_defaults_only_on_absent_or_empty() {
        assert_eq!(
            root_username_setting(Err(std::env::VarError::NotPresent)).unwrap(),
            "root"
        );
        assert_eq!(root_username_setting(Ok("  ".to_string())).unwrap(), "root");
        assert_eq!(
            root_username_setting(Ok(" boss ".to_string())).unwrap(),
            "boss"
        );
        use std::os::unix::ffi::OsStringExt;
        let err = root_username_setting(Err(std::env::VarError::NotUnicode(
            std::ffi::OsString::from_vec(vec![0xff]),
        )))
        .unwrap_err();
        assert!(err.to_string().contains("EDGER_ROOT_USERNAME"), "{err}");
    }

    #[test]
    fn password_only_fresh_db_seeds_root_and_closes_gate() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api-keys.db");
        let auth = wire_console_open_mode(open_mode_auth(), &db, Some(STRONG_PW), "root").unwrap();
        // Senha única: o gate FECHA e o login do root funciona.
        assert!(!auth.is_open(), "senha única precisa fechar o gate");
        let service = auth.console_service().unwrap().clone();
        assert!(service
            .login(std::net::IpAddr::from([10u8, 0, 0, 1]), "root", STRONG_PW)
            .is_ok());
    }

    #[tokio::test]
    async fn password_only_admin_without_credential_is_unauthenticated() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api-keys.db");
        let auth = wire_console_open_mode(open_mode_auth(), &db, Some(STRONG_PW), "root").unwrap();
        // Sem credencial nenhuma o request não autentica — o pipeline mapeia
        // `None` para 401 nos endpoints admin (não é open mode).
        assert!(auth
            .authenticate_headers(&axum::http::HeaderMap::new())
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn password_only_existing_root_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api-keys.db");
        // Boot anterior já semeou root com outra senha.
        let boot = edger_orchestrator::ConsoleAuthService::open(&db).unwrap();
        boot.seed_root_if_empty(Some(STRONG_PW_2)).unwrap();
        let auth = wire_console_open_mode(open_mode_auth(), &db, Some(STRONG_PW), "root").unwrap();
        assert!(!auth.is_open());
        let service = auth.console_service().unwrap().clone();
        let ip = std::net::IpAddr::from([10u8, 0, 0, 2]);
        assert!(service.login(ip, "root", STRONG_PW_2).is_ok());
        // A semente nova NÃO substitui a senha existente.
        assert!(service.login(ip, "root", STRONG_PW).is_err());
    }

    #[test]
    fn corrupted_existing_db_fails_boot_without_other_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api-keys.db");
        // Arquivo pré-existente que NÃO é um SQLite válido (volume corrompido).
        std::fs::write(&db, b"this is not a sqlite database at all").unwrap();
        // Sem semente e sem root key/OIDC: NUNCA pode degradar para open.
        let result = wire_console_open_mode(open_mode_auth(), &db, None, "root");
        assert!(
            result.is_err(),
            "DB corrompido precisa falhar o boot, não abrir admin"
        );
        // Erro sem expor conteúdo do banco.
        let message = match result {
            Err(err) => err.to_string(),
            Ok(_) => panic!("esperava falha de boot"),
        };
        assert!(!message.contains("not a sqlite"));
    }

    #[test]
    fn no_file_and_no_seed_preserves_legacy_open_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api-keys.db");
        let auth = wire_console_open_mode(open_mode_auth(), &db, None, "root").unwrap();
        assert!(
            auth.is_open(),
            "sem nenhuma credencial segue open mode legado"
        );
        assert!(auth.console_service().is_none());
    }

    // (EDG-9) The lifecycle consumer must PRESERVE the reason and the drain
    // sub-cause on the operational surface: `stream_abandoned_drained` on
    // reuse (the DrainCompleted event) and `stream_abandoned_recycled`
    // WITH the sub-cause on recycle (the Terminated event) — the serialized
    // operational event is what an operator sees.
    #[test]
    fn lifecycle_reason_and_detail_reach_the_serialized_operational_event() {
        use edger_orchestrator::observability::OperationalEventQuery;

        let worker_ref = edger_core::create_worker_ref(
            std::path::PathBuf::from("/workers/lifecycle-cause"),
            edger_core::WorkerManifest {
                name: "lifecycle-cause".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let store = OperationalStore::default();

        // Reuse: the pool's completion ran after the EDG-9 drain finished —
        // the cancel end carries its sub-cause (slice 2).
        record_lifecycle_event(
            &store,
            WorkerLifecycleEvent {
                kind: WorkerLifecycleEventKind::DrainCompleted,
                worker_ref: worker_ref.clone(),
                process_id: None,
                request_id: None,
                drained_count: None,
                duration_ms: Some(12),
                timeout_ms: None,
                status: None,
                reason: "stream_abandoned_drained",
                detail: Some("cancelled"),
            },
        );
        // Recycle: the drain stopped at the byte limit.
        record_lifecycle_event(
            &store,
            WorkerLifecycleEvent {
                kind: WorkerLifecycleEventKind::Terminated,
                worker_ref: worker_ref.clone(),
                process_id: Some("proc-1".into()),
                request_id: None,
                drained_count: None,
                duration_ms: Some(34),
                timeout_ms: None,
                status: None,
                reason: "stream_abandoned_recycled",
                detail: Some("bytes_limit"),
            },
        );

        let page = store.query(OperationalEventQuery::default());
        let json = serde_json::to_string(&page.events).unwrap();

        // The old fields stay intact.
        assert!(json.contains("\"kind\":\"process.drain.completed\""));
        assert!(json.contains("\"outcome\":\"completed\""));
        assert!(json.contains("\"kind\":\"process.terminated\""));
        assert!(json.contains("\"outcome\":\"stream_abandoned_recycled\""));
        // (EDG-9) reason and sub-cause now ride the operational event.
        assert!(
            json.contains("stream_abandoned_drained"),
            "the reuse reason must reach the serialized event: {json}"
        );
        assert!(
            json.contains("\"code\":\"bytes_limit\""),
            "the recycle sub-cause must reach the serialized event: {json}"
        );
        assert!(
            json.contains("\"message\":\"cancelled\""),
            "the cancel sub-cause must reach the serialized event: {json}"
        );

        // And the fields are on the RIGHT events (not just somewhere).
        let drained = page
            .events
            .iter()
            .find(|event| event.kind == "process.drain.completed")
            .expect("drain completed event");
        assert_eq!(drained.code.as_deref(), Some("stream_abandoned_drained"));
        // (EDG-9 slice 2, amended) The reason AND the sub-cause ride the
        // SAME event: the reason keeps the code slot, the sub-cause rides
        // the message (the same plain detail string `Terminated` puts in
        // its code) — even with `drained_count: None`.
        assert_eq!(
            drained.message.as_deref(),
            Some("cancelled"),
            "the cancel sub-cause must be preserved on the drain-completed event"
        );
        let terminated = page
            .events
            .iter()
            .find(|event| event.kind == "process.terminated")
            .expect("terminated event");
        assert_eq!(
            terminated.outcome.as_deref(),
            Some("stream_abandoned_recycled")
        );
        assert_eq!(terminated.code.as_deref(), Some("bytes_limit"));
    }

    #[test]
    fn max_duration_lifecycle_event_keeps_stream_identity_and_outcome() {
        use edger_orchestrator::observability::OperationalEventQuery;

        let mut worker_ref = edger_core::create_worker_ref(
            std::path::PathBuf::from("/workers/max-duration"),
            edger_core::WorkerManifest {
                name: "max-duration".into(),
                version: Some("1.2.3".into()),
                ..Default::default()
            },
        )
        .unwrap();
        worker_ref.namespace = Some("tenant-a".into());
        let store = OperationalStore::default();

        record_lifecycle_event(
            &store,
            WorkerLifecycleEvent {
                kind: WorkerLifecycleEventKind::StreamMaxDuration,
                worker_ref,
                process_id: Some("instance-42".into()),
                request_id: Some("request-7".into()),
                drained_count: None,
                duration_ms: Some(1_001),
                timeout_ms: None,
                status: None,
                reason: "stream_max_duration_drained",
                detail: Some("cancelled"),
            },
        );

        let page = store.query(OperationalEventQuery::default());
        assert_eq!(page.events.len(), 1);
        let event = &page.events[0];
        assert_eq!(event.kind, "stream.max_duration");
        assert_eq!(event.level, OperationalEventLevel::Warn);
        assert_eq!(event.namespace.as_deref(), Some("tenant-a"));
        assert_eq!(event.worker.as_deref(), Some("max-duration"));
        assert_eq!(event.version.as_deref(), Some("1.2.3"));
        assert_eq!(event.process_id.as_deref(), Some("instance-42"));
        assert_eq!(event.request_id.as_deref(), Some("request-7"));
        assert_eq!(event.duration_ms, Some(1_001));
        assert_eq!(event.outcome.as_deref(), Some("cancelled"));
        assert!(
            event.message.is_none(),
            "the max-duration cut has no per-frame timeout to carry"
        );
    }

    #[test]
    fn frame_timeout_lifecycle_event_keeps_stream_identity_and_timeout() {
        use edger_orchestrator::observability::OperationalEventQuery;

        let mut worker_ref = edger_core::create_worker_ref(
            std::path::PathBuf::from("/workers/frame-timeout"),
            edger_core::WorkerManifest {
                name: "frame-timeout".into(),
                version: Some("1.2.3".into()),
                ..Default::default()
            },
        )
        .unwrap();
        worker_ref.namespace = Some("tenant-a".into());
        let store = OperationalStore::default();

        record_lifecycle_event(
            &store,
            WorkerLifecycleEvent {
                kind: WorkerLifecycleEventKind::StreamFrameTimeout,
                worker_ref,
                process_id: Some("instance-43".into()),
                request_id: Some("request-8".into()),
                drained_count: None,
                duration_ms: Some(2_001),
                timeout_ms: Some(2_000),
                status: None,
                reason: "stream_frame_timeout_drained",
                detail: Some("cancelled"),
            },
        );

        let page = store.query(OperationalEventQuery::default());
        assert_eq!(page.events.len(), 1);
        let event = &page.events[0];
        assert_eq!(event.kind, "stream.frame_timeout");
        assert_eq!(event.level, OperationalEventLevel::Warn);
        assert_eq!(event.namespace.as_deref(), Some("tenant-a"));
        assert_eq!(event.worker.as_deref(), Some("frame-timeout"));
        assert_eq!(event.version.as_deref(), Some("1.2.3"));
        assert_eq!(event.process_id.as_deref(), Some("instance-43"));
        assert_eq!(event.request_id.as_deref(), Some("request-8"));
        assert_eq!(event.duration_ms, Some(2_001));
        assert_eq!(
            event.timeout_ms,
            Some(2_000),
            "the per-frame timeout is a structured event field"
        );
        assert_eq!(event.outcome.as_deref(), Some("cancelled"));
        assert_eq!(
            event.message.as_deref(),
            Some("per-frame timeout 2000 ms"),
            "the per-frame timeout rides the message slot"
        );
    }

    // (EDG-19) The pool's warmup lifecycle event maps to the `worker.warmup`
    // operational event: `ok` is `info` with the answered status, a
    // non-2xx/3xx answer is `warn` with outcome `status`, and a dispatch
    // error is `warn` with outcome `failed` and no status. All three carry
    // the worker, version, process and the `warmup-<uuid>` request id.
    #[test]
    fn warmup_lifecycle_event_maps_to_worker_warmup_with_level_outcome_and_status() {
        use edger_orchestrator::observability::OperationalEventQuery;

        let mut worker_ref = edger_core::create_worker_ref(
            std::path::PathBuf::from("/workers/warmup-event"),
            edger_core::WorkerManifest {
                name: "warmup-event".into(),
                version: Some("1.0.0".into()),
                ..Default::default()
            },
        )
        .unwrap();
        worker_ref.namespace = Some("tenant-a".into());
        let store = OperationalStore::default();

        for (reason, status) in [("ok", Some(200)), ("status", Some(503)), ("failed", None)] {
            record_lifecycle_event(
                &store,
                WorkerLifecycleEvent {
                    kind: WorkerLifecycleEventKind::Warmup,
                    worker_ref: worker_ref.clone(),
                    process_id: Some("instance-50".into()),
                    request_id: Some("warmup-9f2c1a".into()),
                    drained_count: None,
                    duration_ms: Some(69),
                    timeout_ms: None,
                    status,
                    reason,
                    detail: None,
                },
            );
        }

        let page = store.query(OperationalEventQuery::default());
        assert_eq!(page.events.len(), 3);
        let by_outcome = |outcome: &str| {
            page.events
                .iter()
                .find(|event| event.outcome.as_deref() == Some(outcome))
                .unwrap_or_else(|| panic!("missing outcome {outcome}"))
        };
        for event in &page.events {
            assert_eq!(event.kind, "worker.warmup");
            assert_eq!(event.namespace.as_deref(), Some("tenant-a"));
            assert_eq!(event.worker.as_deref(), Some("warmup-event"));
            assert_eq!(event.version.as_deref(), Some("1.0.0"));
            assert_eq!(event.process_id.as_deref(), Some("instance-50"));
            assert_eq!(event.request_id.as_deref(), Some("warmup-9f2c1a"));
            assert_eq!(event.duration_ms, Some(69));
        }
        let ok = by_outcome("ok");
        assert_eq!(ok.level, OperationalEventLevel::Info, "ok is info");
        assert_eq!(ok.status, Some(200), "the answered status is structured");
        let status = by_outcome("status");
        assert_eq!(
            status.level,
            OperationalEventLevel::Warn,
            "a non-2xx/3xx answer is warn"
        );
        assert_eq!(status.status, Some(503));
        let failed = by_outcome("failed");
        assert_eq!(
            failed.level,
            OperationalEventLevel::Warn,
            "a dispatch error is warn"
        );
        assert_eq!(failed.status, None, "a dispatch error has no HTTP status");
    }
}
