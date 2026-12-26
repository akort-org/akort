// SPDX-License-Identifier: AGPL-3.0-only

//! The state-dir files akortd and the desktop share: the background preference and the last tray Quit.

use std::io::ErrorKind;
use std::path::Path;

/// `on` or `off`: whether akortd keeps running after the last window closes. The desktop writes it, akortd reads it.
pub const BACKGROUND_FILE: &str = "desktop-background";
/// Decimal unix milliseconds of the last tray Quit. akortd writes it before it tells any desktop to quit.
pub const QUIT_FILE: &str = "desktop-quit";

const MAX_SHOWN_CHARS: usize = 32;

/// A state file that exists but cannot be used; the caller logs it beside the value it got instead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesktopStateProblem {
    #[error("{file} cannot be read: {reason}")]
    Unreadable { file: &'static str, reason: String },
    #[error("{file} holds an unknown value {value:?}")]
    Unknown { file: &'static str, value: String },
}

fn read(state_dir: &Path, file: &'static str) -> Result<Option<String>, DesktopStateProblem> {
    match std::fs::read_to_string(state_dir.join(file)) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DesktopStateProblem::Unreadable {
            file,
            reason: error.to_string(),
        }),
    }
}

fn unknown(file: &'static str, value: &str) -> DesktopStateProblem {
    DesktopStateProblem::Unknown {
        file,
        value: value.chars().take(MAX_SHOWN_CHARS).collect(),
    }
}

/// The text of [`BACKGROUND_FILE`] for a preference.
pub const fn background_text(keep_running: bool) -> &'static str {
    if keep_running { "on" } else { "off" }
}

/// Whether akortd outlives the last window; `true` for a missing file, and with a problem for an unusable one.
pub fn read_keep_running(state_dir: &Path) -> (bool, Option<DesktopStateProblem>) {
    match read(state_dir, BACKGROUND_FILE) {
        Ok(None) => (true, None),
        Ok(Some(text)) => match text.as_str() {
            "on" => (true, None),
            "off" => (false, None),
            other => (true, Some(unknown(BACKGROUND_FILE, other))),
        },
        Err(problem) => (true, Some(problem)),
    }
}

/// Whether the tray Quit came after this process started, or in the same millisecond; `false` for a missing file, and with a problem for an unusable one.
pub fn quit_after(
    state_dir: &Path,
    process_started_ms: u64,
) -> (bool, Option<DesktopStateProblem>) {
    match read(state_dir, QUIT_FILE) {
        Ok(None) => (false, None),
        Ok(Some(text)) => match text.parse::<u64>() {
            Ok(quit_ms) => (quit_ms >= process_started_ms, None),
            Err(_) => (false, Some(unknown(QUIT_FILE, &text))),
        },
        Err(problem) => (false, Some(problem)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("akort-desktop-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn write(&self, file: &str, contents: impl AsRef<[u8]>) {
            std::fs::write(self.0.join(file), contents).expect("write state file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keep_running_defaults_to_on_and_reports_only_unusable_files() {
        let dir = TempDir::new();
        assert_eq!(read_keep_running(&dir.0), (true, None), "missing");
        for (contents, expected) in [("on", true), ("off", false), ("off\n", false)] {
            dir.write(BACKGROUND_FILE, contents);
            assert_eq!(read_keep_running(&dir.0), (expected, None), "{contents:?}");
        }
        for keep_running in [true, false] {
            dir.write(BACKGROUND_FILE, background_text(keep_running));
            assert_eq!(read_keep_running(&dir.0), (keep_running, None));
        }
        for garbage in ["", "OFF", "maybe"] {
            dir.write(BACKGROUND_FILE, garbage);
            assert_eq!(
                read_keep_running(&dir.0),
                (true, Some(unknown(BACKGROUND_FILE, garbage))),
                "{garbage:?}"
            );
        }
        dir.write(BACKGROUND_FILE, [0xff, 0xfe]);
        assert!(matches!(
            read_keep_running(&dir.0),
            (true, Some(DesktopStateProblem::Unreadable { .. }))
        ));
    }

    #[test]
    fn only_a_quit_after_the_process_start_counts() {
        let dir = TempDir::new();
        assert_eq!(quit_after(&dir.0, 0), (false, None), "missing");
        dir.write(QUIT_FILE, "1000\n");
        assert_eq!(quit_after(&dir.0, 999), (true, None));
        assert_eq!(quit_after(&dir.0, 1000), (true, None));
        assert_eq!(quit_after(&dir.0, 1001), (false, None));
        for garbage in ["", "-5", "soon"] {
            dir.write(QUIT_FILE, garbage);
            assert_eq!(
                quit_after(&dir.0, 0),
                (false, Some(unknown(QUIT_FILE, garbage))),
                "{garbage:?}"
            );
        }
        std::fs::remove_file(dir.0.join(QUIT_FILE)).expect("remove marker");
        std::fs::create_dir(dir.0.join(QUIT_FILE)).expect("a directory in its place");
        assert!(matches!(
            quit_after(&dir.0, 0),
            (false, Some(DesktopStateProblem::Unreadable { .. }))
        ));
    }

    #[test]
    fn a_shown_value_is_bounded() {
        let DesktopStateProblem::Unknown { value, .. } = unknown(QUIT_FILE, &"é".repeat(5000))
        else {
            panic!("expected an unknown value");
        };
        assert_eq!(value.chars().count(), MAX_SHOWN_CHARS);
    }
}
