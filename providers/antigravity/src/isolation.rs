//! Keeps the Antigravity CLI away from the login in the user's keyring, which no account home shuts out.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, probe_containment_available,
};
use akort_daemon_kernel::login_files::LocalLoginCommand;

use crate::covers::{Covers, text};

/// Without this variable the CLI looks for the bus in the run-user folder by itself.
const BUS_VARIABLE: &str = "DBUS_SESSION_BUS_ADDRESS";
/// Each of them leads to the user's desktop session, where a bus or a keyring can be found.
const SESSION_VARIABLES: [&str; 6] = [
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "GNOME_KEYRING_CONTROL",
    "KDE_FULL_SESSION",
];
/// Only the owner opens a sign-in page, so whatever the CLI starts as a browser opens nothing.
const NO_BROWSER: [&str; 3] = ["--setenv", "BROWSER", "false"];
/// Never created; the CLI is told to look for the bus here.
const MISSING_BUS: &str = ".no-session-bus";

const HELD_ON_LINUX: &str = "Akort needs a working bubblewrap (bwrap) to keep Antigravity apart from the login in this computer's keyring. Install bubblewrap, then start Akort again. If it is already installed, Akort's log says why it does not work.";
const HELD_ELSEWHERE: &str = "Antigravity accounts are not supported on this system yet.";
/// Shown to the owner; what the probe found goes only to the log.
const HELD: &str = if cfg!(target_os = "linux") {
    HELD_ON_LINUX
} else {
    HELD_ELSEWHERE
};

/// Whether this machine can keep a process away from the keyring; found out once, at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyringIsolation {
    /// The bubblewrap that every host and sign-in runs through.
    Bwrap(PathBuf),
    /// What the probe found, for the log; the owner is told `held` instead.
    Unavailable(String),
}

impl KeyringIsolation {
    /// Runs bubblewrap once; the opt-in to uncontained workers makes no difference here.
    pub fn detect(policy: &ContainmentPolicy) -> Self {
        match probe_containment_available(policy) {
            Ok(probe) => Self::Bwrap(probe.bwrap_binary),
            Err(ContainmentError::ContainmentUnavailable { reason }) => Self::Unavailable(reason),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    /// Why no Antigravity account works on this machine, in words for the owner.
    pub(crate) fn held(&self) -> Option<&'static str> {
        match self {
            Self::Bwrap(_) => None,
            Self::Unavailable(_) => Some(HELD),
        }
    }

    pub(crate) fn bwrap(&self) -> Result<&Path, String> {
        match self {
            Self::Bwrap(bwrap) => Ok(bwrap),
            Self::Unavailable(_) => Err(HELD.to_owned()),
        }
    }

    /// `command` with today's view of the disk, except that everything in `covers` is empty.
    /// The result starts bubblewrap, which stays as the parent of the CLI in the same process group.
    /// Abstract sockets and the kernel keyring stay within reach of a process that looks for them.
    pub(crate) fn wrap(
        &self,
        command: LocalLoginCommand,
        account_home: &Path,
        covers: &Covers,
    ) -> Result<LocalLoginCommand, String> {
        let bwrap = self.bwrap()?.to_path_buf();
        let mut args = vec!["--dev-bind".to_owned(), "/".into(), "/".into()];
        args.extend(covers.args()?);
        let bus = missing_bus(account_home)?;
        args.extend(["--setenv".into(), BUS_VARIABLE.into(), bus]);
        args.extend(NO_BROWSER.map(str::to_owned));
        for name in SESSION_VARIABLES {
            args.extend(["--unsetenv".into(), name.into()]);
        }
        args.extend(["--".into(), text(&command.binary)?]);
        args.extend(command.args);
        Ok(LocalLoginCommand {
            binary: bwrap,
            args,
        })
    }
}

fn missing_bus(account_home: &Path) -> Result<String, String> {
    let path = account_home.join(MISSING_BUS);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => {
            return Err(format!(
                "{} must not exist: it stands for a session bus that is not there",
                path.display()
            ));
        }
    }
    let mut address = "unix:path=".to_owned();
    for byte in text(&path)?.bytes() {
        match byte {
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'_' | b'/' | b'.' => {
                address.push(char::from(byte));
            }
            _ => write!(address, "%{byte:02x}").map_err(|error| error.to_string())?,
        }
    }
    Ok(address)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "isolation_tests.rs"]
mod tests;
