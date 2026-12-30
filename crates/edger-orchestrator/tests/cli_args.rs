//! `edger` with an argument that is not a server never becomes one (EDG-206).

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/clean_env.rs"]
mod clean_env;

use clean_env::CleanEnv;

/// Runs the real binary as a container does, with everything that a server
/// would write below `volume`.
fn edger(volume: &Path, args: &[&str]) -> Output {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_edger"))
        .args(args)
        .clean_env()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("PORT", "0")
        .env("EDGER_BIND", "127.0.0.1")
        .env("ROOT_API_KEY", "cli-args-root")
        .env("EDGER_API_KEYS_DB", volume.join("api-keys.db"))
        .env("RUNTIME_WORKER_DIRS", volume)
        .env("EDGER_CORE_WORKER_DIR", volume.join("no-core"))
        .current_dir(volume)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("edger {args:?} did not end: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn is_empty(volume: &Path) -> bool {
    std::fs::read_dir(volume).unwrap().next().is_none()
}

#[test]
fn the_version_and_the_help_are_written_and_nothing_starts() {
    let volume = tempfile::tempdir().unwrap();
    let version = format!("edger {}\n", env!("CARGO_PKG_VERSION"));
    for (arg, starts_with) in [
        ("--version", version.as_str()),
        ("-V", version.as_str()),
        ("--help", "Usage: edger "),
        ("-h", "Usage: edger "),
    ] {
        let output = edger(volume.path(), &[arg]);
        assert_eq!(output.status.code(), Some(0), "{arg}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.starts_with(starts_with), "{arg}: {text}");
        assert!(output.stderr.is_empty(), "{arg}");
        assert!(is_empty(volume.path()), "{arg} wrote to the volume");
    }
}

#[test]
fn an_unknown_argument_ends_with_two_and_nothing_starts() {
    let volume = tempfile::tempdir().unwrap();
    for args in [
        &["amdin", "workers", "list"][..],
        &["serve"],
        &["--versoin"],
        &["--instance", "1", "leader"],
    ] {
        let output = edger(volume.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.contains(args[0]), "{args:?}: {text}");
        assert!(text.contains("was not started"), "{args:?}: {text}");
        assert!(is_empty(volume.path()), "{args:?} wrote to the volume");
    }
}
