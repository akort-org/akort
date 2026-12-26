//! Whether the tray's Quit was meant for this process.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_proto::desktop_state;

/// Compares the Quit marker in the state dir with the start of this process; a later launch never sees it.
#[derive(Debug, Clone)]
pub struct QuitFence {
    state_dir: PathBuf,
    started_ms: u64,
}

impl QuitFence {
    pub fn new(state_dir: &Path, started: SystemTime) -> Self {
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
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn quit_requested(&self) -> bool {
        let (quit, problem) = desktop_state::quit_after(&self.state_dir, self.started_ms);
        if let Some(problem) = problem {
            tracing::warn!(code = "desktop_quit_unreadable", %problem, "assuming nobody quit Akort");
        }
        quit
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::handoff::tests::TempDir;

    #[test]
    fn a_quit_ends_only_the_processes_it_found_running() {
        let dir = TempDir::new("quit-fence");
        let at = |ms| QuitFence::new(dir.path(), UNIX_EPOCH + Duration::from_millis(ms));
        assert!(!at(1000).quit_requested(), "no marker");
        std::fs::write(dir.path().join(desktop_state::QUIT_FILE), "2000").unwrap();
        assert!(at(1000).quit_requested());
        assert!(!at(3000).quit_requested(), "launched after the Quit");
        std::fs::write(dir.path().join(desktop_state::QUIT_FILE), "soon").unwrap();
        assert!(!at(1000).quit_requested());
        let before_epoch = QuitFence::new(dir.path(), UNIX_EPOCH - Duration::from_secs(1));
        std::fs::write(dir.path().join(desktop_state::QUIT_FILE), "2000").unwrap();
        assert!(
            !before_epoch.quit_requested(),
            "an old marker never blocks a start"
        );
    }
}
