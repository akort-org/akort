//! Keeps the Antigravity CLI away from the login in the user's keyring, which no account home shuts out.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, probe_containment_available,
};
use akort_daemon_kernel::login_files::LocalLoginCommand;

/// Without this variable the CLI looks for the bus in the run-user folder by itself.
const BUS_VARIABLE: &str = "DBUS_SESSION_BUS_ADDRESS";
const KEYRING_VARIABLE: &str = "GNOME_KEYRING_CONTROL";
/// Never created; the CLI is told to look for the bus here.
const MISSING_BUS: &str = ".no-session-bus";

/// Whether this machine can keep a process away from the keyring; found out once, at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyringIsolation {
    /// The bubblewrap that every host and sign-in runs through.
    Bwrap(PathBuf),
    /// Why there is none; every launch is refused with it.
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

    pub(crate) fn bwrap(&self) -> Result<&Path, String> {
        match self {
            Self::Bwrap(bwrap) => Ok(bwrap),
            Self::Unavailable(reason) => Err(format!(
                "Akort cannot keep Antigravity away from this computer's keyring, so it could run on another account's login: {reason}"
            )),
        }
    }

    /// `command` with today's view of the disk, but no way to the session bus or the keyring's own folder.
    /// The result starts bubblewrap, which stays as the parent of the CLI in the same process group.
    pub fn wrap(
        &self,
        command: LocalLoginCommand,
        account_home: &Path,
        run_user: &Path,
    ) -> Result<LocalLoginCommand, String> {
        let bwrap = self.bwrap()?.to_path_buf();
        let mut args = vec!["--dev-bind".to_owned(), "/".into(), "/".into()];
        let bus = run_user.join("bus");
        if exists(&bus, false)? {
            args.extend(["--ro-bind".into(), "/dev/null".into(), text(&bus)?]);
        }
        let keyring = run_user.join("keyring");
        if exists(&keyring, true)? {
            args.extend(["--tmpfs".into(), text(&keyring)?]);
        }
        args.extend([
            "--setenv".into(),
            BUS_VARIABLE.into(),
            missing_bus(account_home)?,
        ]);
        args.extend(["--unsetenv".into(), KEYRING_VARIABLE.into(), "--".into()]);
        args.push(text(&command.binary)?);
        args.extend(command.args);
        Ok(LocalLoginCommand {
            binary: bwrap,
            args,
        })
    }
}

/// Where this user's session bus and keyring sockets are.
pub(crate) fn default_run_user() -> PathBuf {
    #[cfg(unix)]
    let uid = rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;
    PathBuf::from(format!("/run/user/{uid}"))
}

/// Whether there is something to cover; anything that cannot be covered for certain is an error.
fn exists(path: &Path, is_folder: bool) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_symlink() && meta.is_dir() == is_folder => Ok(true),
        Ok(_) => Err(format!(
            "{} cannot be closed off, because it is not what it should be",
            path.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "{} cannot be closed off: {}",
            path.display(),
            error.kind()
        )),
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

fn text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not a UTF-8 path", path.display()))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "isolation_tests.rs"]
mod tests;
