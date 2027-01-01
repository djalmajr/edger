//! (EDG-221) O histórico de mudanças de um app pela pipeline real: a linha
//! que cada install/promote/delete deixa, quem fez e por onde (sessão da
//! console, MCP, key, root), a nota, a paginação e os erros da rota de
//! listagem. Nada aqui fala com o store por dentro: tudo entra e sai pelas
//! rotas.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use edger_core::Isolate;
use edger_isolation::DenoIsolate;
use edger_orchestrator::app_secrets::AppSecretVault;
use edger_orchestrator::console_auth::ConsoleAuthService;
use edger_orchestrator::deployments::DeploymentStore;
use edger_orchestrator::{
    build_pipeline, load_manifests_from_roots, ApiKeyService, ControlAuth, OrchestratorState,
    ServerState,
};
use edger_worker::{IsolateFactory, PoolConfig, WorkerPool};
use serde_json::{json, Value};
use tower::{Service, ServiceExt};

const ROOT_KEY: &str = "test-root";
const ROOT_PASSWORD: &str = "Str0ng!Passw0rd";
const OPERADOR_PASSWORD: &str = "Op3rator!Passw0rd";

struct StubFactory;

impl IsolateFactory for StubFactory {
    fn create_isolate(&self, _worker_ref: &edger_core::WorkerRef) -> Box<dyn Isolate> {
        Box::new(DenoIsolate::new())
    }
}

struct Fixture {
    app: Router,
    db: PathBuf,
    _root: tempfile::TempDir,
    // As raízes do núcleo (EDG-107): um cPanel instalado a direito precisa
    // delas, como em `deploy_install`; os outros apps vão na raiz de usuário.
    _bundled: tempfile::TempDir,
    _overlay: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let bundled = tempfile::tempdir().unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let db = root.path().join(".edger/deployments.db");
    let server = ServerState::new_unready();
    let pool = WorkerPool::with_factory(PoolConfig::default(), Arc::new(StubFactory));
    server.mark_ready(pool.clone());
    server.set_deployments(DeploymentStore::new_at(db.clone()));
    std::fs::create_dir_all(root.path().join(".edger")).unwrap();
    let vault = AppSecretVault::open(
        root.path().join(".edger/app-secrets.db"),
        zeroize::Zeroizing::new([42; 32]),
    );
    server.set_app_secrets(Arc::new(vault.unwrap()));
    let console = Arc::new(ConsoleAuthService::in_memory().unwrap());
    console.seed_root_if_empty(Some(ROOT_PASSWORD)).unwrap();
    let state = OrchestratorState {
        server,
        pool,
        index: load_manifests_from_roots(
            &[bundled.path().to_path_buf()],
            Some(&overlay.path().to_path_buf()),
            &[root.path().to_path_buf()],
        )
        .unwrap(),
        auth: ControlAuth::with_static_key(ROOT_KEY)
            .with_key_service(Arc::new(ApiKeyService::in_memory().unwrap()))
            .with_console_service(console),
    };
    Fixture {
        app: build_pipeline(state),
        db,
        _root: root,
        _bundled: bundled,
        _overlay: overlay,
    }
}

#[allow(clippy::too_many_arguments)]
async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value, String) {
    let mut make = app
        .clone()
        .into_make_service_with_connect_info::<SocketAddr>();
    let service = make
        .call(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            54321,
        ))
        .await
        .unwrap();
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "edger.local");
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let response = service
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json, text)
}

async fn get(app: &Router, uri: &str, bearer: &str) -> (StatusCode, Value, String) {
    request(app, "GET", uri, Some(bearer), None, Vec::new()).await
}

async fn install(
    app: &Router,
    bearer: &str,
    zip: Vec<u8>,
    query: &str,
) -> (StatusCode, Value, String) {
    request(
        app,
        "POST",
        &format!("/api/admin/workers/install{query}"),
        Some(bearer),
        Some("application/zip"),
        zip,
    )
    .await
}

async fn history(app: &Router, bearer: &str, name: &str) -> (StatusCode, Value, String) {
    get(
        app,
        &format!("/api/admin/workers/{name}/deployments"),
        bearer,
    )
    .await
}

