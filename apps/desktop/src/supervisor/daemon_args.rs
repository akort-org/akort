//! What a started `akortd` is told, with the tray flags an older one refuses.

use std::ffi::OsString;
use std::path::Path;

/// `akortd` exits with this code when it does not know an argument.
const EXIT_USAGE: i32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonArgs {
    base: Vec<OsString>,
    /// Empty once an akortd refused them.
    tray: Vec<OsString>,
}

impl DaemonArgs {
    /// Never `--listen`: the desktop only ever reaches its daemon over local IPC.
    pub fn plain(state_dir: &Path, seed_atlas: bool) -> Self {
        let mut base = vec![
            OsString::from("--state-dir"),
            state_dir.as_os_str().to_owned(),
        ];
        if seed_atlas {
            base.push(OsString::from("--seed-atlas"));
        }
        Self {
            base,
            tray: Vec::new(),
        }
    }

    /// Asks for a tray icon that can start `desktop` again, and lets the last window end this akortd.
    pub fn with_tray(mut self, desktop: Option<&Path>) -> Self {
        self.tray = vec![
            OsString::from("--tray"),
            OsString::from("--desktop-managed"),
        ];
        match desktop.filter(|path| path.is_absolute()) {
            Some(path) => self
                .tray
                .extend([OsString::from("--desktop-bin"), path.as_os_str().to_owned()]),
            None => tracing::warn!(
                code = "desktop_path_unknown",
                path = ?desktop,
                "no absolute path of this desktop; the tray looks for akort-desktop next to akortd"
            ),
        }
        self
    }

    pub fn current(&self) -> Vec<OsString> {
        self.base.iter().chain(&self.tray).cloned().collect()
    }

    /// Drops the tray flags for later starts when `code` says this akortd refused its arguments.
    pub fn child_failed(&mut self, program: &Path, code: Option<i32>) {
        if code == Some(EXIT_USAGE) && !self.tray.is_empty() {
            tracing::warn!(
                code = "akortd_without_tray",
                program = %program.display(),
                "akortd refused its arguments; starting it without a tray icon"
            );
            self.tray.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn desktop() -> &'static Path {
        Path::new(if cfg!(windows) {
            r"C:\akort\akort-desktop.exe"
        } else {
            "/opt/akort/akort-desktop"
        })
    }

    #[test]
    fn only_a_graphical_launch_asks_for_a_tray() {
        let plain = DaemonArgs::plain(Path::new("/s"), false);
        assert_eq!(plain.current(), os(&["--state-dir", "/s"]));
        let seeded = DaemonArgs::plain(Path::new("/s"), true);
        assert_eq!(seeded.current(), os(&["--state-dir", "/s", "--seed-atlas"]));

        let flags = ["--state-dir", "/s", "--tray", "--desktop-managed"];
        let mut with_path = os(&flags);
        with_path.extend([OsString::from("--desktop-bin"), desktop().into()]);
        assert_eq!(
            plain.clone().with_tray(Some(desktop())).current(),
            with_path
        );
        for unusable in [None, Some(Path::new("akort-desktop"))] {
            assert_eq!(plain.clone().with_tray(unusable).current(), os(&flags));
        }
    }

    #[test]
    fn only_a_usage_exit_drops_the_tray_flags() {
        let plain = DaemonArgs::plain(Path::new("/s"), true);
        let tray = plain.clone().with_tray(Some(desktop()));
        let program = Path::new("akortd");
        let mut args = tray.clone();
        for code in [None, Some(1), Some(101)] {
            args.child_failed(program, code);
            assert_eq!(args, tray, "{code:?}");
        }
        args.child_failed(program, Some(2));
        assert_eq!(args, plain);
        args.child_failed(program, Some(2));
        assert_eq!(args, plain);
    }
}
