//! What a started `akortd` is told.

use std::ffi::OsString;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonArgs {
    base: Vec<OsString>,
    tray: Vec<OsString>,
    local_trust: bool,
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
            local_trust: false,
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

    /// Adds `--allow-uncontained-local-workers` on non-Linux hosts; ignored with a warning on Linux.
    pub fn with_local_trust(self, enabled: bool) -> Self {
        self.with_local_trust_for(enabled, cfg!(target_os = "linux"))
    }

    fn with_local_trust_for(mut self, enabled: bool, is_linux: bool) -> Self {
        if enabled && is_linux {
            tracing::warn!(
                code = "local_trust_ignored_on_linux",
                "ignoring local-trust opt-in on Linux; workers remain contained"
            );
            self.local_trust = false;
        } else {
            self.local_trust = enabled;
        }
        self
    }

    pub fn current(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = self.base.iter().chain(&self.tray).cloned().collect();
        if self.local_trust {
            args.push(OsString::from("--allow-uncontained-local-workers"));
        }
        args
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
    fn local_trust_adds_flag_off_linux_and_is_ignored_on_linux() {
        let plain = DaemonArgs::plain(Path::new("/s"), false);
        assert_eq!(
            plain.clone().with_local_trust_for(true, false).current(),
            os(&["--state-dir", "/s", "--allow-uncontained-local-workers"])
        );
        assert_eq!(
            plain.clone().with_local_trust_for(false, false).current(),
            os(&["--state-dir", "/s"])
        );
        assert_eq!(
            plain.clone().with_local_trust_for(true, true).current(),
            os(&["--state-dir", "/s"])
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            plain.with_local_trust(true).current(),
            os(&["--state-dir", "/s"])
        );
    }
}
