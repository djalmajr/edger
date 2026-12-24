//! Which process the kernel kills first when the memory ends (EDG-111).

use std::path::Path;

/// What a child process adds to the `oom_score_adj` of EdgeR: for the kernel,
/// half of the machine's memory.
const OOM_SCORE_STEP: i32 = 500;
const OOM_SCORE_MAX: i32 = 1000;

/// Make the kernel choose this child, an app process or the bundler, before EdgeR
/// when the memory ends.
/// Raising the value needs no privilege. What it starts later inherits the value. A
/// failure does not stop it.
pub(crate) fn prefer_for_oom_kill(pid: u32) {
    #[cfg(target_os = "linux")]
    if let Err(err) = raise_oom_score(Path::new("/proc"), pid) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                error = %err,
                "edger: oom_score_adj of a child process could not be raised; when the memory ends the kernel may choose EdgeR first"
            );
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn raise_oom_score(proc: &Path, pid: u32) -> std::io::Result<()> {
    let own = std::fs::read_to_string(proc.join("self/oom_score_adj"))?;
    let own: i32 = own.trim().parse().map_err(std::io::Error::other)?;
    let score = (own + OOM_SCORE_STEP).min(OOM_SCORE_MAX);
    // No `create`: the file exists while the process does.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(proc.join(pid.to_string()).join("oom_score_adj"))?;
    std::io::Write::write_all(&mut file, score.to_string().as_bytes())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_score_that_cannot_be_written_is_only_reported() {
        let proc = tempfile::tempdir().unwrap();
        std::fs::create_dir(proc.path().join("self")).unwrap();
        std::fs::write(proc.path().join("self/oom_score_adj"), "900\n").unwrap();
        assert!(raise_oom_score(proc.path(), 7).is_err());
        prefer_for_oom_kill(u32::MAX);

        std::fs::create_dir(proc.path().join("7")).unwrap();
        std::fs::write(proc.path().join("7/oom_score_adj"), "").unwrap();
        raise_oom_score(proc.path(), 7).unwrap();
        let written = std::fs::read_to_string(proc.path().join("7/oom_score_adj")).unwrap();
        assert_eq!(written, "1000", "never above what the kernel accepts");
    }
}
