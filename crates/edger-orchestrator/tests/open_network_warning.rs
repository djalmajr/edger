//! EDG-68: the log says which apps reach any address only because nobody declared
//! `allowNet`. The real binary with its default log filter; it needs `deno`
//! (`EDGER_DENO_BIN` or PATH).
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use clean_env::CleanEnv;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use edger_port::Port;

const ROOT_KEY: &str = "open-network-root";
const PATIENCE: Duration = Duration::from_secs(60);

struct Edger {
    child: Child,
    port: Port,
    volume: tempfile::TempDir,
}

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_app(apps: &Path, name: &str, allow_net: &str) {
    let dir = apps.join(name);
    fs::create_dir_all(&dir).unwrap();
    let manifest =
        format!("name: {name}\nversion: \"1.0.0\"\nkind: fetch\nentrypoint: index.ts\n{allow_net}");
    fs::write(dir.join("manifest.yaml"), manifest).unwrap();
    fs::write(
        dir.join("index.ts"),
        "Deno.serve(() => new Response('up'));\n",
    )
    .unwrap();
}

impl Edger {
    /// With the apps `quiet`, which declares nothing, `closed` and `listed`.
    fn start(operator: Option<(&str, &str)>) -> Self {
        let volume = tempfile::tempdir().unwrap();
        let at = |name: &str| volume.path().join(name);
        for dir in ["home", "core", "overlay"] {
            fs::create_dir(at(dir)).unwrap();
        }
        write_app(&at("apps"), "quiet", "");
        write_app(&at("apps"), "closed", "allowNet: []\n");
        write_app(&at("apps"), "listed", "allowNet: [\"api.example.com\"]\n");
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

    /// Visits every app, on a first process and on a second one.
    fn visit_twice(&self) {
        for _ in 0..2 {
            for app in ["quiet", "closed", "listed"] {
                let answer = self.call("GET", &format!("/{app}/"));
                assert!(answer.contains("\r\nup"), "{app}: {answer}");
                self.call(
                    "POST",
                    &format!("/api/admin/workers/{app}/recycle?version=1.0.0"),
                );
            }
        }
    }

    /// Ends the server, and gives the lines of the warning.
    fn warnings(mut self) -> Vec<String> {
        // The log is written by the time the server ends by itself.
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        assert!(self.child.wait().unwrap().success());
        let log = fs::read_to_string(self.volume.path().join("edger.log")).unwrap();
        log.lines()
            .filter(|line| line.contains("open network"))
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn an_app_that_does_not_declare_its_network_is_named_once() {
    // Also when the operator turned off the capture of the console of the apps.
    for operator in [None, Some(("EDGER_CONSOLE_LOGS_ENABLED", "false"))] {
        let edger = Edger::start(operator);
        edger.visit_twice();
        let warnings = edger.warnings();
        assert_eq!(warnings.len(), 1, "{operator:?}: {warnings:?}");
        for part in ["WARN", "quiet", "1.0.0", "allowNet"] {
            assert!(warnings[0].contains(part), "{part}: {warnings:?}");
        }
    }
}

#[test]
fn an_operator_that_lists_the_hosts_gets_no_warning() {
    let edger = Edger::start(Some(("EDGER_DENO_ALLOW_NET", "api.example.com")));
    edger.visit_twice();
    assert_eq!(edger.warnings(), Vec::<String>::new());
}
