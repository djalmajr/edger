//! Fullstack adapter dispatch glue.
//!
//! The adapter layer only handles manifest-declared static assets and request
//! shape. SSR still runs through the existing fetch backend.

mod wasm;

use std::fs;
use std::path::{Component, Path, PathBuf};

use bytes::Bytes;
use edger_core::{
    FullstackBasePath, FullstackConfig, Isolate, IsolationError, SerializedRequest,
    SerializedResponse, WorkerConfig, WorkerResponse,
};

use crate::outside_links::refuse_outside_path;

pub async fn dispatch_fullstack_buffered<I: Isolate + ?Sized>(
    isolate: &mut I,
    req: SerializedRequest,
    config: &WorkerConfig,
) -> Result<SerializedResponse, IsolationError> {
    if let Some(fullstack) = wasm::wasm_fullstack(config) {
        return wasm::dispatch(isolate, req, config, fullstack).await;
    }
    if let Some(asset) = try_serve_fullstack_asset(&req, config)? {
        return Ok(asset);
    }
    let (req, config) = prepare_fullstack_request(req, config)?;
    isolate.execute_fetch(req, &config).await
}

pub async fn dispatch_fullstack_stream<I: Isolate + ?Sized>(
    isolate: &mut I,
    req: SerializedRequest,
    config: &WorkerConfig,
) -> Result<WorkerResponse, IsolationError> {
    // WASM answers are buffered for now (streaming guest output is EDG-55).
    if let Some(fullstack) = wasm::wasm_fullstack(config) {
        return wasm::dispatch(isolate, req, config, fullstack)
            .await
            .map(WorkerResponse::Buffered);
    }
    if let Some(asset) = try_serve_fullstack_asset(&req, config)? {
        return Ok(WorkerResponse::Buffered(asset));
    }
    let (req, config) = prepare_fullstack_request(req, config)?;
    isolate.execute_fetch_stream(req, &config).await
}

pub fn try_serve_fullstack_asset(
    req: &SerializedRequest,
    config: &WorkerConfig,
) -> Result<Option<SerializedResponse>, IsolationError> {
    let Some(fullstack) = config.fullstack.as_ref() else {
        return Ok(None);
    };
    if fullstack.adapter == edger_core::execution::WASM_FULLSTACK_ADAPTER {
        return wasm::try_serve(req, config, fullstack);
    }
    let Some(client_dir) = fullstack.client_dir.as_deref() else {
        return Ok(None);
    };
    if fullstack.asset_prefixes.is_empty() {
        return Ok(None);
    }

    let path = request_path(&req.uri);
    if fullstack.adapter == "tanstack" && is_tanstack_server_path(path) {
        return Ok(None);
    }
    if !matches_asset_prefix(path, &fullstack.asset_prefixes) {
        // D27: o tanstack também serve arquivos públicos existentes fora dos
        // prefixes; qualquer falha de decodificação, validação ou resolução
        // devolve Ok(None) e deixa o SSR decidir.
        if fullstack.adapter != "tanstack" {
            return Ok(None);
        }
        let Some((client_root, file_path)) =
            tanstack_public_file(config.worker_dir.as_deref(), client_dir, path)?
        else {
            return Ok(None);
        };
        return Ok(Some(serve_fullstack_file(
            req,
            config,
            fullstack,
            &client_root,
            &file_path,
            path,
        )?));
    }

    let decoded = match percent_decode(path) {
        Ok(decoded) => decoded,
        Err(_) => return Ok(Some(text_response(400, "malformed path"))),
    };
    if !decoded.starts_with('/') || decoded.contains('\0') {
        return Ok(Some(text_response(400, "malformed path")));
    }

    let relative = decoded.trim_start_matches('/');
    if path_has_forbidden_components(relative) {
        return Ok(Some(text_response(404, "not found")));
    }

    let (root, client_root) = resolve_client_root(config.worker_dir.as_deref(), client_dir)?;
    let file_path = resolve_fullstack_asset(&root, &client_root, relative, &fullstack.adapter)?
        .unwrap_or_else(|| client_root.join("__not_found__"));
    if !file_path.is_file() {
        return Ok(Some(text_response(404, "not found")));
    }
    Ok(Some(serve_fullstack_file(
        req,
        config,
        fullstack,
        &client_root,
        &file_path,
        path,
    )?))
}

/// Arquivo público do tanstack fora dos prefixes (D27), com a raiz canônica
/// de `clientDir`; `None` deixa o SSR decidir.
fn tanstack_public_file(
    worker_dir: Option<&Path>,
    client_dir: &str,
    path: &str,
) -> Result<Option<(PathBuf, PathBuf)>, IsolationError> {
    let Ok(decoded) = percent_decode(path) else {
        return Ok(None);
    };
    if !decoded.starts_with('/') || decoded.contains('\0') {
        return Ok(None);
    }
    let relative = decoded.trim_start_matches('/');
    if path_has_forbidden_components(relative) {
        return Ok(None);
    }
    // D30: nenhum componente do path decodificado pode começar com "."
    // (`.well-known` é exceção apenas como PRIMEIRO componente — D6);
    // e a rota de servidor do TanStack também é checada no path
    // decodificado (`/%61pi/x` é `/api/x`).
    if path_has_dotfile_components(Path::new(relative)) || is_tanstack_server_path(&decoded) {
        return Ok(None);
    }
    let (root, client_root) = resolve_client_root(worker_dir, client_dir)?;
    let Some(file_path) = resolve_fullstack_asset(&root, &client_root, relative, "tanstack")?
    else {
        return Ok(None);
    };
    // D30: symlinks não podem revelar dotfiles dentro de `clientDir`; a
    // mesma regra de componentes vale para o caminho canônico resolvido.
    let Some(canonical_relative) = file_path.strip_prefix(&client_root).ok() else {
        return Ok(None);
    };
    if path_has_dotfile_components(canonical_relative) {
        return Ok(None);
    }
    Ok(Some((client_root, file_path)))
}

