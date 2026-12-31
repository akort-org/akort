//! Ends akortd with one exit code when the storage writer panics, whatever the unwinding then does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use akort_daemon_kernel::storage::{WriterFailure, WriterFailureHook, in_writer_context};

use super::listeners::SocketList;

pub(super) const WRITER_FAILED_EXIT: i32 = 70;

/// How long the rollback callbacks and the failure hook may take after the panic.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Makes every panic of the storage writer fatal within [`EXIT_GRACE`]; call it before the store opens.
///
/// # Panics
/// If the watchdog thread cannot start: a stuck writer could then never be ended.
pub(super) fn arm() {
    let woken = Arc::new(AtomicBool::new(false));
    let watched = Arc::clone(&woken);
    let watchdog = std::thread::Builder::new()
        .name("akortd-writer-exit".into())
        .spawn(move || watch(&watched))
        .expect("start the writer exit watchdog")
        .thread()
        .clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if in_writer_context() {
            // A second panic while unwinding would make Rust abort with a signal.
            if woken.swap(true, Ordering::AcqRel) {
                exit_now(WRITER_FAILED_EXIT);
            }
            // Before printing, which can wait for a stuck holder of stderr.
            watchdog.unpark();
        }
        previous(panic);
    }));
}

/// Takes no lock and touches no file, so nothing a stuck thread holds can delay it.
fn watch(woken: &AtomicBool) {
    while !woken.load(Ordering::Acquire) {
        std::thread::park();
    }
    std::thread::sleep(EXIT_GRACE);
    exit_now(WRITER_FAILED_EXIT)
}

/// Runs on the writer thread, so it must never shut down the store or the daemon: both join that thread.
pub(super) fn failure_hook(sockets: Arc<SocketList>) -> WriterFailureHook {
    Arc::new(move |_: &WriterFailure| end_process(&sockets))
}

fn end_process(sockets: &SocketList) {
    sockets.remove_files_before_exit();
    exit_now(WRITER_FAILED_EXIT)
}

/// Ends the process without exit handlers or destructors, which could hang or change the code.
#[allow(unsafe_code)]
pub(super) fn exit_now(code: i32) -> ! {
    #[cfg(unix)]
    {
        // SAFETY: `_exit` takes a plain integer, may be called from any thread and never returns.
        unsafe { nix::libc::_exit(code) }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: `GetCurrentProcess` returns a pseudo handle that is always valid and never closed.
        unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
        // Termination is asynchronous.
        loop {
            std::thread::park();
        }
    }
    // No exit without handlers is known here; the code still holds.
    #[cfg(not(any(unix, windows)))]
    {
        std::process::exit(code)
    }
}

#[cfg(test)]
#[path = "tests/writer_exit.rs"]
mod tests;
