//! EDG-68: an app reaches the addresses of its `allowNet`, else the ones of the
//! operator, else none, and the log names the apps that said nothing. The real
//! binary with its default log filter; it needs `deno` (`EDGER_DENO_BIN` or PATH).
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use edger_port::Port;

const ROOT_KEY: &str = "closed-network-root";
const PATIENCE: Duration = Duration::from_secs(60);

struct Edger {
    child: Child,
    port: Port,
    volume: tempfile::TempDir,
    /// What the apps try to reach. The kernel accepts the connections.
    _target: TcpListener,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Answers `reached`, or the name of the error of the connection.
fn write_app(apps: &Path, name: &str, target: u16, allow_net: &str) {
    let dir = apps.join(name);
    fs::create_dir_all(&dir).unwrap();
    let manifest =
        format!("name: {name}\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\n{allow_net}");
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    let source = format!(
        "Deno.serve(async () => {{\n  try {{\n    (await Deno.connect({{ hostname: '127.0.0.1', port: {target} }})).close();\n    return new Response('reached');\n  }} catch (error) {{\n    return new Response(error.name);\n  }}\n}});\n"
    );
    fs::write(dir.join("index.ts"), source).unwrap();
}

impl Edger {
    /// With the apps `quiet`, which declares nothing, `closed`, `listed`, which
    /// declares the target, and `elsewhere`, which declares another address.
    fn start(operator: Option<(&str, &str)>) -> Self {
        let volume = tempfile::tempdir().unwrap();
        let at = |name: &str| volume.path().join(name);
        for dir in ["home", "core", "overlay"] {
            fs::create_dir(at(dir)).unwrap();
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = listener.local_addr().unwrap().port();
        for (name, allow_net) in [
            ("quiet", String::new()),
            ("closed", "allowNet: []\n".into()),
            ("listed", format!("allowNet: [\"127.0.0.1:{target}\"]\n")),
            ("elsewhere", "allowNet: [\"api.example.com\"]\n".into()),
        ] {
            write_app(&at("apps"), name, target, &allow_net);
        }
        let deno = std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into());
        let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
        command
            .clean_env()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", at("home"))
            .env("ROOT_API_KEY", ROOT_KEY)
            .env("EDGER_BIND", "127.0.0.1")
            .env("RUNTIME_WORKER_DIRS", at("apps"))
            .env("EDGER_CORE_WORKER_DIR", at("core"))
            .env("EDGER_CORE_WORKER_OVERLAY_DIR", at("overlay"))
            .env("EDGER_API_KEYS_DB", at("keys.db"))
            .env("EDGER_DENO_BIN", deno)
            .envs(operator);
        let mut port = Port::free();
        let child = edger_port::launch(&mut command, &mut port, &at("edger.log"), PATIENCE);
        Self {
            child,
            port,
            volume,
            _target: listener,
        }
    }

    fn call(&self, method: &str, path: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port.number())).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nhost: localhost\r\nx-api-key: {ROOT_KEY}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
        answer
    }

    /// Which apps reach the target, on a first process and on a second one.
    fn reaching(&self) -> Vec<&'static str> {
        let visit = || {
            let mut reaching = Vec::new();
            for app in ["quiet", "closed", "listed", "elsewhere"] {
                let answer = self.call("GET", &format!("/{app}/"));
                if answer.contains("reached") {
                    reaching.push(app);
                } else {
                    assert!(answer.contains("NotCapable"), "{app}: {answer}");
                }
                self.call(
                    "POST",
                    &format!("/api/admin/workers/{app}/recycle?version=1.0.0"),
                );
            }
            reaching
        };
        let first = visit();
        assert_eq!(first, visit());
        first
    }

    /// Ends the server, and gives the lines about the default.
    fn notices(mut self) -> Vec<String> {
        // The log is written by the time the server ends by itself.
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        assert!(self.child.wait().unwrap().success());
        let log = fs::read_to_string(self.volume.path().join("edger.log")).unwrap();
        log.lines()
            .filter(|line| line.contains("closed network"))
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn an_app_that_declares_nothing_reaches_no_address_and_is_named_once() {
    // A blank variable says nothing. The notice is there also when the operator
    // turned off the capture of the console of the apps.
    for operator in [
        None,
        Some(("EDGER_DENO_ALLOW_NET", "")),
        Some(("EDGER_CONSOLE_LOGS_ENABLED", "false")),
    ] {
        let edger = Edger::start(operator);
        assert_eq!(edger.reaching(), ["listed"], "{operator:?}");
        let notices = edger.notices();
        assert_eq!(notices.len(), 1, "{operator:?}: {notices:?}");
        for part in ["INFO", "quiet", "1.0.0", "allowNet"] {
            assert!(notices[0].contains(part), "{part}: {notices:?}");
        }
    }
}

#[test]
fn the_operator_answers_only_for_the_apps_that_declare_nothing() {
    for (value, reaching) in [
        ("true", &["quiet", "listed"][..]),
        ("127.0.0.1", &["quiet", "listed"]),
        ("api.example.com", &["listed"]),
        ("false", &["listed"]),
    ] {
        let edger = Edger::start(Some(("EDGER_DENO_ALLOW_NET", value)));
        assert_eq!(edger.reaching(), reaching, "{value}");
        assert_eq!(edger.notices(), Vec::<String>::new(), "{value}");
    }
}

/// The emergency engine has no notice, and the same rule.
#[test]
fn the_bridge_follows_the_same_rule() {
    let edger = Edger::start(Some(("EDGER_JS_RUNTIME", "bridge")));
    assert_eq!(edger.reaching(), ["listed"]);
}
