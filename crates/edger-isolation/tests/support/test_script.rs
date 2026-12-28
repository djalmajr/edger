//! A script that a test writes and then runs. Shared by the unit tests and, by
//! path, by the ones in this directory.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `text` to `path`, ready to run.
///
/// Another process writes it. A test that has the file open for writing may leave
/// it open in a process that another test starts at that moment, and until that
/// process runs its own program nobody can run the file (`ETXTBSY`, EDG-173).
pub fn write_script(path: &Path, text: &str) {
    let mut shell = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = shell.stdin.take().unwrap();
    input.write_all(text.as_bytes()).unwrap();
    drop(input);
    assert!(shell.wait().unwrap().success(), "{}", path.display());
}