async fn login(app: &Router, username: &str, password: &str) -> Value {
    let (status, payload, text) = request(
        app,
        "POST",
        "/api/admin/login",
        None,
        Some("application/json"),
        serde_json::to_vec(&json!({"username": username, "password": password})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    payload
}

async fn create_key(app: &Router, name: &str, permissions: &[&str], workers: &[&str]) -> String {
    let mut body = json!({"name": name, "permissions": permissions});
    if !workers.is_empty() {
        body["workers"] = json!(workers);
    }
    let (status, payload, text) = request(
        app,
        "POST",
        "/api/admin/keys",
        Some(ROOT_KEY),
        Some("application/json"),
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    payload["rawKey"].as_str().unwrap().to_string()
}

fn app_zip(name: &str, version: &str) -> Vec<u8> {
    app_zip_with(name, version, "")
}

fn app_zip_with(name: &str, version: &str, extra_manifest: &str) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("manifest.yaml", options).unwrap();
        std::io::Write::write_all(
            &mut writer,
            format!(
                "name: {name}\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n{extra_manifest}"
            )
            .as_bytes(),
        )
        .unwrap();
        writer.start_file("index.ts", options).unwrap();
        std::io::Write::write_all(&mut writer, b"Deno.serve(() => new Response(\"body\"));")
            .unwrap();
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn zip_app(version: &str) -> Vec<u8> {
    app_zip("zip-app", version)
}

/// A página pedida: `deployments` da mais nova para a mais antiga.
fn rows(page: &Value) -> Vec<Value> {
    page["deployments"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn publish_switch_and_removal_each_leave_their_row() {
    let fixture = fixture();
    let app = &fixture.app;

    // Primeira instalação: publica, não substitui nada.
    let (status, body, text) =
        install(app, ROOT_KEY, zip_app("1.0.0"), "?note=first%20publish").await;
    assert_eq!(status, StatusCode::CREATED, "{text} {body}");
    // `no-store`: a resposta é a auditoria do estado de agora.
    let mut make = app
        .clone()
        .into_make_service_with_connect_info::<SocketAddr>();
    let service = make
        .call(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            54321,
        ))
        .await
        .unwrap();
    let response = service
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/admin/workers/zip-app/deployments")
                .header("host", "edger.local")
                .header("authorization", format!("Bearer {ROOT_KEY}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "a listagem do histórico não é cacheável"
    );
    drop(response);
    let (status, page, text) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(page["defaultVersion"], "1.0.0");
    assert_eq!(page["unrecorded"], json!([]));
    assert!(page["next"].is_null(), "uma linha não é página cheia");
    let first = rows(&page)[0].clone();
    assert_eq!(first["action"], "published");
    assert_eq!(first["version"], "1.0.0");
    assert!(
        first["previousDefault"].is_null(),
        "a primeira publicação não substitui a si mesma: {first}"
    );
    assert_eq!(first["default"], "1.0.0");
    assert_eq!(first["note"], "first publish");
    assert_eq!(first["installed"], true);
    assert_eq!(first["actor"]["kind"], "root");
    assert_eq!(first["actor"]["name"], "root");
    assert_eq!(first["via"], "api", "a token root é o API comum");
    assert!(first["at"].as_str().unwrap().ends_with('Z'));

    // Versão nova sobre um default que está de pé: a linha diz o que deixou.
    let (status, body, text) = install(app, ROOT_KEY, zip_app("1.1.0"), "").await;
    assert_eq!(status, StatusCode::CREATED, "{text} {body}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["version"], "1.1.0");
    assert_eq!(newest["previousDefault"], "1.0.0");
    assert_eq!(newest["default"], "1.1.0");

    // Promover para o default corrente não move nada: nenhuma linha.
    let row_count = rows(&page).len();
    let (status, _, text) = request(
        app,
        "POST",
        "/api/admin/workers/zip-app/promote?version=1.1.0",
        Some(ROOT_KEY),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(
        rows(&page).len(),
        row_count,
        "promover para si mesmo: {page}"
    );

    // Mudar o default deixa `switched`, mesmo para uma versão mais antiga.
    request(
        app,
        "POST",
        "/api/admin/workers/zip-app/promote?version=1.0.0",
        Some(ROOT_KEY),
        None,
        Vec::new(),
    )
    .await;
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched");
    assert_eq!(newest["version"], "1.0.0");
    assert_eq!(newest["previousDefault"], "1.1.0");
    assert_eq!(newest["default"], "1.0.0");

    // Remoção: uma linha por versão que saiu, sem default depois.
    let (status, _, text) = request(
        app,
        "DELETE",
        "/api/admin/workers/zip-app",
        Some(ROOT_KEY),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, page, text) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(page["defaultVersion"], Value::Null);
    assert_eq!(page["unrecorded"], json!([]));
    let mut left: Vec<String> = rows(&page)
        .into_iter()
        .filter(|row| row["action"] == "removed")
        .map(|row| row["version"].as_str().unwrap().to_string())
        .collect();
    left.sort_unstable();
    assert_eq!(left, vec!["1.0.0", "1.1.0"], "uma linha por versão: {page}");
    for row in rows(&page).iter().filter(|row| row["action"] == "removed") {
        assert_eq!(row["installed"], false);
        assert_eq!(row["default"], Value::Null);
    }

    // App desconhecido: 404, não histórico vazio.
    let (status, missing, _) = history(app, ROOT_KEY, "no-app").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["code"], "NOT_FOUND");
}

#[tokio::test]
async fn a_staged_or_older_install_rows_the_default_that_stands() {
    let fixture = fixture();
    let app = &fixture.app;

    // staged: publica sem tocar no default — a linha não inventa troca.
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;
    install(app, ROOT_KEY, zip_app("1.1.0"), "?staged=true").await;
    let (_, page, text) = history(app, ROOT_KEY, "zip-app").await;
    let staged = rows(&page)
        .into_iter()
        .find(|row| row["version"] == "1.1.0")
        .unwrap();
    assert_eq!(staged["action"], "published", "{text}");
    assert_eq!(
        staged["previousDefault"], "1.0.0",
        "a staged não substituiu nada: {staged}"
    );
    assert_eq!(staged["default"], "1.0.0");

    // Primeira instalação staged: sem default antes nem depois.
    let other = app_zip("fresh-app", "1.0.0");
    install(app, ROOT_KEY, other, "?staged=true").await;
    let (_, page, _) = history(app, ROOT_KEY, "fresh-app").await;
    let row = rows(&page)[0].clone();
    assert!(row["previousDefault"].is_null(), "{row}");
    assert!(row["default"].is_null(), "a staged não serve ainda: {row}");

    // cPanel mais antigo que o ativo: fica inativo, o default é o que está.
    install(app, ROOT_KEY, app_zip("cpanel", "2.0.0"), "").await;
    let (status, body, text) = install(app, ROOT_KEY, app_zip("cpanel", "1.0.0"), "").await;
    assert_eq!(status, StatusCode::CREATED, "{text} {body}");
    assert_eq!(body["activation"], "inactive", "{body}");
    let (_, page, _) = history(app, ROOT_KEY, "cpanel").await;
    let older = rows(&page)[0].clone();
    assert_eq!(older["version"], "1.0.0");
    assert_eq!(
        older["previousDefault"], "2.0.0",
        "a inativa não moveu o default: {older}"
    );
    assert_eq!(older["default"], "2.0.0");
}

#[tokio::test]
async fn a_refused_change_leaves_no_row_and_a_bad_note_writes_nothing() {
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;

    // Pacote inválido: nada novo no histórico.
    let (status, _, _) = install(app, ROOT_KEY, b"not a zip".to_vec(), "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Promote inválido: nada novo no histórico.
    let (status, _, _) = request(
        app,
        "POST",
        "/api/admin/workers/zip-app/promote?version=9.9.9",
        Some(ROOT_KEY),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Nota com mais de 200 caracteres: 400 ANTES de qualquer escrita — nem
    // pacote no disco, nem linha.
    let long_note = "n".repeat(201);
    let (status, refused, _) = install(
        app,
        ROOT_KEY,
        zip_app("1.1.0"),
        &format!("?note={long_note}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["code"], "VALIDATION_ERROR");
    // Nota com caractere de controle: idem.
    let (status, refused, _) = install(app, ROOT_KEY, zip_app("1.1.0"), "?note=bad%0Anote").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    // Instalação que cai DEPOIS de entrar no índice (a versão de um segredo
    // pinada não está no cofre, e o cofre não existe): o desfazer leva a
    // linha embora junto — a linha nasce depois do resultado conhecido.
    let pinning = app_zip_with(
        "zip-app",
        "1.1.0",
        "secrets:\n- DEPLOY_PROBE\nsecretVersions:\n  DEPLOY_PROBE: 3\n",
    );
    let (status, refused, _) = install(app, ROOT_KEY, pinning, "").await;
    assert_ne!(
        status,
        StatusCode::CREATED,
        "install deveria falhar: {refused}"
    );
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(rows(&page).len(), 1, "só a primeira mudança: {page}");
    assert_eq!(page["unrecorded"], json!([]), "nada entrou no índice");

    // Nota vazia não é nota; nota aparada entra aparada.
    install(app, ROOT_KEY, zip_app("1.1.0"), "?note=%20%20hello%20%20").await;
    install(app, ROOT_KEY, zip_app("1.2.0"), "?note=%20").await;
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let with_note = rows(&page)
        .into_iter()
        .find(|row| row["version"] == "1.1.0")
        .unwrap();
    assert_eq!(with_note["note"], "hello");
    let without = rows(&page)
        .into_iter()
        .find(|row| row["version"] == "1.2.0")
        .unwrap();
    assert!(without["note"].is_null(), "nota vazia: {without}");
}

#[tokio::test]
async fn a_console_session_is_console_for_root_and_for_a_user() {
    let fixture = fixture();
    let app = &fixture.app;

    // O root da console tem o principal do root, e mesmo assim é console.
    let root_session = login(app, "root", ROOT_PASSWORD).await;
    let root_token = root_session["token"].as_str().unwrap();
    assert!(
        root_token.starts_with("ses-"),
        "sessão de verdade: {root_session}"
    );
    install(app, root_token, zip_app("1.0.0"), "").await;
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let row = rows(&page)[0].clone();
    assert_eq!(row["actor"]["kind"], "root", "{row}");
    assert_eq!(row["actor"]["name"], "root");
    assert_eq!(row["via"], "console", "a conta que mais publica: {row}");

    // Uma usuária da console é uma pessoa.
    let (status, _, text) = request(
        app,
        "POST",
        "/api/admin/users",
        Some(ROOT_KEY),
        Some("application/json"),
        serde_json::to_vec(&json!({
            "username": "operador",
            "password": OPERADOR_PASSWORD,
            "role": "operator",
            "permissions": ["workers:install", "workers:read"],
            "namespaces": ["*"],
            "workers": ["*"],
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let mut payload = login(app, "operador", OPERADOR_PASSWORD).await;
    assert_eq!(payload["mustChangePassword"], true, "{payload}");
    // O gate obriga a trocar a senha antes de publicar; a troca roda a sessão.
    let (status, changed, text) = request(
        app,
        "POST",
        "/api/admin/me/password",
        Some(payload["token"].as_str().unwrap()),
        Some("application/json"),
        serde_json::to_vec(&json!({
            "current": OPERADOR_PASSWORD,
            "new": "Op3rator!Passw0rd2",
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    payload = changed;
    let operator_token = payload["token"].as_str().unwrap();
    install(app, operator_token, zip_app("1.1.0"), "").await;
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let row = rows(&page)[0].clone();
    assert_eq!(row["version"], "1.1.0");
    assert_eq!(row["actor"]["kind"], "user", "{row}");
    assert_eq!(row["actor"]["name"], "operador");
    assert_eq!(row["via"], "console");

    // Quem lê pela mesma sessão vê os nomes todos.
    let (status, page, text) = history(app, root_token, "zip-app").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        rows(&page)[0]["actor"]["name"],
        "operador",
        "uma sessão vê as pessoas: {page}"
    );
}

#[tokio::test]
async fn an_install_through_mcp_is_never_api() {
    let fixture = fixture();
    let app = &fixture.app;
    let key = create_key(app, "ci-mcp", &["workers:install", "workers:read"], &[]).await;
    let zip = BASE64.encode(zip_app("1.0.0"));
    let (status, body) = {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "edger.install_worker",
                "arguments": {"zipBase64": zip, "note": "by mcp"},
            },
        });
        let (status, body, _text) = request(
            app,
            "POST",
            "/api/mcp",
            Some(&key),
            Some("application/json"),
            serde_json::to_vec(&payload).unwrap(),
        )
        .await;
        (status, body)
    };
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["isError"], false, "{body}");
    let (_, page, text) = history(app, ROOT_KEY, "zip-app").await;
    let row = rows(&page)[0].clone();
    assert_eq!(row["action"], "published", "{text}");
    assert_eq!(row["via"], "mcp", "o canal é a verdade: {row}");
    assert_eq!(row["actor"]["kind"], "key");
    assert_eq!(row["actor"]["name"], "ci-mcp");
    assert_eq!(row["note"], "by mcp", "a nota passa pelo MCP: {row}");
}

#[tokio::test]
async fn a_key_reader_only_sees_its_own_key_even_under_the_same_name() {
    let fixture = fixture();
    let app = &fixture.app;
    // Duas keys com o MESMO nome: quem identifica é o número.
    let installer = create_key(app, "ci", &["workers:install", "workers:read"], &[]).await;
    let reader = create_key(app, "ci", &["workers:read"], &[]).await;
    let outsider = create_key(app, "other", &["workers:read"], &["other-app"]).await;

    install(app, &installer, zip_app("1.0.0"), "").await;

    // A dona vê o nome dela; a outra, que tem o mesmo nome, não vê nada.
    let (_, page, _) = history(app, &installer, "zip-app").await;
    assert_eq!(rows(&page)[0]["actor"]["name"], "ci");
    let (status, page, text) = history(app, &reader, "zip-app").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        rows(&page)[0]["actor"]["name"].is_null(),
        "a key vê só a própria key: {page}"
    );
    assert_eq!(rows(&page)[0]["actor"]["kind"], "key");
    // O escopo de recurso vale para a rota nova como para as outras.
    let (status, denied, _) = history(app, &outsider, "zip-app").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["code"], "FORBIDDEN");
}

#[tokio::test]
async fn the_page_only_names_a_cursor_when_an_older_row_exists() {
    let fixture = fixture();
    let app = &fixture.app;
    for version in ["1.0.0", "1.0.1", "1.0.2", "1.0.3"] {
        let (status, _, _) = install(app, ROOT_KEY, zip_app(version), "").await;
        assert_eq!(status, StatusCode::CREATED, "{version}");
    }

    // Quatro linhas, páginas de duas: a segunda é cheia e é a última.
    let (status, page, text) = get(
        app,
        "/api/admin/workers/zip-app/deployments?limit=2",
        ROOT_KEY,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let first = rows(&page);
    assert_eq!(first.len(), 2);
    assert_eq!(first[0]["version"], "1.0.3", "da mais nova: {page}");
    assert_eq!(first[1]["version"], "1.0.2");
    let next = page["next"].as_i64().expect("ainda há mais antigas");
    assert_eq!(next, first[1]["id"].as_i64().unwrap());

    let (_, page, _text) = get(
        app,
        &format!("/api/admin/workers/zip-app/deployments?limit=2&before={next}"),
        ROOT_KEY,
    )
    .await;
    let second = rows(&page);
    assert_eq!(second.len(), 2, "a última página cheia: {page}");
    assert_eq!(second[0]["version"], "1.0.1");
    assert_eq!(second[1]["version"], "1.0.0");
    assert!(
        page["next"].is_null(),
        "página cheia sem mais nada não anuncia cursor: {page}"
    );
    // O cursor da última página andada não repete nem pula nada.
    let last_id = second[1]["id"].as_i64().unwrap();
    let (_, page, _) = get(
        app,
        &format!("/api/admin/workers/zip-app/deployments?before={last_id}"),
        ROOT_KEY,
    )
    .await;
    assert!(rows(&page).is_empty(), "andada até o fim: {page}");

    // Parâmetros inválidos.
    for uri in [
        "/api/admin/workers/zip-app/deployments?limit=0",
        "/api/admin/workers/zip-app/deployments?limit=101",
        "/api/admin/workers/zip-app/deployments?before=0",
    ] {
        let (status, refused, _) = get(app, uri, ROOT_KEY).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(refused["code"], "VALIDATION_ERROR");
    }
}

#[tokio::test]
async fn unrecorded_lists_the_versions_no_row_covers_newest_first() {
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;

    // Duas versões postas no disco por fora, sem linha nenhuma.
    for version in ["2.0.0", "3.0.0"] {
        let dir = fixture._root.path().join(format!("zip-app@{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.yaml"),
            format!("name: zip-app\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("index.ts"),
            b"Deno.serve(() => new Response(\"x\"));",
        )
        .unwrap();
    }
    let (status, report, text) = request(
        app,
        "POST",
        "/api/admin/workers/rescan",
        Some(ROOT_KEY),
        Some("application/json"),
        serde_json::to_vec(&json!({"dryRun": false})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text} {report}");

    let (_, page, text) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(
        page["unrecorded"],
        json!(["3.0.0", "2.0.0"]),
        "da mais nova para a mais antiga: {page} {text}"
    );
    let published = rows(&page)
        .into_iter()
        .find(|row| row["version"] == "1.0.0")
        .unwrap();
    assert_eq!(published["installed"], true);
    // As versões de fora ainda não têm linha nenhuma.
    assert!(rows(&page)
        .iter()
        .all(|row| row["version"] != "2.0.0" && row["version"] != "3.0.0"));
}

#[tokio::test]
async fn one_request_tells_what_put_each_live_version_in_its_place() {
    let fixture = fixture();
    let app = &fixture.app;
    let live = |body: &Value| body["live"].as_array().unwrap().clone();
    let (status, body, text) = get(app, "/api/admin/deployments", ROOT_KEY).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(live(&body), Vec::<Value>::new(), "no app, no history");

    let installer = create_key(app, "ci", &["workers:install", "workers:read"], &[]).await;
    install(app, &installer, zip_app("1.0.0"), "").await;
    install(app, &installer, zip_app("1.1.0"), "?note=second").await;
    install(app, &installer, app_zip("other-app", "3.0.0"), "").await;
    let (_, body, _) = get(app, "/api/admin/deployments", ROOT_KEY).await;
    let found = live(&body);
    assert_eq!(found.len(), 2, "{body}");
    assert_eq!(found[0]["app"], "other-app");
    assert_eq!(found[0]["version"], "3.0.0");
    assert_eq!(found[1]["app"], "zip-app");
    assert_eq!(found[1]["version"], "1.1.0");
    assert_eq!(found[1]["previousDefault"], "1.0.0");
    assert_eq!(found[1]["note"], "second");
    assert_eq!(found[1]["actor"]["name"], "ci");
    assert_eq!(found[1]["installed"], true);

    // Going back: the row is the one of the change, not the publication of
    // the version, and a later row that leaves it the default is not it.
    let (status, _, text) = request(
        app,
        "POST",
        "/api/admin/workers/zip-app/promote?version=1.0.0",
        Some(ROOT_KEY),
        None,
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _, text) = request(
        app,
        "DELETE",
        "/api/admin/workers/zip-app?version=1.1.0",
        Some(ROOT_KEY),
        None,
        vec![],
    )
    .await;
    assert!(status.is_success(), "{text}");
    let (_, body, _) = get(app, "/api/admin/deployments", ROOT_KEY).await;
    let back = live(&body)[1].clone();
    assert_eq!(back["action"], "switched", "{body}");
    assert_eq!(back["default"], "1.0.0");
    assert_eq!(back["actor"]["kind"], "root");

    // A key sees its apps, and no name but its own.
    let reader = create_key(app, "reader", &["workers:read"], &["other-app"]).await;
    let (_, body, _) = get(app, "/api/admin/deployments", &reader).await;
    assert_eq!(live(&body).len(), 1, "{body}");
    assert_eq!(live(&body)[0]["app"], "other-app");
    assert!(live(&body)[0]["actor"]["name"].is_null(), "{body}");
    let (_, body, _) = get(app, "/api/admin/deployments", &installer).await;
    assert_eq!(live(&body)[0]["actor"]["name"], "ci", "{body}");
    let blind = create_key(app, "blind", &["files:read"], &[]).await;
    let (status, _, _) = get(app, "/api/admin/deployments", &blind).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_store_that_cannot_be_read_answers_503_never_the_empty_history() {
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;

    // Outro arquivo pousa sobre o caminho: o histórico não é mais este.
    let foreign = fixture.db.with_extension("foreign");
    std::fs::write(&foreign, b"not an EdgeR deployments file").unwrap();
    std::fs::rename(&foreign, &fixture.db).unwrap();

    let (status, body, text) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(body["code"], "DEPLOYMENTS_UNAVAILABLE");
    let (status, body, text) = get(app, "/api/admin/deployments", ROOT_KEY).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(body["code"], "DEPLOYMENTS_UNAVAILABLE");

    // E a mudança continua acontecendo: a linha perdida é um `warn`.
    let (status, _, text) = install(app, ROOT_KEY, zip_app("1.1.0"), "").await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, _, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// POST de um toggle (EDG-221 F2): a mesma jornada que a console chama.
async fn toggle(
    app: &Router,
    bearer: &str,
    action: &str,
    name: &str,
    version: &str,
) -> (StatusCode, Value, String) {
    request(
        app,
        "POST",
        &format!("/api/admin/workers/{name}/{action}?version={version}"),
        Some(bearer),
        None,
        Vec::new(),
    )
    .await
}

#[tokio::test]
async fn a_toggle_that_moves_the_default_leaves_one_switched_row() {
    // (EDG-221 F2) Round trip exigido pelo brief: POST disable → GET
    // deployments. A linha é a mesma forma do promote: `previousDefault` é
    // o antes (lido com os slots das versões), `default` é a verdade de
    // agora; o toggle que não move nada não deixa linha.
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;
    install(app, ROOT_KEY, zip_app("1.1.0"), "").await; // default 1.1.0

    // Desligar a default move a rota sem versão: uma linha `switched`.
    let (status, body, text) = toggle(app, ROOT_KEY, "disable", "zip-app", "1.1.0").await;
    assert_eq!(status, StatusCode::OK, "{text} {body}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(
        page["defaultVersion"], "1.0.0",
        "a rota responde 1.0.0: {page}"
    );
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched");
    assert_eq!(
        newest["version"], "1.0.0",
        "a versão que responde: {newest}"
    );
    assert_eq!(
        newest["previousDefault"], "1.1.0",
        "o antes foi lido ANTES da mudança: {newest}"
    );
    assert_eq!(newest["default"], "1.0.0");

    // Repetir o toggle sem mover nada: nenhuma linha nova.
    let count = rows(&page).len();
    let (status, _, text) = toggle(app, ROOT_KEY, "disable", "zip-app", "1.1.0").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(
        rows(&page).len(),
        count,
        "toggle que não move o default não deixa linha: {page}"
    );

    // Desligar o último default: nada responde. A linha nomeia a versão que
    // saiu e o `default` é nulo, como `defaultVersion` no topo da página.
    let (status, _, text) = toggle(app, ROOT_KEY, "disable", "zip-app", "1.0.0").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert!(page["defaultVersion"].is_null(), "nada responde: {page}");
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched");
    assert_eq!(newest["previousDefault"], "1.0.0");
    assert!(
        newest["default"].is_null(),
        "o default saiu junto: {newest}"
    );
    assert_eq!(newest["version"], "1.0.0", "a versão desligada: {newest}");

    // Ligar traz um default de volta: a linha nasce sem `previousDefault`.
    let (status, _, text) = toggle(app, ROOT_KEY, "enable", "zip-app", "1.0.0").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(page["defaultVersion"], "1.0.0");
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched");
    assert!(
        newest["previousDefault"].is_null(),
        "antes não havia default: {newest}"
    );
    assert_eq!(newest["default"], "1.0.0");
}

#[tokio::test]
async fn a_disable_of_a_version_that_is_not_the_default_leaves_no_row() {
    // (EDG-221 F2) A linha do toggle é a mudança de default, não o ato:
    // desligar uma versão que não responde pela rota sem versão não muda a
    // resposta de ninguém e não deixa linha.
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;
    install(app, ROOT_KEY, zip_app("1.1.0"), "").await;
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let count = rows(&page).len();

    let (status, _, text) = toggle(app, ROOT_KEY, "disable", "zip-app", "1.0.0").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(page["defaultVersion"], "1.1.0", "o default não se moveu");
    assert_eq!(rows(&page).len(), count, "sem mudança, sem linha: {page}");
}

#[tokio::test]
async fn a_toggle_through_mcp_rows_the_mcp_channel() {
    // (EDG-221 F2) O MCP chega à mesma rota pelo self-dispatch; a linha do
    // toggle tem de dizer `mcp`, como a do install.
    let fixture = fixture();
    let app = &fixture.app;
    let key = create_key(app, "ci-toggle", &["workers:toggle", "workers:read"], &[]).await;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;
    install(app, ROOT_KEY, zip_app("1.1.0"), "").await;

    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "edger.disable_worker",
            "arguments": {"name": "zip-app", "version": "1.1.0"},
        },
    });
    let (status, body, _text) = request(
        app,
        "POST",
        "/api/mcp",
        Some(&key),
        Some("application/json"),
        serde_json::to_vec(&payload).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["isError"], false, "{body}");

    let (_, page, text) = history(app, ROOT_KEY, "zip-app").await;
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched", "{text}");
    assert_eq!(newest["via"], "mcp", "o canal é a verdade: {newest}");
    assert_eq!(newest["actor"]["kind"], "key");
    assert_eq!(newest["actor"]["name"], "ci-toggle");
}

#[tokio::test]
async fn a_note_with_an_invisible_break_is_refused_and_a_joiner_passes() {
    // (EDG-221 F1) U+202E esconde o resto da linha e abre a linha stampada
    // (bidi): recusa 400 antes de qualquer escrita. U+200D é letra/emoji e
    // passa.
    let fixture = fixture();
    let app = &fixture.app;
    let (status, body, _) =
        install(app, ROOT_KEY, zip_app("1.0.0"), "?note=rtl%E2%80%AEtext").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "VALIDATION_ERROR");
    let (status, missing, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");

    let (status, body, text) =
        install(app, ROOT_KEY, zip_app("1.0.0"), "?note=join%E2%80%8Dok").await;
    assert_eq!(status, StatusCode::CREATED, "{text} {body}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(rows(&page)[0]["note"], "join\u{200D}ok");
}

#[tokio::test]
async fn a_known_secret_in_the_note_is_redacted() {
    // (EDG-221 F4) O probe da revisão, agora teste nomeado: um segredo que
    // o EdgeR entregou a um app e aparece na nota não entra no histórico em
    // claro, por nenhum canal.
    let fixture = fixture();
    let app = &fixture.app;
    edger_orchestrator::known_secrets::register_known_secret("rev221-s3cr3t-note-value");
    let zip = app_zip("secret-app", "1.0.0");
    let (status, body, text) = install(
        app,
        ROOT_KEY,
        zip,
        "?note=published%20rev221-s3cr3t-note-value",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text} {body}");
    let (_, page, _) = history(app, ROOT_KEY, "secret-app").await;
    assert_eq!(
        rows(&page)[0]["note"],
        "published [redacted]",
        "o segredo não entra em claro: {}",
        rows(&page)[0]
    );
}

async fn post(app: &Router, bearer: &str, uri: &str) -> (StatusCode, Value, String) {
    request(app, "POST", uri, Some(bearer), None, Vec::new()).await
}

/// The versions in the list and whether each one is on.
async fn listed(app: &Router, name: &str) -> Vec<(String, String)> {
    let (_, body, _) = get(app, "/api/admin/workers", ROOT_KEY).await;
    let workers = body["workers"].as_array().unwrap().iter();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    workers
        .filter(|worker| worker["name"] == name)
        .map(|worker| (text(&worker["version"]), text(&worker["status"])))
        .collect()
}

#[tokio::test]
async fn an_app_leaves_the_air_in_one_step_and_comes_back() {
    let fixture = fixture();
    let app = &fixture.app;
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        install(app, ROOT_KEY, zip_app(version), "").await;
    }
    let promoted = post(
        app,
        ROOT_KEY,
        "/api/admin/workers/zip-app/promote?version=1.1.0",
    )
    .await;
    assert_eq!(promoted.0, StatusCode::OK, "{}", promoted.2);
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    let before = rows(&page).len();

    let off = "/api/admin/workers/zip-app/disable?all=true";
    let both = format!("{off}&version=1.1.0");
    let (status, body, _) = post(app, ROOT_KEY, &both).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let reader = create_key(app, "reader", &["workers:read"], &["*"]).await;
    assert_eq!(post(app, &reader, off).await.0, StatusCode::FORBIDDEN);
    assert!(listed(app, "zip-app")
        .await
        .iter()
        .any(|(_, status)| status == "loaded"));

    let (status, body, text) = post(app, ROOT_KEY, off).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let mut left: Vec<&str> = body["versions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    left.sort_unstable();
    // The ones that were on: the retention had turned 1.0.0 off already.
    assert_eq!(left, ["1.1.0", "1.2.0"], "{body}");
    let now = listed(app, "zip-app").await;
    assert_eq!(now.len(), 3);
    assert!(
        now.iter().all(|(_, status)| status == "disabled"),
        "{now:?}"
    );

    // One row, which says what answered: the way back.
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert!(page["defaultVersion"].is_null(), "{page}");
    assert_eq!(rows(&page).len(), before + 1);
    let newest = rows(&page)[0].clone();
    assert_eq!(newest["action"], "switched");
    assert_eq!(newest["version"], "1.1.0");
    assert_eq!(newest["previousDefault"], "1.1.0");
    assert!(newest["default"].is_null(), "{newest}");

    // Again: nothing to do, and no other row.
    assert_eq!(post(app, ROOT_KEY, off).await.0, StatusCode::OK);
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(rows(&page).len(), before + 1);

    let (status, _, text) = toggle(app, ROOT_KEY, "enable", "zip-app", "1.1.0").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (_, page, _) = history(app, ROOT_KEY, "zip-app").await;
    assert_eq!(page["defaultVersion"], "1.1.0");
}

#[tokio::test]
async fn a_core_app_never_leaves_the_air() {
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, app_zip("cpanel", "9.0.0"), "").await;
    let before = listed(app, "cpanel").await;
    assert!(!before.is_empty());
    let (status, body, _) = post(app, ROOT_KEY, "/api/admin/workers/cpanel/disable?all=true").await;
    assert_eq!(body["code"], "CORE_DEFAULT_REQUIRED", "{status} {body}");
    assert_eq!(listed(app, "cpanel").await, before);
}

#[tokio::test]
async fn the_list_says_what_a_version_may_use() {
    let fixture = fixture();
    let app = &fixture.app;
    install(app, ROOT_KEY, zip_app("1.0.0"), "").await;
    let own = app_zip_with("own", "1.0.0", "memoryMb: 64\ntimeout: 5s\n");
    install(app, ROOT_KEY, own, "").await;
    let (_, body, _) = get(app, "/api/admin/workers", ROOT_KEY).await;
    let limits = |name: &str| {
        let mut workers = body["workers"].as_array().unwrap().iter();
        workers.find(|worker| worker["name"] == name).unwrap()["limits"].clone()
    };
    assert_eq!(limits("own"), json!({ "memoryMb": 64, "timeoutMs": 5_000 }));
    let default = limits("zip-app");
    assert!(default["memoryMb"].as_u64().unwrap() > 64, "{default}");
    assert!(default["timeoutMs"].as_u64().unwrap() > 0, "{default}");
}

#[tokio::test]
async fn an_app_is_deleted_with_its_secrets_only_by_who_may_delete_both() {
    let fixture = fixture();
    let app = &fixture.app;
    for name in ["shop", "other"] {
        install(app, ROOT_KEY, app_zip(name, "1.0.0"), "").await;
        for secret in ["FIRST_KEY", "SECOND_KEY"] {
            let uri = format!("/api/admin/workers/{name}/secrets/{secret}");
            let value = serde_json::to_vec(&json!({ "value": "a-long-value" })).unwrap();
            let json = Some("application/json");
            let written = request(app, "PUT", &uri, Some(ROOT_KEY), json, value).await;
            assert!(written.0.is_success(), "{}", written.2);
        }
    }
    let secrets = async |name: &str| {
        let uri = format!("/api/admin/workers/{name}/secrets");
        get(app, &uri, ROOT_KEY).await.1.as_array().unwrap().len()
    };
    let delete = async |bearer: &str, query: &str| {
        let uri = format!("/api/admin/workers/shop{query}");
        request(app, "DELETE", &uri, Some(bearer), None, Vec::new()).await
    };

    let partial = create_key(
        app,
        "partial",
        &["workers:read", "workers:delete"],
        &["shop"],
    )
    .await;
    let (status, body, _) = delete(&partial, "?purge=true").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body["message"]
        .as_str()
        .unwrap_or_default()
        .contains("secrets:write"));
    assert_eq!(listed(app, "shop").await.len(), 1, "nothing left");
    assert_eq!(secrets("shop").await, 2);
    let (status, body, _) = delete(ROOT_KEY, "?purge=true&version=1.0.0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(listed(app, "shop").await.len(), 1);

    // Without `purge` the secrets stay, as before, and the same request with it
    // finishes the work on an app that has no version any more.
    let (status, body, _) = delete(&partial, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("secrets").is_none(), "{body}");
    assert_eq!(secrets("shop").await, 2);
    let elsewhere = create_key(
        app,
        "elsewhere",
        &["workers:read", "workers:delete", "secrets:write"],
        &["other"],
    )
    .await;
    assert_eq!(
        delete(&elsewhere, "?purge=true").await.0,
        StatusCode::NOT_FOUND
    );
    let (status, body, _) = delete(ROOT_KEY, "?purge=true").await;
    assert_eq!(
        (status, &body["secrets"]),
        (StatusCode::OK, &json!("deleted"))
    );
    assert_eq!(body["versions"], json!([]));
    assert_eq!(secrets("shop").await, 0);
    assert_eq!(
        delete(ROOT_KEY, "?purge=true").await.0,
        StatusCode::NOT_FOUND
    );

    // In one step, and the other app keeps everything.
    install(app, ROOT_KEY, app_zip("shop", "2.0.0"), "").await;
    let value = serde_json::to_vec(&json!({ "value": "a-long-value" })).unwrap();
    let uri = "/api/admin/workers/shop/secrets/FIRST_KEY";
    request(
        app,
        "PUT",
        uri,
        Some(ROOT_KEY),
        Some("application/json"),
        value,
    )
    .await;
    let both = create_key(
        app,
        "both",
        &["workers:read", "workers:delete", "secrets:write"],
        &["shop"],
    )
    .await;
    let (status, body, _) = delete(&both, "?purge=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["versions"], json!(["2.0.0"]));
    assert_eq!(body["secrets"], "deleted");
    assert!(listed(app, "shop").await.is_empty());
    assert_eq!((secrets("shop").await, secrets("other").await), (0, 2));
    assert_eq!(listed(app, "other").await.len(), 1);
}