/// Whether `try_serve_fullstack_asset` answers this uri, so that the code of
/// the app never runs for it. The decision is the same one, by route and file:
/// nothing that the app answers can change it.
pub fn is_fullstack_host_route(uri: &str, worker_dir: &Path, fullstack: &FullstackConfig) -> bool {
    if fullstack.adapter == edger_core::execution::WASM_FULLSTACK_ADAPTER {
        return wasm::is_host_route(uri, fullstack);
    }
    let Some(client_dir) = fullstack.client_dir.as_deref() else {
        return false;
    };
    if fullstack.asset_prefixes.is_empty() {
        return false;
    }
    let path = request_path(uri);
    if fullstack.adapter != "tanstack" {
        return matches_asset_prefix(path, &fullstack.asset_prefixes);
    }
    !is_tanstack_server_path(path)
        && (matches_asset_prefix(path, &fullstack.asset_prefixes)
            || matches!(
                tanstack_public_file(Some(worker_dir), client_dir, path),
                Ok(Some(_))
            ))
}

/// Leitura e montagem da resposta dos dois caminhos de serve (prefixo
/// casado e arquivo público existente, D27): mesmo `content_type_for`,
/// mesmo `cache_control_for` e mesma transformação de HTML de entrada.
/// EDG-4: an immutable asset with a pre-compressed variant is served through
/// `Accept-Encoding` (same weak ETag as the original, `Vary: accept-encoding`).
fn serve_fullstack_file(
    req: &SerializedRequest,
    config: &WorkerConfig,
    fullstack: &FullstackConfig,
    client_root: &Path,
    file_path: &Path,
    path: &str,
) -> Result<SerializedResponse, IsolationError> {
    let mut body = fs::read(file_path).map_err(|err| {
        IsolationError::new(
            "FULLSTACK_ASSET_READ_FAILED",
            format!("failed to read {}: {err}", file_path.display()),
        )
    })?;
    let content_type = crate::static_spa::content_type_for(file_path);
    if content_type.starts_with("text/html")
        && (fullstack.adapter == "lume" || is_client_index_html(file_path, client_root))
    {
        let base_path = resolve_base_path(req, &fullstack.base_path);
        let entry_base_href = base_href(&base_path);
        body = crate::static_spa::transform_entry_html(body, Some(&entry_base_href), config);
    }
    let cache_control = cache_control_for(path);
    let etag = crate::static_spa::weak_etag(&body);
    let accept_encoding = crate::static_spa::accept_encoding_header(&req.headers);
    if cache_control == crate::static_spa::IMMUTABLE_CACHE_CONTROL {
        if let Some(response) = crate::static_spa::serve_precompressed_variant(
            file_path,
            &body,
            content_type,
            cache_control,
            accept_encoding,
        ) {
            return Ok(response);
        }
        if crate::static_spa::has_precompressed_variant(file_path) {
            return Ok(SerializedResponse {
                status: 200,
                headers: vec![
                    ("content-type".into(), content_type.into()),
                    ("cache-control".into(), cache_control.into()),
                    ("vary".into(), "accept-encoding".into()),
                    ("etag".into(), etag),
                ],
                body: Some(Bytes::from(body)),
            });
        }
    }
    Ok(SerializedResponse {
        status: 200,
        headers: vec![
            ("content-type".into(), content_type.into()),
            ("cache-control".into(), cache_control.into()),
            ("etag".into(), etag),
        ],
        body: Some(Bytes::from(body)),
    })
}

pub fn prepare_fullstack_request(
    mut req: SerializedRequest,
    config: &WorkerConfig,
) -> Result<(SerializedRequest, WorkerConfig), IsolationError> {
    let fullstack = config.fullstack.as_ref().ok_or_else(|| {
        IsolationError::new(
            "FULLSTACK_CONFIG_MISSING",
            "fullstack config is required for kind fullstack",
        )
    })?;
    let ssr_entrypoint = fullstack.ssr_entrypoint.as_deref().ok_or_else(|| {
        IsolationError::new(
            "FULLSTACK_ENTRYPOINT_MISSING",
            "ssrEntrypoint is required for kind fullstack",
        )
    })?;

    let base_path = resolve_base_path(&req, &fullstack.base_path);
    set_header(&mut req.headers, "x-base", &base_path);
    req.base_href = Some(base_href(&base_path));

    match fullstack.adapter.as_str() {
        "astro" | "fresh" | "nextjs" | "nuxt" | "remix" | "solidstart" | "sveltekit"
        | "tanstack" => {
            req.uri = prepend_base_path(&req.uri, &base_path);
            if matches!(fullstack.adapter.as_str(), "sveltekit" | "tanstack")
                && request_path(&req.uri) == base_path
            {
                let query = req.uri.split_once('?').map(|(_, query)| query.to_string());
                // (EDG-33) the collapse to the base keeps the authority of
                // an ABSOLUTE (vhost) uri: `https://app.example/` + base
                // `/app` becomes `https://app.example/app/`, not `/app/`.
                let collapsed = match absolute_uri_parts(
                    req.uri.split_once('?').map_or(&req.uri, |(path, _)| path),
                ) {
                    Some((authority, _)) => format!("{authority}{}", base_href(&base_path)),
                    None => base_href(&base_path),
                };
                req.uri = collapsed;
                if let Some(query) = query {
                    req.uri.push('?');
                    req.uri.push_str(&query);
                }
            }
        }
        "hono" | "lume" => {}
        adapter => {
            return Err(IsolationError::new(
                "FULLSTACK_ADAPTER_INVALID",
                format!("unsupported fullstack adapter {adapter:?}"),
            ));
        }
    }

    let mut config = config.clone();
    // The `entrypoint` of the manifest wins in every process of the app, the
    // one that replaces a process killed between two requests included.
    if config.entrypoint.is_none() {
        config.entrypoint = Some(ssr_entrypoint.to_string());
    }
    Ok((req, config))
}

