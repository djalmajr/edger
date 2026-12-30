//! EDG-69: the value of a secret in an external vault, managed by REST and MCP.
//!
//! A real OpenBao (`EDGER_BAO_BIN`), the real `edger` binary and real Deno. EdgeR logs
//! in with a signed token (the `jwt` method, the same call as the one of Kubernetes)
//! and its policy only reads the folder of the apps. The values are made up.

#![cfg(unix)]

#[path = "support/clean_env.rs"]
mod clean_env;
use clean_env::CleanEnv;
#[path = "support/edger_port.rs"]
mod edger_port;
use edger_port::Port;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::{Client, Method};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{json, Value};

const ROOT_KEY: &str = "edg69-local-root";
const BAO_ROOT: &str = "edg69-openbao-root";
const ONE: &str = "edg69-value-one-1f27";
const TWO: &str = "edg69-value-two-22bc";
const OF_ANOTHER_APP: &str = "edg69-value-other-3a90";
const OUTSIDE: &str = "edg69-value-outside-4d11";
const VALUES: [&str; 4] = [ONE, TWO, OF_ANOTHER_APP, OUTSIDE];

const APP: &str = "export default () => { \
    const key = Deno.env.get('KEY') ?? 'absent'; \
    console.log(`the key is ${key} here`); \
    return Response.json({ key: new TextEncoder().encode(key).toHex(), pid: Deno.pid }); };";

/// What the app answers for that value: nothing else in the test may have the value.
fn hex(value: &str) -> String {
    value.bytes().map(|byte| format!("{byte:02x}")).collect()
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Lab {
    client: Client,
    bao: Option<Process>,
    bao_url: String,
    edger: Option<Process>,
    url: String,
    dir: tempfile::TempDir,
}

fn output(path: &Path) -> (Stdio, Stdio) {
    let file = fs::File::create(path).unwrap();
    (file.try_clone().unwrap().into(), file.into())
}

/// The public key of the tokens, for OpenBao, and one token for EdgeR.
fn signed_token() -> (String, String) {
    let random = ring::rand::SystemRandom::new();
    let document = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
    // The header of an Ed25519 SubjectPublicKeyInfo.
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(pair.public_key().as_ref());
    let public = format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        BASE64.encode(der)
    );
    let now = jsonwebtoken::get_current_timestamp();
    let claims = json!({"sub": "edger", "aud": "vault", "iat": now, "exp": now + 3600});
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    let key = jsonwebtoken::EncodingKey::from_ed_der(document.as_ref());
    (
        public,
        jsonwebtoken::encode(&header, &claims, &key).unwrap(),
    )
}

