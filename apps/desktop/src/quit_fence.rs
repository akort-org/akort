//! Whether akortd may still be started for this process: not after the tray's Quit, nor in place of another akortd.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_client::BackendMode;
use akort_host_fs::desktop_state;

use crate::ownership::Owner;

/// Compares the Quit marker in the state dir with the start of this process; a later launch never sees it.
#[derive(Debug, Clone)]
pub struct QuitFence {
    state_dir: PathBuf,
    started_ms: u64,
    /// Shared by every clone, so what the presence learns binds the supervisor.
    learned: Arc<Learned>,
}

#[derive(Debug)]
struct Learned {
    quit: AtomicBool,
    owner: Owner,
}

impl QuitFence {
    pub fn new(state_dir: &Path, mode: &BackendMode, started: SystemTime) -> Self {
        let started_ms = started
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| u64::try_from(since.as_millis()).ok())
            .unwrap_or_else(|| {
                tracing::warn!(
                    code = "desktop_clock_unusable",
                    "the system clock is before 1970; a tray Quit may not stop this window"
                );
                u64::MAX
            });
        Self {
            state_dir: state_dir.to_path_buf(),
            started_ms,
            learned: Arc::new(Learned {
                quit: AtomicBool::new(false),
                owner: Owner::new(state_dir, mode),
            }),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// akortd said Quit itself; from now on it holds whatever the marker says.
    pub fn latch_quit(&self) {
        self.learned.quit.store(true, Ordering::Release);
    }

    pub fn quit_requested(&self) -> bool {
        if self.learned.quit.load(Ordering::Acquire) {
            return true;
        }
        let (quit, problem) = desktop_state::quit_after(&self.state_dir, self.started_ms);
        if let Some(problem) = problem {
            tracing::warn!(code = "desktop_quit_unreadable", %problem, "assuming nobody quit Akort");
        }
        if quit {
            self.latch_quit();
        }
        quit
    }

    /// Whose akortd answers at this window's endpoint.
    pub fn owner(&self) -> &Owner {
        &self.learned.owner
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_support::TempDir;

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    fn mark(dir: &TempDir, text: &str) {
        std::fs::write(dir.path().join(desktop_state::QUIT_FILE), text).unwrap();
    }

    #[test]
    fn a_quit_ends_only_the_processes_it_found_running() {
        let dir = TempDir::new("quit-fence");
        let quit = |ms| QuitFence::new(dir.path(), &BackendMode::Shadow, at(ms)).quit_requested();
        assert!(!quit(1000), "no marker");
        mark(&dir, "2000");
        assert!(quit(1000));
        assert!(!quit(3000), "launched after the Quit");
        mark(&dir, "soon");
        assert!(!quit(1000));
        mark(&dir, "2000");
        let before_epoch = QuitFence::new(
            dir.path(),
            &BackendMode::Shadow,
            UNIX_EPOCH - Duration::from_secs(1),
        );
        assert!(
            !before_epoch.quit_requested(),
            "an old marker never blocks a start"
        );
    }

    #[test]
    fn a_quit_heard_from_akortd_binds_every_clone_without_a_marker() {
        let dir = TempDir::new("quit-latch");
        let fence = QuitFence::new(dir.path(), &BackendMode::Shadow, at(1000));
        let supervisor = fence.clone();
        assert!(!supervisor.quit_requested());
        fence.latch_quit();
        assert!(supervisor.quit_requested());
    }
}
