//! A child process that starts without the environment of whoever runs the
//! tests: a variable of the developer's shell never changes a result.
//!
//! Included with `#[path]` by each test that starts a program so. Its own tests
//! live in `clean_env.rs`.

/// What the measurement of `tools/coverage` needs in every measured process:
/// where the counters go, and where the uses of the Admin API go. Both are absent
/// in any other run. EdgeR clears the environment of the apps, so they stop there.
pub const MEASUREMENT: [&str; 2] = ["LLVM_PROFILE_FILE", "COVERAGE_DIR"];

pub trait CleanEnv {
    /// In the place of `env_clear`: nothing is left but [`MEASUREMENT`].
    fn clean_env(&mut self) -> &mut Self;
}

fn measurement() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    MEASUREMENT
        .into_iter()
        .filter_map(|name| Some((name, std::env::var_os(name)?)))
}

impl CleanEnv for std::process::Command {
    fn clean_env(&mut self) -> &mut Self {
        self.env_clear().envs(measurement())
    }
}

impl CleanEnv for tokio::process::Command {
    fn clean_env(&mut self) -> &mut Self {
        self.env_clear().envs(measurement())
    }
}
