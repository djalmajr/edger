//! EDG-102: `edger admin` drives the real binary end to end — install,
//! list, disable, enable, promote, recycle, secrets, keys and delete —
//! plus the credential never leaking, and a proxy never receiving a call.

#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clean_env::CleanEnv;
use edger_port::Port;

const ROOT: &str = "edg102-root-secret";

struct Server(Child, Port);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn zip_package(files: &[(&str, &str)]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn app_zip(version: &str) -> Vec<u8> {
    zip_package(&[
        (
            "manifest.yaml",
            &format!("name: cli-app\nversion: \"{version}\"\nentrypoint: index.ts\nkind: fetch\n"),
        ),
        ("index.ts", "Deno.serve(() => new Response(\"hello\"));"),
    ])
}

fn start_server(volume: &Path) -> Server {
    for dir in ["home", "apps", "core", "overlay"] {
        std::fs::create_dir_all(volume.join(dir)).unwrap();
    }
    let secrets_key = volume.join("secrets.key");
    std::fs::write(&secrets_key, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let log = volume.join("edger.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", volume.join("home"))
        .env("ROOT_API_KEY", ROOT)
        .env("EDGER_BIND", "127.0.0.1")
        .env("RUNTIME_WORKER_DIRS", volume.join("apps"))
        .env("EDGER_CORE_WORKER_DIR", volume.join("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", volume.join("overlay"))
        .env("EDGER_API_KEYS_DB", volume.join("keys.db"))
        .env("EDGER_SECRETS_KEY_FILE", &secrets_key)
        .env("EDGER_APP_SECRETS_DB", volume.join("app-secrets.db"))
        .env(
            "EDGER_DENO_BIN",
            std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into()),
        );
    let mut port = Port::free();
    let child = edger_port::launch(&mut command, &mut port, &log, Duration::from_secs(60));
    Server(child, port)
}

fn admin(port: &Port, args: &[&str], stdin: Option<&[u8]>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .arg("admin")
        .args(args)
        .clean_env()
        .env("PORT", port.number().to_string())
        .env("EDGER_BIND", "127.0.0.1")
        .env("ROOT_API_KEY", ROOT)
        .env("PATH", std::env::var("PATH").unwrap())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(bytes) = stdin {
        child.stdin.as_mut().unwrap().write_all(bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn assert_ok(output: &std::process::Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(ROOT),
        "{what} printed the credential"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(ROOT),
        "{what} printed the credential on stderr"
    );
}

fn text(output: &std::process::Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn admin_drives_the_local_instance_end_to_end() {
    let volume = tempfile::tempdir().unwrap();
    let root = volume.path();
    let server = start_server(root);
    let port = &server.1;

    // Check a package: the answer describes it, and nothing is installed.
    let first = root.join("v1.zip");
    std::fs::write(&first, app_zip("1.0.0")).unwrap();
    let inspected = admin(port, &["workers", "inspect", first.to_str().unwrap()], None);
    assert_ok(&inspected, "inspect");
    assert!(
        text(&inspected).contains("name: cli-app\n"),
        "{}",
        text(&inspected)
    );
    let listed = admin(port, &["workers", "list"], None);
    assert!(!text(&listed).contains("cli-app"), "{}", text(&listed));

    // Install two versions and list them.
    assert_ok(
        &admin(port, &["workers", "install", first.to_str().unwrap()], None),
        "install 1.0.0",
    );
    let second = root.join("v2.zip");
    std::fs::write(&second, app_zip("2.0.0")).unwrap();
    assert_ok(
        &admin(
            port,
            &["workers", "install", second.to_str().unwrap()],
            None,
        ),
        "install 2.0.0",
    );
    let listed = admin(port, &["workers", "list"], None);
    assert_ok(&listed, "list");
    assert!(text(&listed).contains("cli-app"), "{}", text(&listed));
    assert!(text(&listed).contains("2.0.0"), "{}", text(&listed));

    // Promote, disable, enable and recycle through the CLI.
    assert_ok(
        &admin(port, &["workers", "promote", "cli-app", "2.0.0"], None),
        "promote",
    );
    assert_ok(
        &admin(
            port,
            &["workers", "disable", "cli-app", "--version", "1.0.0"],
            None,
        ),
        "disable",
    );
    assert_ok(
        &admin(
            port,
            &["workers", "enable", "cli-app", "--version", "1.0.0"],
            None,
        ),
        "enable",
    );
    assert_ok(
        &admin(port, &["workers", "recycle", "cli-app", "1.0.0"], None),
        "recycle",
    );

    // Secrets: set from stdin only, list, delete with --yes.
    assert_ok(
        &admin(
            port,
            &["secrets", "set", "cli-app", "TOKEN"],
            Some(b"s3cret-value\n"),
        ),
        "secrets set",
    );
    let listed = admin(port, &["secrets", "list", "cli-app"], None);
    assert_ok(&listed, "secrets list");
    assert!(text(&listed).contains("TOKEN"), "{}", text(&listed));
    assert!(
        !text(&listed).contains("s3cret-value"),
        "secret value leaked"
    );
    assert_ok(
        &admin(
            port,
            &["secrets", "delete", "cli-app", "TOKEN", "--yes"],
            None,
        ),
        "secrets delete",
    );
    let listed = admin(port, &["secrets", "list", "cli-app"], None);
    assert!(!text(&listed).contains("TOKEN"), "{}", text(&listed));

    // Keys: create, list, revoke.
    let created = admin(
        port,
        &[
            "keys",
            "create",
            "ops",
            "--permissions",
            "workers:read",
            "--json",
        ],
        None,
    );
    assert_ok(&created, "keys create");
    let created_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&created.stdout)).unwrap();
    let id = created_json["key"]["id"].as_u64().unwrap();
    assert!(!created_json["rawKey"].as_str().unwrap().is_empty());
    let listed = admin(port, &["keys", "list"], None);
    assert_ok(&listed, "keys list");
    assert!(text(&listed).contains("ops"), "{}", text(&listed));
    let rotated = admin(
        port,
        &[
            "keys",
            "rotate",
            &id.to_string(),
            "--grace-seconds",
            "60",
            "--yes",
            "--json",
        ],
        None,
    );
    assert_ok(&rotated, "keys rotate");
    let rotated: serde_json::Value = serde_json::from_slice(&rotated.stdout).unwrap();
    assert_eq!(rotated["key"]["id"], id);
    assert_ne!(rotated["rawKey"], created_json["rawKey"]);
    assert_ok(
        &admin(port, &["keys", "revoke", &id.to_string(), "--yes"], None),
        "keys revoke",
    );

    // The time filters reach the API: 4102444800000 is 2100-01-01.
    let count = |option: &str, value: &str| {
        let listed = admin(port, &["events", option, value, "--json"], None);
        assert_ok(&listed, option);
        let body: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
        body["events"].as_array().unwrap().len()
    };
    assert!(count("--since-ms", "1") > 0);
    assert_eq!(count("--since-ms", "4102444800000"), 0);
    assert!(count("--until-ms", "4102444800000") > 0);
    assert_eq!(count("--until-ms", "1"), 0);

    // Delete the app.
    assert_ok(
        &admin(
            port,
            &["workers", "delete", "cli-app", "--all-versions", "--yes"],
            None,
        ),
        "delete",
    );
    let listed = admin(port, &["workers", "list"], None);
    assert_ok(&listed, "list after delete");
    assert!(!text(&listed).contains("cli-app"), "{}", text(&listed));

    // The server log never carried the credential.
    let log = std::fs::read_to_string(root.join("edger.log")).unwrap();
    assert!(!log.contains(ROOT), "server log contains the credential");
}

#[test]
fn admin_ignores_http_proxy_and_server_still_answers() {
    let volume = tempfile::tempdir().unwrap();
    let root = volume.path();
    let server = start_server(root);
    let port = &server.1;

    let hits = Arc::new(AtomicUsize::new(0));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let hits2 = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stream.is_ok() {
                hits2.fetch_add(1, Ordering::SeqCst);
            }
        }
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    let output = command
        .arg("admin")
        .args(["workers", "list"])
        .clean_env()
        .env("PORT", port.number().to_string())
        .env("EDGER_BIND", "127.0.0.1")
        .env("ROOT_API_KEY", ROOT)
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HTTP_PROXY", format!("http://{proxy_addr}"))
        .env("HTTPS_PROXY", format!("http://{proxy_addr}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_ok(&output, "list with proxy set");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "proxy received a connection"
    );

    // Without `admin`, the same binary still serves the health route.
    let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{}", port.number())).unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut stream, &mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

#[test]
fn state_export_is_a_valid_zip_and_dev_full_fails() {
    let volume = tempfile::tempdir().unwrap();
    let root = volume.path();
    let server = start_server(root);
    let port = &server.1;
    let first = root.join("v1.zip");
    std::fs::write(&first, app_zip("1.0.0")).unwrap();
    assert_ok(
        &admin(port, &["workers", "install", first.to_str().unwrap()], None),
        "install",
    );
    let output = root.join("state.zip");
    assert_ok(
        &admin(
            port,
            &["state", "export", "--output", output.to_str().unwrap()],
            None,
        ),
        "state export",
    );
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(std::fs::read(&output).unwrap())).unwrap();
    let names: Vec<String> = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .unwrap()
                .name()
                .unwrap()
                .into_owned()
        })
        .collect();
    assert!(
        names.iter().any(|name| name.contains("cli-app")),
        "exported zip has no cli-app: {names:?}"
    );

    // A full disk on standard output is exit 1, not silent success.
    let dev_full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_edger"))
        .arg("admin")
        .args(["state", "export"])
        .clean_env()
        .env("PORT", port.number().to_string())
        .env("EDGER_BIND", "127.0.0.1")
        .env("ROOT_API_KEY", ROOT)
        .env("PATH", std::env::var("PATH").unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::from(dev_full))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success(), "export to /dev/full exited 0");
    assert!(!String::from_utf8_lossy(&output.stderr).is_empty());
}

#[test]
fn unreadable_root_key_file_is_an_error_before_any_request() {
    let volume = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_edger"))
        .arg("admin")
        .args(["workers", "list"])
        .clean_env()
        .env("PORT", "1")
        .env("EDGER_BIND", "127.0.0.1")
        .env("EDGER_ROOT_KEY_FILE", volume.path().join("no-such-key"))
        .env("PATH", std::env::var("PATH").unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("EDGER_ROOT_KEY_FILE"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
