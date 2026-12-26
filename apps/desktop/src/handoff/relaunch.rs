//! Replaces this process with the binary an update swapped in.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

/// Private, and only ever the first argument: when the first process of a chain of update relaunches started.
pub const ORIGINAL_START_ARG: &str = "--internal-original-start-ms";

/// `args` for the process that replaces this one, with our start time in place of the one we were given.
fn successor_args(args: impl Iterator<Item = OsString>, started_ms: u64) -> Vec<OsString> {
    let mut args = args.peekable();
    if args.next_if(|arg| arg == ORIGINAL_START_ARG).is_some() {
        args.next();
    }
    let start = [ORIGINAL_START_ARG.to_owned(), started_ms.to_string()];
    start.map(OsString::from).into_iter().chain(args).collect()
}

/// Starts the swapped binary with this process's arguments and start time, detached so it outlives us; `akortd` is untouched.
pub fn relaunch_desktop(install_path: &Path, started_ms: u64) -> std::io::Result<()> {
    let mut command = Command::new(install_path);
    command
        .args(successor_args(std::env::args_os().skip(1), started_ms))
        .stdin(Stdio::null());
    crate::supervisor::detach(&mut command);
    command.spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use akort_client::BackendMode;

    use super::*;
    use crate::handoff::tests::TempDir;
    use crate::quit_fence::QuitFence;

    #[test]
    fn a_quit_between_the_last_check_and_the_successors_start_still_counts() {
        let dir = TempDir::new("relaunch-gap");
        let state = dir.path().to_str().unwrap();
        let at = |ms| UNIX_EPOCH + Duration::from_millis(ms);
        let own = ["--state-dir", state, "--dev"].map(OsString::from);
        let old = QuitFence::new(dir.path(), &BackendMode::Shadow, at(1000), None);
        assert!(!old.quit_requested(), "the check before the relaunch");
        std::fs::write(dir.path().join("desktop-quit"), "1500").unwrap();

        let mut args = successor_args(own.iter().cloned(), old.started_ms());
        for started in [2000, 3000] {
            assert_eq!(args.len(), 5, "replaced, not stacked: {args:?}");
            let strings = args.iter().map(|arg| arg.to_str().unwrap().to_owned());
            let parsed = crate::cli::parse(strings).unwrap();
            assert!(parsed.dev && parsed.attends_daemon());
            let next = QuitFence::new(
                &parsed.state_dir,
                &parsed.backend,
                at(started),
                parsed.original_start_ms,
            );
            assert!(next.quit_requested());
            args = successor_args(args.into_iter(), next.started_ms());
        }

        let launched = crate::cli::parse(["--state-dir".into(), state.into()].into_iter()).unwrap();
        assert_eq!(launched.original_start_ms, None);
        let launched = QuitFence::new(
            dir.path(),
            &BackendMode::Shadow,
            at(2000),
            launched.original_start_ms,
        );
        assert!(!launched.quit_requested(), "a launch after the Quit stays");
    }
}