impl Lab {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let bin = std::env::var("EDGER_BAO_BIN").expect("EDGER_BAO_BIN names the OpenBao binary");
        let port = Port::free();
        let address = format!("127.0.0.1:{}", port.number());
        let (out, err) = output(&dir.path().join("bao.log"));
        // The development server: in memory, open, with KV v2 at `secret`.
        let bao = Command::new(bin)
            .args(["server", "-dev", "-dev-no-store-token"])
            .arg(format!("-dev-listen-address={address}"))
            .arg(format!("-dev-root-token-id={BAO_ROOT}"))
            .env("HOME", dir.path())
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("start OpenBao");
        let mut lab = Self {
            client,
            bao: Some(Process(bao)),
            bao_url: format!("http://{address}"),
            edger: None,
            url: String::new(),
            dir,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let ready = format!("{}/v1/secret/config", lab.bao_url);
        loop {
            let asked = lab.client.get(&ready).header("x-vault-token", BAO_ROOT);
            if asked.send().await.is_ok_and(|it| it.status().is_success()) {
                break;
            }
            assert!(Instant::now() < deadline, "{}", lab.text("bao.log"));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (public, token) = signed_token();
        fs::write(lab.dir.path().join("jwt"), token).unwrap();
        let policy = "path \"secret/data/edger/*\" { capabilities = [\"read\"] }";
        lab.bao("PUT", "sys/policies/acl/edger", json!({ "policy": policy }))
            .await;
        lab.bao("POST", "sys/auth/jwt", json!({"type": "jwt"}))
            .await;
        let keys = json!({ "jwt_validation_pubkeys": [public] });
        lab.bao("POST", "auth/jwt/config", keys).await;
        let role = json!({
            "role_type": "jwt", "user_claim": "sub", "bound_subject": "edger",
            "bound_audiences": ["vault"], "token_policies": ["edger"], "token_ttl": "1h",
        });
        lab.bao("POST", "auth/jwt/role/edger", role).await;
        lab.start_edger();
        lab
    }

    fn start_edger(&mut self) {
        self.edger = None;
        let dir = self.dir.path().to_owned();
        for folder in ["apps", "core", "overlays"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        fs::write(dir.join("master"), [7u8; 32]).unwrap();
        let log = dir.join("edger.log");
        let mut port = Port::free();
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        command
            .clean_env()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("EDGER_DENO_BIN", deno())
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("RUNTIME_WORKER_DIRS", dir.join("apps"))
            .env("EDGER_CORE_WORKER_DIR", dir.join("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", dir.join("overlays"))
            .env("EDGER_SECRETS_KEY_FILE", dir.join("master"))
            .env("EDGER_SECRETS_KV_URL", &self.bao_url)
            .env("EDGER_SECRETS_KV_PREFIX", "edger/apps")
            .env("EDGER_SECRETS_KV_ROLE", "edger")
            .env("EDGER_SECRETS_KV_AUTH_PATH", "jwt")
            .env("EDGER_SECRETS_KV_JWT_FILE", dir.join("jwt"))
            .env("EDGER_SECRETS_KV_TIMEOUT_MS", "1000")
            .stdin(Stdio::null());
        let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(60));
        self.url = format!("http://127.0.0.1:{}", port.number());
        self.edger = Some(Process(child));
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    async fn bao(&self, method: &str, path: &str, body: Value) {
        let url = format!("{}/v1/{path}", self.bao_url);
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        let request = self.client.request(method, url).json(&body);
        let answer = request
            .header("x-vault-token", BAO_ROOT)
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_success(), "{path}: {}", answer.status());
    }

    async fn write(&self, path: &str, value: &str) {
        let body = json!({"data": {"password": value}});
        self.bao("POST", &format!("secret/data/{path}"), body).await;
    }

    /// Any answer of the control plane: no value is ever in it.
    async fn call(&self, method: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(key);
        if !body.is_null() {
            request = request.json(&body);
        }
        let answer = request.send().await.unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        for value in VALUES {
            assert!(!text.contains(value), "{path} answers a value");
        }
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn bind(&self, app: &str, key: &str, body: Value) -> (u16, Value) {
        let path = format!("/api/admin/workers/{app}/secrets/KEY/reference");
        self.call("PUT", &path, key, body).await
    }

    async fn tool(&self, key: &str, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
        let (status, answer) = self.call("POST", "/api/mcp", key, body).await;
        assert_eq!(status, 200, "{answer}");
        answer["result"].clone()
    }

    async fn tools(&self, key: &str) -> Vec<String> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let (_, answer) = self.call("POST", "/api/mcp", key, body).await;
        let tools = answer["result"]["tools"].as_array().unwrap().iter();
        tools
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    /// An API key for `shop` with these permissions.
    async fn key(&self, permissions: &[&str]) -> String {
        let body = json!({"name": "agent", "permissions": permissions, "workers": ["shop"],
            "namespaces": ["*"]});
        let (status, made) = self.call("POST", "/api/admin/keys", ROOT_KEY, body).await;
        assert!((200..300).contains(&status), "{made}");
        let raw = ["rawKey", "key", "secret"]
            .into_iter()
            .find_map(|it| made[it].as_str());
        raw.unwrap_or_else(|| panic!("the fields of a new key: {made}"))
            .to_owned()
    }

    fn put_app(&self, name: &str, version: &str, more: &str) {
        let dir = self.dir.path().join(format!("apps/{name}@{version}"));
        fs::create_dir_all(&dir).unwrap();
        let manifest = format!(
            "name: {name}\nversion: {version}\nentrypoint: index.ts\nkind: fetch\nttl: 5m\n\
             secrets: [KEY]\n{more}"
        );
        fs::write(dir.join("manifest.yaml"), manifest).unwrap();
        fs::write(dir.join("index.ts"), APP).unwrap();
    }

    async fn visit(&self, path: &str) -> (u16, Value) {
        self.call("GET", path, ROOT_KEY, Value::Null).await
    }

    async fn recycle(&self, app: &str, version: &str) {
        let path = format!("/api/admin/workers/{app}/recycle?version={version}");
        let (status, body) = self.call("POST", &path, ROOT_KEY, Value::Null).await;
        assert_eq!(status, 200, "{body}");
    }
}

fn deno() -> PathBuf {
    std::env::var_os("EDGER_DENO_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| "deno".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real OpenBao and Deno: run with EDGER_BAO_BIN and EDGER_DENO_BIN"]
async fn an_app_uses_a_version_of_the_external_vault_that_agents_manage_without_the_value() {
    let mut lab = Lab::start().await;
    lab.write("edger/apps/shop/db", ONE).await;
    lab.write("edger/apps/other/db", OF_ANOTHER_APP).await;
    lab.write("team/db", OUTSIDE).await;
    lab.put_app("shop", "1.0.0", "");
    let (status, _) = lab
        .call(
            "POST",
            "/api/admin/workers/rescan",
            ROOT_KEY,
            json!({"dryRun": false}),
        )
        .await;
    assert_eq!(status, 200);

    // Three permissions, and none gives another one.
    let db = json!({"key": "db", "field": "password"});
    let lists = lab.key(&["secrets:read"]).await;
    let binds = lab.key(&["secrets:bind"]).await;
    let rotates = lab.key(&["secrets:rotate"]).await;
    let writes = lab.key(&["secrets:write", "secrets:read"]).await;
    let rotate = "/api/admin/workers/shop/secrets/KEY/rotate";
    for key in [&lists, &rotates, &writes] {
        assert_eq!(lab.bind("shop", key, db.clone()).await.0, 403);
        let refused = lab
            .tool(
                key,
                "edger.bind_secret",
                json!({"name": "shop", "secret": "KEY", "key": "db", "field": "password"}),
            )
            .await;
        assert_eq!(refused["isError"], true, "{refused}");
    }
    for key in [&lists, &binds, &writes] {
        assert_eq!(lab.call("POST", rotate, key, Value::Null).await.0, 403);
    }
    assert_eq!(
        lab.tools(&binds).await,
        ["edger.list_capabilities", "edger.bind_secret"]
    );
    assert_eq!(
        lab.tools(&rotates).await,
        ["edger.list_capabilities", "edger.rotate_secret"]
    );
    // The scope of the key, by the route and by the tool.
    assert_eq!(lab.bind("other", &binds, db.clone()).await.0, 403);
    let other = json!({"name": "other", "secret": "KEY", "key": "db", "field": "password"});
    assert_eq!(
        lab.tool(&binds, "edger.bind_secret", other).await["isError"],
        true
    );

    // No spelling reaches the folder of another app, and a value is not taken.
    for key in [
        "../other/db",
        "..%2fother/db",
        "/edger/apps/other/db",
        "a/../../other/db",
    ] {
        let body = json!({"key": key, "field": "password"});
        let (status, answer) = lab.bind("shop", &binds, body).await;
        assert_eq!(
            (status, &answer["code"]),
            (400, &json!("VALIDATION_ERROR")),
            "{key}"
        );
    }
    let with_value = json!({"key": "db", "field": "password", "value": ONE});
    assert_eq!(lab.bind("shop", &binds, with_value).await.0, 400);
    for missing in [
        json!({"key": "nothing", "field": "password"}),
        json!({"key": "db", "field": "nothing"}),
        json!({"key": "db", "field": "password", "version": 9}),
    ] {
        let (status, answer) = lab.bind("shop", &binds, missing).await;
        assert_eq!(
            (status, &answer["code"]),
            (404, &json!("SECRET_REFERENCE_MISSING"))
        );
    }

    // Bound, and the app has the value.
    let (status, bound) = lab.bind("shop", &binds, db.clone()).await;
    assert_eq!(status, 200, "{bound}");
    assert_eq!(
        (&bound["status"], &bound["version"]),
        (&json!("bound"), &json!(1))
    );
    assert_eq!(
        bound["reference"],
        json!({"key": "db", "field": "password", "version": 1})
    );
    let (_, again) = lab.bind("shop", &binds, db.clone()).await;
    assert_eq!(
        (&again["status"], &again["version"]),
        (&json!("unchanged"), &json!(1))
    );
    let (status, first) = lab.visit("/shop/").await;
    assert_eq!((status, &first["key"]), (200, &json!(hex(ONE))), "{first}");

    // A new value there changes nothing by itself, not even in a new process.
    lab.write("edger/apps/shop/db", TWO).await;
    lab.recycle("shop", "1.0.0").await;
    let (_, second) = lab.visit("/shop/").await;
    assert_eq!(second["key"], hex(ONE));
    assert_ne!(second["pid"], first["pid"]);

    // A version of the app that asks for the first one keeps it.
    lab.put_app("shop", "0.9.0", "secretVersions: { KEY: 1 }\n");
    let rescan = json!({"dryRun": false});
    lab.call("POST", "/api/admin/workers/rescan", ROOT_KEY, rescan)
        .await;
    let turn = json!({"name": "shop", "secret": "KEY"});
    let rotated = lab
        .tool(&rotates, "edger.rotate_secret", turn.clone())
        .await;
    let content = &rotated["structuredContent"];
    assert_eq!(content["status"], "rotated", "{rotated}");
    assert_eq!(
        (&content["version"], &content["reference"]["version"]),
        (&json!(2), &json!(2))
    );
    let unchanged = lab
        .tool(&rotates, "edger.rotate_secret", turn.clone())
        .await;
    assert_eq!(unchanged["structuredContent"]["status"], "unchanged");
    // To start the processes again is another permission.
    let now = json!({"name": "shop", "secret": "KEY", "recycle": true});
    let refused = lab.tool(&rotates, "edger.rotate_secret", now.clone()).await;
    assert_eq!(refused["isError"], true);
    let done = lab.tool(ROOT_KEY, "edger.rotate_secret", now).await;
    let recycled = &done["structuredContent"]["recycled"];
    assert_eq!(recycled.as_array().map(Vec::len), Some(1), "{done}");
    assert_eq!(lab.visit("/shop/").await.1["key"], hex(TWO));
    assert_eq!(lab.visit("/shop@0.9.0/").await.1["key"], hex(ONE));

    // The list has where the values are, and only that.
    let list = lab
        .tool(&lists, "edger.list_secrets", json!({"name": "shop"}))
        .await;
    let list = &list["structuredContent"];
    let list = list.get("items").unwrap_or(list);
    assert_eq!(list[0]["reference"]["version"], 2, "{list}");
    assert_eq!(list[0]["versions"][1]["reference"]["version"], 1);

    // Back to the first one, by its number in EdgeR.
    let restore = "/api/admin/workers/shop/secrets/KEY/restore?version=1&recycle=true";
    assert_eq!(
        lab.call("POST", restore, ROOT_KEY, Value::Null).await.0,
        200
    );
    assert_eq!(lab.visit("/shop/").await.1["key"], hex(ONE));

    // The vault is away: what runs goes on, and a new EdgeR does not start the app
    // without the variable. It comes back by itself.
    let bao = lab.bao.take().unwrap();
    let pid = bao.0.id().to_string();
    let signal = |name: &str| Command::new("kill").args([name, &pid]).status().unwrap();
    assert!(signal("-STOP").success());
    assert_eq!(lab.visit("/shop/").await.0, 200);
    lab.start_edger();
    let (status, away) = lab.visit("/shop/").await;
    assert_eq!(status, 500, "{away}");
    let log = lab.text("edger.log");
    assert!(log.contains("SECRET_PROVIDER_UNAVAILABLE"), "{log}");
    let (status, answer) = lab.bind("shop", ROOT_KEY, db).await;
    assert_eq!(
        (status, &answer["code"]),
        (503, &json!("SECRET_PROVIDER_UNAVAILABLE"))
    );
    assert!(signal("-CONT").success());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = lab.visit("/shop/").await;
        if status == 200 {
            assert_eq!(body["key"], hex(ONE));
            break;
        }
        assert!(Instant::now() < deadline, "{body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // The app wrote the value to its console: it is out of the log and the events.
    let deadline = Instant::now() + Duration::from_secs(30);
    let events = "/api/admin/observability/events?limit=200";
    loop {
        let (_, events) = lab.visit(events).await;
        if events.to_string().contains("the key is [redacted] here") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the console never arrived: {events}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let log = lab.text("edger.log");
    assert!(log.contains("the key is [redacted] here"));
    let token = lab.text("jwt");
    for value in VALUES
        .into_iter()
        .chain([token.as_str(), lab.bao_url.as_str()])
    {
        assert!(!log.contains(value), "the log has what it may not");
    }
    drop(bao);
}