fn resolve_fullstack_asset(
    root: &Path,
    client_root: &Path,
    relative: &str,
    adapter: &str,
) -> Result<Option<PathBuf>, IsolationError> {
    let candidate = client_root.join(relative);
    let candidates = if adapter == "lume" {
        vec![
            candidate.clone(),
            candidate.join("index.html"),
            client_root.join(format!("{}.html", relative.trim_end_matches('/'))),
        ]
    } else {
        vec![candidate]
    };
    for candidate in candidates {
        refuse_outside_path(root, &candidate)?;
        let found = candidate
            .canonicalize()
            .ok()
            .filter(|path| path.starts_with(client_root) && path.is_file());
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The canonical worker directory and the client directory inside it.
fn resolve_client_root(
    worker_dir: Option<&Path>,
    client_dir: &str,
) -> Result<(PathBuf, PathBuf), IsolationError> {
    let worker_dir = worker_dir.ok_or_else(|| {
        IsolationError::new(
            "FULLSTACK_WORKER_DIR_MISSING",
            "worker_dir is required for fullstack assets",
        )
    })?;
    let worker_root = worker_dir.canonicalize().map_err(|err| {
        IsolationError::new(
            "FULLSTACK_WORKER_DIR_INVALID",
            format!("invalid worker_dir: {err}"),
        )
    })?;
    let relative = Path::new(client_dir);
    if path_has_forbidden_components(client_dir) || relative.is_absolute() {
        return Err(IsolationError::new(
            "FULLSTACK_CLIENT_DIR_DENIED",
            "clientDir must stay inside worker_dir",
        ));
    }
    refuse_outside_path(&worker_root, &worker_root.join(relative))?;
    let client_root = worker_root.join(relative).canonicalize().map_err(|err| {
        IsolationError::new(
            "FULLSTACK_CLIENT_DIR_INVALID",
            format!("invalid clientDir: {err}"),
        )
    })?;
    if !client_root.starts_with(&worker_root) {
        return Err(IsolationError::new(
            "FULLSTACK_CLIENT_DIR_DENIED",
            "clientDir must stay inside worker_dir",
        ));
    }
    Ok((worker_root, client_root))
}

fn is_tanstack_server_path(path: &str) -> bool {
    path == "/api"
        || path.starts_with("/api/")
        || path == "/_serverFn"
        || path.starts_with("/_serverFn/")
}

fn matches_asset_prefix(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| {
        let prefix = prefix.trim_end_matches('/');
        if prefix.is_empty() {
            return path.starts_with('/');
        }
        path == prefix || path.starts_with(&format!("{prefix}/"))
    })
}

fn is_client_index_html(file_path: &Path, client_root: &Path) -> bool {
    file_path.parent() == Some(client_root)
        && file_path.file_name().and_then(|name| name.to_str()) == Some("index.html")
}

/// Path components that would escape the containing directory: `..`, an
/// absolute root or a platform prefix (`C:`). Used both by the serving path
/// (`resolve_client_root`, asset paths) and by the deploy-time pre-compression
/// (the SAME validation, so generation cannot reach a directory the service
/// would refuse to serve).
pub(crate) fn path_has_forbidden_components(path: &str) -> bool {
    Path::new(path).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

/// D30: nenhum componente pode começar com ".", exceto `.well-known` como
/// PRIMEIRO componente (D6). A mesma regra vale para o path pedido e para o
/// caminho canônico dentro de `clientDir` (symlinks).
fn path_has_dotfile_components(path: &Path) -> bool {
    path.components().enumerate().any(|(index, component)| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name.starts_with('.') && !(index == 0 && name == ".well-known"))
    })
}

fn request_path(uri: &str) -> &str {
    let without_query = uri.split_once('?').map_or(uri, |(path, _)| path);
    if let Some((_, after_scheme)) = without_query.split_once("://") {
        if let Some(index) = after_scheme.find('/') {
            &after_scheme[index..]
        } else {
            "/"
        }
    } else if without_query.is_empty() {
        "/"
    } else {
        without_query
    }
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(());
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| ())
}

fn hex_value(byte: u8) -> Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(()),
    }
}

fn resolve_base_path(req: &SerializedRequest, base_path: &FullstackBasePath) -> String {
    match base_path {
        FullstackBasePath::Fixed(path) => normalize_base_path(path),
        FullstackBasePath::Auto => req
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-base"))
            .map(|(_, value)| normalize_base_path(value))
            .or_else(|| {
                req.base_href
                    .as_deref()
                    .map(|base| normalize_base_path(base.trim_end_matches('/')))
            })
            .unwrap_or_else(|| "/".into()),
    }
}

fn normalize_base_path(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".into();
    }
    format!("/{}", trimmed.trim_matches('/'))
}

fn base_href(base_path: &str) -> String {
    if base_path == "/" {
        "/".into()
    } else {
        format!("{}/", base_path.trim_end_matches('/'))
    }
}

/// (EDG-33) Splits an ABSOLUTE uri — the vhost dispatch form
/// `<scheme>://<authority><path>` — into the authority prefix
/// (`<scheme>://<authority>`) and the path part. The scheme must sit at
/// position 0 (the same `hasScheme` rule the harness and the CLI bridge
/// apply to decide `request.url`), so a worker-relative path that merely
/// contains `://` later on is not mistaken for an absolute uri. `None` for
/// the worker-relative form.
fn absolute_uri_parts(uri: &str) -> Option<(String, &str)> {
    let (scheme, rest) = uri.split_once("://")?;
    let scheme_is_url_scheme = scheme
        .bytes()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    if !scheme_is_url_scheme {
        return None;
    }
    match rest.find('/') {
        Some(index) => Some((format!("{scheme}://{}", &rest[..index]), &rest[index..])),
        None => Some((format!("{scheme}://{rest}"), "/")),
    }
}

