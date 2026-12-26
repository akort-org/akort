//! Whether akortd may still be started for this process: not after the tray's Quit, nor in place of another akortd.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_proto::desktop_state;

/// Compares the Quit marker in the state dir with the start of this process; a later launch never sees it.
#[derive(Debug, Clone)]
pub struct QuitFence {
    state_dir: PathBuf,
    started_ms: u64,
    /// Shared by every clone, so what the presence learns binds the supervisor.
    learned: Arc<Learned>,
}

#[derive(Debug, Default)]
struct Learned {
    quit: AtomicBool,
    foreign: AtomicBool,
}

impl QuitFence {
    /// `original_start_ms` is the start of the process this one replaced after an update.
    pub fn new(state_dir: &Path, started: SystemTime, original_start_ms: Option<u64>) -> Self {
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
            started_ms: original_start_ms.map_or(started_ms, |original| original.min(started_ms)),
            learned: Arc::default(),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn started_ms(&self) -> u64 {
        self.started_ms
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

    /// Whether the akortd behind this window serves another state directory than ours.
    pub fn foreign_daemon(&self) -> bool {
        self.learned.foreign.load(Ordering::Acquire)
    }

    /// Compares the state directory akortd reports with ours; an empty one was not reported.
    pub fn check_state_dir(&self, reported: &str) {
        let foreign = !reported.is_empty() && !self.is_own_state_dir(reported);
        let was_foreign = self.learned.foreign.swap(foreign, Ordering::AcqRel);
        if foreign && !was_foreign {
            tracing::warn!(
                code = "desktop_state_dir_mismatch",
                own = %self.state_dir.display(),
                akortd = reported,
                "this window is attached to the akortd of another state directory; its background setting stays locked"
            );
        }
    }

    fn is_own_state_dir(&self, reported: &str) -> bool {
        match std::fs::canonicalize(&self.state_dir) {
            Ok(own) => {
                own.to_string_lossy() == reported
                    || std::fs::canonicalize(reported).is_ok_and(|other| other == own)
            }
            Err(error) => {
                tracing::warn!(
                    code = "desktop_state_dir_unresolved",
                    own = %self.state_dir.display(),
                    %error,
                    "cannot resolve the own state directory, so it is not the one of this akortd"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::handoff::tests::TempDir;

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    fn mark(dir: &TempDir, text: &str) {
        std::fs::write(dir.path().join(desktop_state::QUIT_FILE), text).unwrap();
    }

    #[test]
    fn a_quit_ends_only_the_processes_it_found_running() {
        let dir = TempDir::new("quit-fence");
        let quit = |ms| QuitFence::new(dir.path(), at(ms), None).quit_requested();
        assert!(!quit(1000), "no marker");
        mark(&dir, "2000");
        assert!(quit(1000));
        assert!(!quit(3000), "launched after the Quit");
        mark(&dir, "soon");
        assert!(!quit(1000));
        mark(&dir, "2000");
        let before_epoch = QuitFence::new(dir.path(), UNIX_EPOCH - Duration::from_secs(1), None);
        assert!(
            !before_epoch.quit_requested(),
            "an old marker never blocks a start"
        );
    }

    #[test]
    fn a_successor_never_starts_later_than_the_process_it_replaced() {
        let dir = TempDir::new("quit-successor");
        mark(&dir, "2000");
        let successor = |original| QuitFence::new(dir.path(), at(3000), Some(original));
        assert!(successor(1000).quit_requested());
        assert!(!successor(2500).quit_requested());
        assert_eq!(successor(9000).started_ms(), 3000, "never in the future");
    }

    #[test]
    fn a_quit_heard_from_akortd_binds_every_clone_without_a_marker() {
        let dir = TempDir::new("quit-latch");
        let fence = QuitFence::new(dir.path(), at(1000), None);
        let supervisor = fence.clone();
        assert!(!supervisor.quit_requested());
        fence.latch_quit();
        assert!(supervisor.quit_requested());
    }

    #[test]
    fn only_another_reported_state_dir_is_foreign() {
        let (dir, other) = (TempDir::new("own-state"), TempDir::new("other-state"));
        let name = |dir: &TempDir| {
            std::fs::canonicalize(dir.path())
                .unwrap()
                .display()
                .to_string()
        };
        let fence = QuitFence::new(dir.path(), at(1000), None);
        let supervisor = fence.clone();
        for (reported, foreign) in [
            (String::new(), false),
            (name(&dir), false),
            (dir.path().join(".").display().to_string(), false),
            (name(&other), true),
            (name(&dir), false),
            ("/nowhere/akort".to_owned(), true),
        ] {
            fence.check_state_dir(&reported);
            assert_eq!(supervisor.foreign_daemon(), foreign, "{reported:?}");
        }
        let missing = QuitFence::new(&dir.path().join("missing"), at(1000), None);
        missing.check_state_dir(&name(&other));
        assert!(missing.foreign_daemon());
    }
}
