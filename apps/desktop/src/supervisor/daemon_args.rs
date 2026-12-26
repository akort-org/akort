//! What a started `akortd` is told, with the tray flags an older one refuses.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// `akortd` exits with this code for an unknown argument, but also for settings it cannot use.
const EXIT_USAGE: i32 = 2;
const MANAGED_FLAG: &str = "--desktop-managed";
/// Every akortd names it in its usage, so text without it is no usage.
const USAGE_MARK: &str = "--state-dir";
const USAGE_TIMEOUT: Duration = Duration::from_secs(5);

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
        self.tray = vec![OsString::from("--tray"), OsString::from(MANAGED_FLAG)];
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

    /// Whether a child that ended with `code` may have ended because of the tray flags.
    pub fn may_be_refused(&self, code: Option<i32>) -> bool {
        code == Some(EXIT_USAGE) && !self.tray.is_empty()
    }

    /// Drops the tray flags for later starts only when the `usage` of `program` shows it does not know them.
    pub fn refused(&mut self, program: &Path, usage: Result<String, String>) {
        let program = program.display();
        match usage {
            Ok(usage) if usage.contains(MANAGED_FLAG) => tracing::warn!(
                code = "akortd_refused_configuration",
                %program,
                "akortd knows the tray flags but refused its configuration"
            ),
            Ok(usage) if usage.contains(USAGE_MARK) => {
                tracing::warn!(
                    code = "akortd_without_tray",
                    %program,
                    "this akortd is too old for a tray icon; starting it without one"
                );
                self.tray.clear();
            }
            Ok(_) => tracing::warn!(
                code = "akortd_usage_unknown",
                %program,
                "akortd refused its arguments and printed no usage; keeping the tray flags"
            ),
            Err(error) => tracing::warn!(
                code = "akortd_usage_unknown",
                %program,
                %error,
                "akortd refused its arguments and its usage cannot be read; keeping the tray flags"
            ),
        }
    }
}

/// Everything `program --help` prints; akortd ends it with a failure code and writes to stderr.
pub async fn read_usage(program: &Path) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    super::detach(&mut command);
    let mut command = tokio::process::Command::from(command);
    let output = tokio::time::timeout(USAGE_TIMEOUT, command.kill_on_drop(true).output())
        .await
        .map_err(|_| format!("no answer within {USAGE_TIMEOUT:?}"))?
        .map_err(|error| error.to_string())?;
    let (out, err) = (&output.stdout, &output.stderr);
    Ok(String::from_utf8_lossy(out).into_owned() + &String::from_utf8_lossy(err))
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
    fn only_a_usage_without_the_flags_drops_them() {
        let plain = DaemonArgs::plain(Path::new("/s"), true);
        let tray = plain.clone().with_tray(Some(desktop()));
        for code in [None, Some(0), Some(1), Some(101)] {
            assert!(!tray.may_be_refused(code), "{code:?}");
        }
        assert!(tray.may_be_refused(Some(2)));
        assert!(!plain.may_be_refused(Some(2)));

        let program = Path::new("akortd");
        let mut args = tray.clone();
        for keeps in [
            Ok("usage: akortd --state-dir <dir> [--tray [--desktop-managed]]".to_owned()),
            Ok(String::new()),
            Ok("Segmentation fault".to_owned()),
            Err("no answer".to_owned()),
        ] {
            args.refused(program, keeps.clone());
            assert_eq!(args, tray, "{keeps:?}");
        }
        args.refused(program, Ok("usage: akortd --state-dir <dir>".to_owned()));
        assert_eq!(args, plain);
    }

    #[cfg(unix)]
    #[test]
    fn the_usage_is_read_from_both_outputs_and_never_waited_for_long() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::handoff::tests::TempDir::new("usage");
        let ask = |name: &str, body: &str| {
            let program = dir.path().join(name);
            std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(read_usage(&program))
        };
        let usage = ask("usage", "echo \"out $1\"; echo err >&2; exit 2");
        assert_eq!(usage.as_deref(), Ok("out --help\nerr\n"));
        let began = std::time::Instant::now();
        assert!(ask("hangs", "exec sleep 60").is_err());
        assert!(began.elapsed() < USAGE_TIMEOUT * 3);
    }
}
