//! Starting the desktop from the tray icon.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::children::{Children, HANDOVER_ENV};

/// How long a started desktop may take to attach before another click starts one more.
pub(super) const LAUNCH_GRACE: Duration = Duration::from_secs(15);

const DESKTOP_BINARY: &str = if cfg!(windows) {
    "akort-desktop.exe"
} else {
    "akort-desktop"
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchError {
    NotFound,
    NotStarted,
}

/// The desktop named by `--desktop-bin`, else the one beside akortd.
fn resolve(desktop_bin: Option<&Path>, install_path: &Path) -> Option<PathBuf> {
    if let Some(given) = desktop_bin {
        if given.is_file() {
            return Some(given.to_path_buf());
        }
        tracing::warn!(
            code = "desktop_bin_missing",
            path = %given.display(),
            "--desktop-bin is not a file; looking for {DESKTOP_BINARY} beside akortd"
        );
    }
    let sibling = install_path.with_file_name(DESKTOP_BINARY);
    if sibling.is_file() {
        return Some(sibling);
    }
    tracing::error!(
        code = "desktop_not_found",
        path = %sibling.display(),
        "no desktop to open"
    );
    None
}

/// A desktop this akortd started.
pub(super) struct Launched {
    pid: Option<u32>,
    at: Instant,
    /// Attachments the hub had counted by then.
    attachments: u64,
    reaper: JoinHandle<()>,
}

impl Launched {
    /// Whether it is still alive, no desktop has attached since, and it is young enough to do so soon.
    pub(super) fn starting(&self, attachments: u64) -> bool {
        attachments == self.attachments
            && !self.reaper.is_finished()
            && self.at.elapsed() < LAUNCH_GRACE
    }

    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }
}

/// Starts the desktop on `state_dir`; it outlives this akortd.
pub(super) fn launch(
    desktop_bin: Option<&Path>,
    install_path: &Path,
    state_dir: &Path,
    activation_token: Option<String>,
    attachments: u64,
    children: &Children,
) -> Result<Launched, LaunchError> {
    let binary = resolve(desktop_bin, install_path).ok_or(LaunchError::NotFound)?;
    let mut command = Command::new(&binary);
    command
        .arg("--state-dir")
        .arg(state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .env_remove(HANDOVER_ENV)
        // An akortd the desktop starts later counts its own re-executions.
        .env_remove(akort_daemon_updater::updater::activate::IMAGE_REEXEC_ENV);
    // akortd's own token, if any, was meant for another window.
    match activation_token {
        Some(token) => command.env("XDG_ACTIVATION_TOKEN", token),
        None => command.env_remove("XDG_ACTIVATION_TOKEN"),
    };
    detach(&mut command);
    let mut child = command.spawn().map_err(|error| {
        tracing::error!(
            code = "desktop_launch_failed",
            path = %binary.display(),
            %error,
            "the desktop did not start"
        );
        LaunchError::NotStarted
    })?;
    let pid = child.id();
    tracing::info!(path = %binary.display(), pid, "started the desktop");
    if let Some(pid) = pid {
        children.insert(pid);
    }
    let children = children.clone();
    let reaper = tokio::spawn(async move {
        let ended = child.wait().await;
        if let Some(pid) = pid {
            children.remove(pid);
        }
        match ended {
            Ok(status) if status.success() => tracing::info!(pid, "the desktop exited"),
            Ok(status) => tracing::warn!(
                code = "desktop_exit_failed",
                pid,
                %status,
                "the desktop exited with a failure"
            ),
            Err(error) => {
                tracing::warn!(code = "desktop_wait_failed", pid, %error, "lost track of the desktop")
            }
        }
    });
    Ok(Launched {
        pid,
        at: Instant::now(),
        attachments,
        reaper,
    })
}

/// Its own process group, so a signal meant for akortd never reaches the desktop.
fn detach(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Everything logged while `f` runs.
    pub(in crate::tray_host) fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // With one dispatcher, a concurrent test without a subscriber could cache an event as disabled.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let value = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        (value, text)
    }

    #[test]
    fn the_given_desktop_wins_then_the_one_beside_akortd_with_a_warning() {
        let dir = super::super::tests::TempDir::new();
        let install = dir.path().join("akortd");
        let given = dir.path().join("elsewhere");
        let sibling = dir.path().join(DESKTOP_BINARY);

        let (found, log) = logged(|| resolve(Some(&given), &install));
        assert_eq!(found, None);
        assert!(log.contains("desktop_bin_missing"), "{log}");
        assert!(log.contains("desktop_not_found"), "{log}");
        let (found, log) = logged(|| resolve(None, &install));
        assert_eq!(found, None);
        assert!(!log.contains("desktop_bin_missing"), "{log}");
        assert!(log.contains("desktop_not_found"), "{log}");

        std::fs::write(&sibling, b"").unwrap();
        let (found, log) = logged(|| resolve(None, &install));
        assert_eq!((found.as_deref(), log.as_str()), (Some(&*sibling), ""));
        let (found, log) = logged(|| resolve(Some(&given), &install));
        assert_eq!(found.as_deref(), Some(&*sibling));
        assert!(log.contains("desktop_bin_missing"), "{log}");
        let (found, _) = logged(|| resolve(Some(dir.path()), &install));
        assert_eq!(found.as_deref(), Some(&*sibling), "a folder is no desktop");

        std::fs::write(&given, b"").unwrap();
        let (found, log) = logged(|| resolve(Some(&given), &install));
        assert_eq!((found.as_deref(), log.as_str()), (Some(&*given), ""));
    }
}
