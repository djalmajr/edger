//! EDG-167: the coverage of a process that a test starts is counted, and what
//! the measurement needs for that stops at EdgeR: no app ever sees it.
//! One test needs `deno` (`EDGER_DENO_BIN` or PATH).
#![cfg(target_os = "linux")]

#[path = "support/clean_env.rs"]
mod clean_env;
#[path = "support/edger_port.rs"]
mod edger_port;

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use clean_env::CleanEnv;
use edger_port::Port;

/// Answers with the names of its environment.
const APP: &str = "Deno.serve(() => Response.json(Object.keys(Deno.env.toObject())));\n";

struct Edger(Child, Port);

impl Drop for Edger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// EdgeR as the other tests start it, and with the two variables of a
/// measurement even when this run is not one.
fn edger(volume: &Path) -> Edger {
    let path = |name: &str| volume.join(name);
    for dir in ["home", "core", "counters"] {
        fs::create_dir_all(path(dir)).unwrap();
    }
    fs::create_dir_all(path("apps/names")).unwrap();
    fs::write(
        path("apps/names/manifest.yaml"),
        "name: names\nversion: 1.0.0\nkind: fetch\nentrypoint: index.ts\nenv:\n  OF_THE_APP: yes\n",
    )
    .unwrap();
    fs::write(path("apps/names/index.ts"), APP).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_edger"));
    command
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", path("home"))
        .env("TMPDIR", volume)
        .env("NO_COLOR", "1")
        .env("ROOT_API_KEY", "clean-env-root")
        .env("EDGER_BIND", "127.0.0.1")
        .env("RUNTIME_WORKER_DIRS", path("apps"))
        .env("EDGER_CORE_WORKER_DIR", path("core"))
        .env("EDGER_CORE_WORKER_OVERLAY_DIR", path("overlay"))
        .env("EDGER_API_KEYS_DB", path("keys.db"))
        .env(
            "EDGER_DENO_BIN",
            std::env::var("EDGER_DENO_BIN").unwrap_or_else(|_| "deno".into()),
        );
    let counters = path("counters");
    for (name, value) in [
        ("LLVM_PROFILE_FILE", counters.join("%c%m.profraw")),
        ("COVERAGE_DIR", counters),
    ] {
        if std::env::var_os(name).is_none() {
            command.env(name, value);
        }
    }
    let mut port = Port::free();
    let limit = Duration::from_secs(60);
    let child = edger_port::launch(&mut command, &mut port, &path("edger.log"), limit);
    Edger(child, port)
}

/// The variables of a live process, as the kernel has them.
fn environment_of(pid: u32) -> Vec<String> {
    let whole = fs::read(format!("/proc/{pid}/environ")).unwrap();
    String::from_utf8_lossy(&whole)
        .split('\0')
        .filter_map(|entry| Some(entry.split_once('=')?.0.to_string()))
        .collect()
}

#[test]
fn an_app_never_sees_the_variables_of_a_measurement() {
    let volume = tempfile::tempdir().unwrap();
    let edger = edger(volume.path());

    // EdgeR has both, so what follows is not about variables that nobody gave.
    let of_edger = environment_of(edger.0.id());
    for name in clean_env::MEASUREMENT {
        assert!(of_edger.iter().any(|have| have == name), "{of_edger:?}");
    }

    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, edger.1.number())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream
        .write_all(b"GET /names/ HTTP/1.0\r\nhost: localhost\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.0 200"), "{answer}");
    assert!(answer.contains("\"OF_THE_APP\""), "{answer}");
    for name in clean_env::MEASUREMENT {
        assert!(!answer.contains(name), "{answer}");
    }
}

/// Runs the child below with `outside` in the environment it inherits, and
/// returns the names that its own child, cleaned, was given.
fn names_after_clean(outside: &[(&str, &str)]) -> Vec<String> {
    // A measured build without a file for its counters leaves one where it runs.
    let place = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "child_prints_a_clean_environment",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(place.path())
        .env_clear()
        .envs(outside.iter().copied())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines()
        .filter_map(|line| Some(line.strip_prefix("clean: ")?.to_string()))
        .collect()
}

#[test]
#[ignore = "child process of the tests of the helper"]
fn child_prints_a_clean_environment() {
    let mut command = Command::new("/usr/bin/env");
    let output = command.clean_env().output().unwrap();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        println!("clean: {line}");
    }
}

#[test]
fn a_clean_environment_has_only_what_the_measurement_needs() {
    let volume = tempfile::tempdir().unwrap();
    let counters = format!("{}/%c%m.profraw", volume.path().display());
    let dir = volume.path().display().to_string();
    let mut measured = names_after_clean(&[
        ("LLVM_PROFILE_FILE", counters.as_str()),
        ("COVERAGE_DIR", dir.as_str()),
        ("OF_THE_SHELL", "1"),
    ]);
    measured.sort();
    assert_eq!(
        measured,
        [
            format!("COVERAGE_DIR={dir}"),
            format!("LLVM_PROFILE_FILE={counters}"),
        ]
    );
}

#[test]
fn a_clean_environment_outside_a_measurement_is_empty() {
    assert_eq!(
        names_after_clean(&[("OF_THE_SHELL", "1")]),
        Vec::<String>::new()
    );
}