fn prepend_base_path(uri: &str, base_path: &str) -> String {
    if base_path == "/" {
        return uri.to_string();
    }
    let (pre_query, query) = uri
        .split_once('?')
        .map_or((uri, None), |(path, query)| (path, Some(query)));
    // (EDG-33) a vhost dispatch carries an ABSOLUTE uri
    // (`<scheme>://<authority><path>`): the base is inserted AFTER the
    // authority, so the worker's `request.url` keeps the real origin.
    // Every other path carries the worker-relative form and keeps today's
    // shape.
    let (authority, path) = match absolute_uri_parts(pre_query) {
        Some((authority, path)) => (Some(authority), path),
        None => (None, pre_query),
    };
    let next_path = if path == base_path || path.starts_with(&format!("{base_path}/")) {
        path.to_string()
    } else if path == "/" || path.is_empty() {
        base_path.to_string()
    } else if path.starts_with('/') {
        format!("{base_path}{path}")
    } else {
        format!("{base_path}/{path}")
    };
    let next = match authority {
        Some(authority) => format!("{authority}{next_path}"),
        None => next_path,
    };
    if let Some(query) = query {
        format!("{next}?{query}")
    } else {
        next
    }
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
    {
        *existing = value.to_string();
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// EDG-4: the same predicate that defines the immutable cache-control also
/// decides which assets get pre-compressed variants at deploy time — the
/// `/assets/` rule is not duplicated in `precompress`.
pub(crate) fn is_immutable_asset_path(path: &str) -> bool {
    path == "/assets" || path.starts_with("/assets/")
}

fn cache_control_for(path: &str) -> &'static str {
    if is_immutable_asset_path(path) {
        crate::static_spa::IMMUTABLE_CACHE_CONTROL
    } else {
        "no-cache"
    }
}

fn text_response(status: u16, text: &'static str) -> SerializedResponse {
    SerializedResponse {
        status,
        headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
        body: Some(Bytes::from_static(text.as_bytes())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edger_core::{parse_worker_config, WorkerManifest};
    use std::collections::HashMap;

    fn config(root: &Path) -> WorkerConfig {
        let manifest = WorkerManifest {
            name: "tanstack-demo".into(),
            adapter: Some("tanstack".into()),
            client_dir: Some("client".into()),
            kind: Some("fullstack".into()),
            ssr_entrypoint: Some("server/server.js".into()),
            ..WorkerManifest::default()
        };
        let mut config = parse_worker_config(&manifest);
        config.worker_dir = Some(root.to_path_buf());
        config
    }

    fn config_from_manifest(root: &Path, manifest: WorkerManifest) -> WorkerConfig {
        let mut config = parse_worker_config(&manifest);
        config.worker_dir = Some(root.to_path_buf());
        config
    }

    fn req(uri: &str) -> SerializedRequest {
        SerializedRequest {
            method: "GET".into(),
            uri: uri.into(),
            headers: vec![("x-base".into(), "/tanstack-demo".into())],
            body: None,
            request_id: "req".into(),
            base_href: Some("/tanstack-demo/".into()),
        }
    }

    #[test]
    fn fullstack_asset_serves_file_inside_client_dir() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(root.path().join("client/assets/app.css"), "body{}").unwrap();
        let config = config(root.path());

        let res = try_serve_fullstack_asset(&req("/assets/app.css"), &config)
            .unwrap()
            .unwrap();

        assert_eq!(res.status, 200);
        assert_eq!(res.body.unwrap().as_ref(), b"body{}");
    }

    #[test]
    fn fullstack_assets_and_entry_html_carry_weak_etags() {
        // The ETag is computed on the FINAL body bytes: for the entry HTML
        // it reflects the <base href> injection, so a different base gives
        // a different tag.
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(root.path().join("client/assets/app.css"), "body{}").unwrap();
        fs::write(
            root.path().join("client/index.html"),
            r#"<!doctype html><html><head><base href="/old/" /></head><body></body></html>"#,
        )
        .unwrap();
        let config = config(root.path());

        let css = try_serve_fullstack_asset(&req("/assets/app.css"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(
            css.headers,
            vec![
                ("content-type".into(), "text/css; charset=utf-8".into()),
                (
                    "cache-control".into(),
                    "public, max-age=31536000, immutable".into()
                ),
                ("etag".into(), crate::static_spa::weak_etag(b"body{}")),
            ]
        );

        // Same file served again: same ETag.
        let css_again = try_serve_fullstack_asset(&req("/assets/app.css"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(etag_of(&css_again), etag_of(&css));

        // Entry HTML: ETag over the transformed body (base injected); a
        // different base path changes the body and therefore the ETag.
        let html_auto = try_serve_fullstack_asset(&req("/index.html"), &config)
            .unwrap()
            .unwrap();
        let body_auto = html_auto.body.clone().unwrap();
        assert!(String::from_utf8_lossy(&body_auto).contains(r#"<base href="/tanstack-demo/" />"#));
        assert_eq!(
            etag_of(&html_auto),
            crate::static_spa::weak_etag(body_auto.as_ref())
        );

        let fixed = config_from_manifest(
            root.path(),
            WorkerManifest {
                name: "tanstack-demo".into(),
                adapter: Some("tanstack".into()),
                base_path: Some("/fixed-app".into()),
                client_dir: Some("client".into()),
                kind: Some("fullstack".into()),
                ssr_entrypoint: Some("server/server.js".into()),
                ..WorkerManifest::default()
            },
        );
        let html_fixed = try_serve_fullstack_asset(&req("/index.html"), &fixed)
            .unwrap()
            .unwrap();
        assert_eq!(
            etag_of(&html_fixed),
            crate::static_spa::weak_etag(html_fixed.body.as_ref().unwrap())
        );
        assert_ne!(etag_of(&html_auto), etag_of(&html_fixed));
    }

    fn etag_of(response: &SerializedResponse) -> &str {
        response
            .headers
            .iter()
            .find(|(name, _)| name == "etag")
            .map(|(_, value)| value.as_str())
            .expect("etag header missing")
    }

    #[test]
    fn fullstack_index_html_injects_public_env_and_auto_base() {
        // Guards against skipping the fullstack client index transform path.
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        fs::write(
            root.path().join("client/index.html"),
            r#"<!doctype html><html><head><base href="/old/" /></head><body></body></html>"#,
        )
        .unwrap();
        let manifest = WorkerManifest {
            name: "tanstack-demo".into(),
            adapter: Some("tanstack".into()),
            asset_prefixes: vec!["/index.html".into()],
            client_dir: Some("client".into()),
            env: Some(HashMap::from([
                ("PUBLIC_API_URL".into(), "https://api.example.test".into()),
                ("OPENAI_API_KEY".into(), "sk-secret".into()),
            ])),
            kind: Some("fullstack".into()),
            public_env: vec!["PUBLIC_API_URL".into(), "OPENAI_API_KEY".into()],
            ssr_entrypoint: Some("server/server.js".into()),
            ..WorkerManifest::default()
        };
        let config = config_from_manifest(root.path(), manifest);

        let res = try_serve_fullstack_asset(&req("/index.html"), &config)
            .unwrap()
            .unwrap();
        let body = String::from_utf8_lossy(res.body.unwrap().as_ref()).into_owned();

        assert!(body.contains(r#"<base href="/tanstack-demo/" />"#));
        assert!(!body.contains(r#"<base href="/old/" />"#));
        assert!(body.contains(r#""PUBLIC_API_URL":"https://api.example.test""#));
        assert!(!body.contains("OPENAI_API_KEY"));
        assert!(!body.contains("sk-secret"));
    }

    #[test]
    fn fullstack_index_html_uses_fixed_base_path() {
        // Guards against resolving fullstack asset base href only from x-base.
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        fs::write(
            root.path().join("client/index.html"),
            r#"<!doctype html><html><head></head><body></body></html>"#,
        )
        .unwrap();
        let manifest = WorkerManifest {
            name: "tanstack-demo".into(),
            adapter: Some("tanstack".into()),
            asset_prefixes: vec!["/index.html".into()],
            base_path: Some("/fixed-app".into()),
            client_dir: Some("client".into()),
            kind: Some("fullstack".into()),
            ssr_entrypoint: Some("server/server.js".into()),
            ..WorkerManifest::default()
        };
        let config = config_from_manifest(root.path(), manifest);

        let res = try_serve_fullstack_asset(&req("/index.html"), &config)
            .unwrap()
            .unwrap();
        let body = String::from_utf8_lossy(res.body.unwrap().as_ref()).into_owned();

        assert!(body.contains(r#"<base href="/fixed-app/" />"#));
        assert!(!body.contains(r#"<base href="/tanstack-demo/" />"#));
        assert!(!body.contains("window.__env__"));
    }

    #[test]
    fn fullstack_asset_rejects_malformed_and_traversal_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        let config = config(root.path());

        let malformed = try_serve_fullstack_asset(&req("/assets/%E0%A4%A"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(malformed.status, 400);

        let traversal = try_serve_fullstack_asset(&req("/assets/%2e%2e/server.js"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(traversal.status, 404);
    }

    #[test]
    fn fullstack_request_restores_base_for_tanstack_ssr() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        let config = config(root.path());

        let (req, config) = prepare_fullstack_request(req("/about?tab=1"), &config).unwrap();

        assert_eq!(req.uri, "/tanstack-demo/about?tab=1");
        assert_eq!(req.base_href.as_deref(), Some("/tanstack-demo/"));
        assert_eq!(config.entrypoint.as_deref(), Some("server/server.js"));
    }

    #[test]
    fn the_entrypoint_of_the_manifest_wins_over_ssr_entrypoint() {
        let root = tempfile::tempdir().unwrap();
        let mut config = config(root.path());
        config.entrypoint = Some("other.ts".into());
        let (_, config) = prepare_fullstack_request(req("/about"), &config).unwrap();
        assert_eq!(config.entrypoint.as_deref(), Some("other.ts"));
    }

    // ---- EDG-33: the absolute (vhost) uri form ---------------------------

    #[test]
    fn prepend_base_path_absolute_uri_keeps_the_authority() {
        // The amendment's example: fixed non-root base.
        assert_eq!(
            prepend_base_path("https://app.example/x?q=1", "/app"),
            "https://app.example/app/x?q=1"
        );
        // Base `/`: the absolute uri passes through unchanged.
        assert_eq!(
            prepend_base_path("https://app.example/x?q=1", "/"),
            "https://app.example/x?q=1"
        );
        // Root request with a non-root base: the base lands after the
        // authority.
        assert_eq!(
            prepend_base_path("https://app.example/", "/app"),
            "https://app.example/app"
        );
        // Authority only, no path: same shape.
        assert_eq!(
            prepend_base_path("https://app.example", "/app"),
            "https://app.example/app"
        );
        // Already under the base: untouched (query included).
        assert_eq!(
            prepend_base_path("https://app.example/app/y?q=1", "/app"),
            "https://app.example/app/y?q=1"
        );
        // A port in the authority is preserved.
        assert_eq!(
            prepend_base_path("https://app.example:8443/x", "/app"),
            "https://app.example:8443/app/x"
        );
    }

    #[test]
    fn prepend_base_path_relative_uri_keeps_today_shape() {
        // No regression: the worker-relative form is unchanged.
        assert_eq!(prepend_base_path("/x?q=1", "/app"), "/app/x?q=1");
        assert_eq!(prepend_base_path("/", "/app"), "/app");
        assert_eq!(prepend_base_path("/app/y?q=1", "/app"), "/app/y?q=1");
        assert_eq!(prepend_base_path("/x?q=1", "/"), "/x?q=1");
        // A relative path that merely contains `://` is NOT an absolute
        // uri (the scheme must sit at position 0, as in the harness).
        assert_eq!(
            prepend_base_path("/files/https://x/y", "/app"),
            "/app/files/https://x/y"
        );
    }

    #[test]
    fn request_path_absolute_uri_sees_only_the_path() {
        assert_eq!(request_path("https://app.example/x?q=1"), "/x");
        assert_eq!(request_path("https://app.example:8443/a/b?c=d"), "/a/b");
        assert_eq!(request_path("https://app.example"), "/");
        // Relative unchanged.
        assert_eq!(request_path("/x?q=1"), "/x");
        assert_eq!(request_path("/"), "/");
    }

    #[test]
    fn fullstack_absolute_uri_keeps_the_origin_through_prepare() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        let config = config_from_manifest(
            root.path(),
            WorkerManifest {
                name: "tanstack-demo".into(),
                adapter: Some("tanstack".into()),
                base_path: Some("/app".into()),
                client_dir: Some("client".into()),
                kind: Some("fullstack".into()),
                ssr_entrypoint: Some("server/server.js".into()),
                ..WorkerManifest::default()
            },
        );

        // Nested route: the base is inserted after the authority, query
        // kept.
        let (request, _) =
            prepare_fullstack_request(req("https://app.example/x?q=1"), &config).unwrap();
        assert_eq!(request.uri, "https://app.example/app/x?q=1");

        // Root collapse (sveltekit/tanstack): the authority survives the
        // collapse to the base, with its trailing slash and the query.
        let (request, _) =
            prepare_fullstack_request(req("https://app.example/?tab=1"), &config).unwrap();
        assert_eq!(request.uri, "https://app.example/app/?tab=1");
        assert_eq!(request.base_href.as_deref(), Some("/app/"));
    }

    #[test]
    fn deno_framework_requests_receive_their_configured_base_path() {
        let root = tempfile::tempdir().unwrap();
        for adapter in ["astro", "fresh", "nextjs", "nuxt", "remix", "solidstart"] {
            let config = config_from_manifest(
                root.path(),
                WorkerManifest {
                    name: format!("{adapter}-demo"),
                    adapter: Some(adapter.into()),
                    base_path: Some(format!("/{adapter}-demo")),
                    kind: Some("fullstack".into()),
                    ssr_entrypoint: Some("server.js".into()),
                    ..WorkerManifest::default()
                },
            );

            let (root_request, _) = prepare_fullstack_request(req("/"), &config).unwrap();
            assert_eq!(root_request.uri, format!("/{adapter}-demo"));

            let (nested_request, runtime_config) =
                prepare_fullstack_request(req("/about?tab=1"), &config).unwrap();
            assert_eq!(nested_request.uri, format!("/{adapter}-demo/about?tab=1"));
            assert_eq!(runtime_config.entrypoint.as_deref(), Some("server.js"));
        }
    }

    #[test]
    fn router_framework_roots_keep_their_expected_trailing_slash() {
        let root = tempfile::tempdir().unwrap();
        for adapter in ["sveltekit", "tanstack"] {
            let config = config_from_manifest(
                root.path(),
                WorkerManifest {
                    name: format!("{adapter}-demo"),
                    adapter: Some(adapter.into()),
                    base_path: Some(format!("/{adapter}-demo")),
                    client_dir: Some("client".into()),
                    kind: Some("fullstack".into()),
                    ssr_entrypoint: Some("server.js".into()),
                    ..WorkerManifest::default()
                },
            );
            let request = req("/?preview=1");
            let (request, _) = prepare_fullstack_request(request, &config).unwrap();

            assert_eq!(request.uri, format!("/{adapter}-demo/?preview=1"));
        }
    }

    #[test]
    fn router_framework_root_base_keeps_a_single_slash() {
        let root = tempfile::tempdir().unwrap();
        for adapter in ["sveltekit", "tanstack"] {
            let config = config_from_manifest(
                root.path(),
                WorkerManifest {
                    name: format!("{adapter}-demo"),
                    adapter: Some(adapter.into()),
                    base_path: Some("/".into()),
                    client_dir: Some("client".into()),
                    kind: Some("fullstack".into()),
                    ssr_entrypoint: Some("server.js".into()),
                    ..WorkerManifest::default()
                },
            );

            let (request, _) = prepare_fullstack_request(req("/"), &config).unwrap();
            assert_eq!(request.uri, "/");
            assert_eq!(request.base_href.as_deref(), Some("/"));
            let x_base = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-base"))
                .map(|(_, value)| value.as_str());
            assert_eq!(x_base, Some("/"));

            let (request, _) = prepare_fullstack_request(req("/?preview=1"), &config).unwrap();
            assert_eq!(request.uri, "/?preview=1");

            let (request, _) = prepare_fullstack_request(req("/about"), &config).unwrap();
            assert_eq!(request.uri, "/about");
        }

        let config = config_from_manifest(
            root.path(),
            WorkerManifest {
                name: "sveltekit-demo".into(),
                adapter: Some("sveltekit".into()),
                client_dir: Some("client".into()),
                kind: Some("fullstack".into()),
                ssr_entrypoint: Some("server.js".into()),
                ..WorkerManifest::default()
            },
        );
        let request = SerializedRequest {
            method: "GET".into(),
            uri: "/".into(),
            headers: vec![],
            body: None,
            request_id: "req".into(),
            base_href: None,
        };
        let (request, _) = prepare_fullstack_request(request, &config).unwrap();
        assert_eq!(request.uri, "/");
    }

    #[test]
    fn lume_serves_directory_indexes_and_clean_html_routes() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("_site/about")).unwrap();
        fs::write(
            root.path().join("_site/index.html"),
            "<html><head></head><body>Lume home</body></html>",
        )
        .unwrap();
        fs::write(
            root.path().join("_site/about/index.html"),
            "<html><head></head><body>Lume about</body></html>",
        )
        .unwrap();
        fs::write(
            root.path().join("_site/contact.html"),
            "<html><head></head><body>Lume contact</body></html>",
        )
        .unwrap();
        let config = config_from_manifest(
            root.path(),
            WorkerManifest {
                name: "lume-demo".into(),
                adapter: Some("lume".into()),
                base_path: Some("/lume-demo".into()),
                client_dir: Some("_site".into()),
                entrypoint: Some("_site/index.html".into()),
                kind: Some("fullstack".into()),
                ..WorkerManifest::default()
            },
        );

        for (path, expected) in [
            ("/", "Lume home"),
            ("/about", "Lume about"),
            ("/about/", "Lume about"),
            ("/contact", "Lume contact"),
        ] {
            let response = try_serve_fullstack_asset(&req(path), &config)
                .unwrap()
                .unwrap();
            assert_eq!(response.status, 200);
            assert!(String::from_utf8_lossy(response.body.unwrap().as_ref()).contains(expected));
        }
    }

    #[test]
    fn tanstack_serves_existing_public_files_outside_the_asset_prefixes() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/icons")).unwrap();
        fs::write(root.path().join("client/og-image.png"), b"\x89PNG-data").unwrap();
        fs::write(root.path().join("client/icons/a.svg"), b"<svg/>").unwrap();
        let config = config(root.path());

        let image = try_serve_fullstack_asset(&req("/og-image.png"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(image.status, 200);
        assert_eq!(
            image
                .headers
                .iter()
                .find(|(name, _)| name == "content-type")
                .unwrap()
                .1,
            "image/png"
        );
        assert_eq!(image.body.unwrap().as_ref(), b"\x89PNG-data");

        let icon = try_serve_fullstack_asset(&req("/icons/a.svg"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(icon.status, 200);
        assert_eq!(
            icon.headers
                .iter()
                .find(|(name, _)| name == "content-type")
                .unwrap()
                .1,
            "image/svg+xml"
        );
        assert_eq!(icon.body.unwrap().as_ref(), b"<svg/>");
    }

    #[test]
    fn tanstack_leaves_missing_or_server_paths_to_ssr() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/api")).unwrap();
        fs::write(root.path().join("client/api/x"), "not an asset").unwrap();
        let config = config(root.path());

        for path in [
            "/issues",
            "/",
            "/api/x",
            "/_serverFn/y",
            "/%2e%2e/server.js",
            "/%E0%A4%A",
        ] {
            let served = try_serve_fullstack_asset(&req(path), &config).unwrap();
            assert!(served.is_none(), "expected SSR fallback for {path}");
        }
    }

    // D30 (P1): symlinks dentro de `clientDir` não podem revelar dotfiles;
    // a regra de componentes vale também para o caminho canônico.
    #[cfg(unix)]
    #[test]
    fn tanstack_public_files_do_not_follow_symlinks_to_dotfiles() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        fs::write(root.path().join("client/.env"), "PRIVATE=secret\n").unwrap();
        symlink(".env", root.path().join("client/public-link")).unwrap();
        let config = config(root.path());

        let served = try_serve_fullstack_asset(&req("/public-link"), &config).unwrap();
        assert!(served.is_none(), "symlink to dotfile must fall to SSR");
    }

    // D30 (P1): symlink para dentro de um diretório oculto também cai no SSR.
    #[cfg(unix)]
    #[test]
    fn tanstack_public_files_do_not_follow_symlinks_into_dot_dirs() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/.git")).unwrap();
        fs::write(root.path().join("client/.git/config"), "core = bare").unwrap();
        symlink(".git/config", root.path().join("client/cfg")).unwrap();
        let config = config(root.path());

        let served = try_serve_fullstack_asset(&req("/cfg"), &config).unwrap();
        assert!(served.is_none(), "symlink into dot dir must fall to SSR");
    }

    // D30: symlink para arquivo regular continua legítimo e é servido.
    #[cfg(unix)]
    #[test]
    fn tanstack_public_files_follow_symlinks_to_regular_files() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client")).unwrap();
        fs::write(root.path().join("client/real.txt"), "public content").unwrap();
        symlink("real.txt", root.path().join("client/alias.txt")).unwrap();
        let config = config(root.path());

        let res = try_serve_fullstack_asset(&req("/alias.txt"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.body.unwrap().as_ref(), b"public content");
    }

    // D30 (P1): nenhum dotfile sai pela via de arquivos públicos, seja em
    // qualquer posição do path ou em forma percent-encoded.
    #[test]
    fn tanstack_public_files_never_serve_dotfiles() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/.git")).unwrap();
        fs::create_dir_all(root.path().join("client/sub")).unwrap();
        fs::write(root.path().join("client/.env"), "PRIVATE=secret\n").unwrap();
        fs::write(root.path().join("client/.git/config"), "core = bare").unwrap();
        fs::write(root.path().join("client/sub/.secret"), "hidden").unwrap();
        let config = config(root.path());

        for path in ["/.env", "/.git/config", "/sub/.secret", "/%2eenv"] {
            let served = try_serve_fullstack_asset(&req(path), &config).unwrap();
            assert!(served.is_none(), "expected SSR fallback for {path}");
        }
    }

    // D30: `.well-known` só é exceção como PRIMEIRO componente (D6: o
    // caminho é do app); dotfile abaixo dele continua caindo no SSR.
    #[test]
    fn tanstack_public_files_allow_well_known() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/.well-known")).unwrap();
        fs::write(
            root.path().join("client/.well-known/security.txt"),
            "Contact: sec@example.test",
        )
        .unwrap();
        fs::write(root.path().join("client/.well-known/.hidden"), "secret").unwrap();
        let config = config(root.path());

        let response = try_serve_fullstack_asset(&req("/.well-known/security.txt"), &config)
            .unwrap()
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            response.body.unwrap().as_ref(),
            b"Contact: sec@example.test"
        );

        let hidden = try_serve_fullstack_asset(&req("/.well-known/.hidden"), &config).unwrap();
        assert!(
            hidden.is_none(),
            "dotfile under .well-known must fall to SSR"
        );
    }

    // D30 (P2): o check de rota de servidor TanStack vale também para o
    // path decodificado — `/%61pi/x` é `/api/x` e não vira estático.
    #[test]
    fn tanstack_public_files_check_server_paths_after_decoding() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/api")).unwrap();
        fs::create_dir_all(root.path().join("client/_serverFn")).unwrap();
        fs::write(root.path().join("client/api/x"), "static").unwrap();
        fs::write(root.path().join("client/_serverFn/y"), "static").unwrap();
        let config = config(root.path());

        for path in ["/%61pi/x", "/_server%46n/y"] {
            let served = try_serve_fullstack_asset(&req(path), &config).unwrap();
            assert!(served.is_none(), "expected SSR fallback for {path}");
        }
    }

    // ---- EDG-4: pre-compressed variant serving ------------------------------

    fn req_with_headers(uri: &str, headers: &[(&str, &str)]) -> SerializedRequest {
        SerializedRequest {
            method: "GET".into(),
            uri: uri.into(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: None,
            request_id: "req".into(),
            base_href: Some("/tanstack-demo/".into()),
        }
    }

    fn fullstack_root_with_variant() -> (tempfile::TempDir, WorkerConfig) {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(
            root.path().join("client/assets/app-a1b2c3d4.js"),
            vec![b'j'; 2048],
        )
        .unwrap();
        let variant_config = config(root.path());
        crate::precompress::precompress_worker_assets(
            root.path(),
            &edger_core::ExecutionKind::Fullstack {
                adapter: "tanstack".into(),
            },
            &variant_config,
            u64::MAX,
        );
        let final_config = config(root.path());
        (root, final_config)
    }

    fn response_header<'a>(response: &'a SerializedResponse, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn fullstack_serves_negotiated_variant_with_original_etag_and_vary() {
        let (root, config) = fullstack_root_with_variant();
        let original = fs::read(root.path().join("client/assets/app-a1b2c3d4.js")).unwrap();

        let br = try_serve_fullstack_asset(
            &req_with_headers("/assets/app-a1b2c3d4.js", &[("accept-encoding", "br")]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(br.status, 200);
        assert_eq!(response_header(&br, "content-encoding"), Some("br"));
        assert_eq!(
            response_header(&br, "content-type"),
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(
            response_header(&br, "cache-control"),
            Some("public, max-age=31536000, immutable")
        );
        assert!(response_header(&br, "vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("accept-encoding")));
        assert_eq!(
            response_header(&br, "etag"),
            Some(crate::static_spa::weak_etag(&original).as_str())
        );
        assert_eq!(
            br.body.unwrap().as_ref(),
            fs::read(root.path().join("client/assets/app-a1b2c3d4.js.br"))
                .unwrap()
                .as_slice()
        );

        // `br;q=0, gzip` negotiates gzip; the header lookup is
        // case-insensitive.
        let gz = try_serve_fullstack_asset(
            &req_with_headers(
                "/assets/app-a1b2c3d4.js",
                &[("Accept-Encoding", "br;q=0, gzip")],
            ),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(response_header(&gz, "content-encoding"), Some("gzip"));
        assert_eq!(
            response_header(&gz, "etag"),
            Some(crate::static_spa::weak_etag(&original).as_str())
        );
    }

    #[test]
    fn fullstack_identity_of_variant_asset_carries_vary_but_no_encoding() {
        let (root, config) = fullstack_root_with_variant();
        let original = fs::read(root.path().join("client/assets/app-a1b2c3d4.js")).unwrap();

        let identity = try_serve_fullstack_asset(
            &req_with_headers(
                "/assets/app-a1b2c3d4.js",
                &[("accept-encoding", "identity")],
            ),
            &config,
        )
        .unwrap()
        .unwrap();
        assert!(response_header(&identity, "content-encoding").is_none());
        assert!(response_header(&identity, "vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("accept-encoding")));
        assert_eq!(identity.body.unwrap().as_ref(), original.as_slice());

        // No Accept-Encoding header at all: same identity + vary.
        let bare = try_serve_fullstack_asset(&req("/assets/app-a1b2c3d4.js"), &config)
            .unwrap()
            .unwrap();
        assert!(response_header(&bare, "content-encoding").is_none());
        assert!(response_header(&bare, "vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("accept-encoding")));
        assert_eq!(bare.body.unwrap().as_ref(), original.as_slice());
    }

    #[test]
    fn fullstack_without_variants_keeps_current_behavior() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(root.path().join("client/assets/app.css"), "body{}").unwrap();
        let config = config(root.path());

        let res = try_serve_fullstack_asset(
            &req_with_headers("/assets/app.css", &[("accept-encoding", "br")]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert!(response_header(&res, "content-encoding").is_none());
        assert!(
            response_header(&res, "vary").is_none(),
            "no variant, no vary"
        );
        assert_eq!(res.body.unwrap().as_ref(), b"body{}");
    }

    #[test]
    fn fullstack_symlinked_variant_is_never_served() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(root.path().join("client/index.html"), "<html></html>").unwrap();
        let original = vec![b'y'; 2048];
        fs::write(root.path().join("client/assets/app-a1b2c3d4.js"), &original).unwrap();
        // The `.br` variant is a symlink to a file OUTSIDE the worker: the
        // variant must be refused, never the external bytes served.
        let external = b"EXTERNAL-FULLSTACK-BYTES";
        fs::write(outside.path().join("external.br"), external).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("external.br"),
            root.path().join("client/assets/app-a1b2c3d4.js.br"),
        )
        .unwrap();
        let config = config(root.path());

        let res = try_serve_fullstack_asset(
            &req_with_headers("/assets/app-a1b2c3d4.js", &[("accept-encoding", "br")]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.status, 200);
        // Identity original: no content-encoding, no Vary, original bytes.
        assert!(response_header(&res, "content-encoding").is_none());
        assert!(
            response_header(&res, "vary").is_none(),
            "a symlinked variant is not a variant: no Vary"
        );
        assert_eq!(res.body.unwrap().as_ref(), original.as_slice());
    }

    #[test]
    fn fullstack_html_variant_is_never_served() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("client/assets")).unwrap();
        fs::write(root.path().join("client/index.html"), "<html></html>").unwrap();
        let html = "<html><body>page</body></html>".repeat(50);
        fs::write(root.path().join("client/assets/page.html"), &html).unwrap();
        // A framework-built variant of the HTML (a regular file): it must
        // never be served — the HTML is transformed at runtime (base href /
        // env) and the variant would skip that transformation.
        let shipped = b"PRE-COMPRESSED-HTML-VARIANT";
        fs::write(root.path().join("client/assets/page.html.br"), shipped).unwrap();
        let config = config(root.path());

        let res = try_serve_fullstack_asset(
            &req_with_headers("/assets/page.html", &[("accept-encoding", "br")]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.status, 200);
        assert!(
            response_header(&res, "content-encoding").is_none(),
            "HTML never negotiates a variant"
        );
        assert_eq!(res.body.unwrap().as_ref(), html.as_bytes());

        // The identity of an HTML asset does not advertise a variant either.
        let identity = try_serve_fullstack_asset(&req("/assets/page.html"), &config)
            .unwrap()
            .unwrap();
        assert!(response_header(&identity, "vary").is_none());
        assert_eq!(identity.body.unwrap().as_ref(), html.as_bytes());
    }
}
