//! EDG-96: manifest `logPath` (request path in dispatch telemetry).

use edger_core::{parse_worker_config, LogPathMode, WorkerManifest};

/// Canonical serde-saphyr options for parsing worker manifests (EDG-22),
/// mirroring the orchestrator's production parse.
fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
        with_snippet: false,
    }
}

fn parse(extra: &str) -> Result<WorkerManifest, String> {
    serde_saphyr::from_str_with_options(&format!("name: example\n{extra}"), yaml_options())
        .map_err(|err| err.to_string())
}

fn mode(extra: &str) -> LogPathMode {
    parse_worker_config(&parse(extra).expect("valid manifest")).log_path
}

#[test]
fn missing_log_path_is_full() {
    assert_eq!(mode(""), LogPathMode::Full);
}

#[test]
fn log_path_accepts_full_and_redacted() {
    assert_eq!(mode("logPath: full\n"), LogPathMode::Full);
    assert_eq!(mode("logPath: redacted\n"), LogPathMode::Redacted);
}

#[test]
fn log_path_accepts_the_snake_case_alias() {
    assert_eq!(mode("log_path: redacted\n"), LogPathMode::Redacted);
}

#[test]
fn any_other_value_is_refused() {
    for value in [
        "Redacted",
        "REDACTED",
        "none",
        "off",
        "true",
        "\"\"",
        "[redacted]",
    ] {
        let result = parse(&format!("logPath: {value}\n"));
        assert!(result.is_err(), "{value} was accepted: {result:?}");
    }
}
