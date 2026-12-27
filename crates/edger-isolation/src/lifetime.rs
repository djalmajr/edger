//! Processes that end with EdgeR, even when EdgeR is killed (EDG-164).

use std::sync::atomic::{AtomicBool, Ordering};

static END_WITH_EDGER: AtomicBool = AtomicBool::new(false);

/// From here on the kernel kills each new Deno process with EdgeR. For an
/// `edger` whose place another one takes on the same machine: a process in a loop
/// would never see that its EdgeR is gone.
pub fn end_processes_with_edger() {
    END_WITH_EDGER.store(true, Ordering::Relaxed);
}

pub(crate) fn processes_end_with_edger() -> bool {
    END_WITH_EDGER.load(Ordering::Relaxed)
}

/// The same for a command that THIS thread starts and waits for until its end:
/// the kernel acts on the end of the thread that started the process.
pub(crate) fn end_with_this_thread(command: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    if processes_end_with_edger() {
        use std::os::unix::process::CommandExt;
        let edger = std::process::id();
        // SAFETY: between `fork` and `exec` it only makes two system calls that
        // are async-signal-safe, and allocates nothing.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // EdgeR ended before the call above: no signal would come.
                if libc::getppid() as u32 != edger {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}
