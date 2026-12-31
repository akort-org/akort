//! Which folders a wrapped process must find empty: the runtime folder with the bus and keyring sockets, and live logins.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Under the user's home; each can lead to a login that is not the account's.
const LIVE_FOLDERS: [&[&str]; 5] = [
    &[".dbus"],
    &[".gemini"],
    &[".antigravity"],
    &[".config", "antigravity"],
    &[".t3", "userdata", "providers", "antigravity"],
];
/// Names in a runtime folder that lead to a bus or a keyring.
const SECRET_NAMES: [&str; 5] = ["bus", "dbus", "keyring", "gcr", "kwallet"];

const SSH_BOUND: &str = "antigravity_ssh_agent_bound";

/// Where this machine keeps the sockets of a desktop session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Desktop {
    /// `/run/user`, with one folder per signed-in user.
    pub run_user: PathBuf,
    /// `$XDG_RUNTIME_DIR`
    pub runtime_dir: Option<PathBuf>,
    /// `$SSH_AUTH_SOCK`
    pub ssh_socket: Option<PathBuf>,
}

impl Desktop {
    pub(crate) fn of_this_process() -> Self {
        let path = |name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            run_user: "/run/user".into(),
            runtime_dir: path("XDG_RUNTIME_DIR"),
            ssh_socket: path("SSH_AUTH_SOCK"),
        }
    }
}

/// Found anew for every launch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Covers {
    /// Resolved and sorted; none lies in another.
    folders: Vec<PathBuf>,
    /// The one socket put back into a covered runtime folder.
    ssh_socket: Option<PathBuf>,
    /// What the log should say about this launch.
    notes: Vec<&'static str>,
}

impl Covers {
    pub(crate) fn find(desktop: &Desktop, user_homes: &[&Path]) -> Result<Self, String> {
        let mut notes = Vec::new();
        let mut runtime = Vec::new();
        match folder(&desktop.run_user)? {
            Some(found) => runtime.push(found),
            None => notes.push("antigravity_no_run_user"),
        }
        if let Some(dir) = &desktop.runtime_dir {
            if !dir.is_absolute() {
                return Err(format!(
                    "XDG_RUNTIME_DIR is {}, which is not an absolute path",
                    dir.display()
                ));
            }
            match folder(dir)? {
                Some(found) => runtime.push(found),
                None => notes.push("antigravity_no_runtime_dir"),
            }
        }
        let ssh_socket = desktop
            .ssh_socket
            .as_deref()
            .and_then(|socket| Some((socket, runtime.iter().find(|dir| socket.starts_with(dir))?)))
            .and_then(|(socket, dir)| {
                let usable = is_plain_socket(socket) && !names_a_secret(socket, dir);
                notes.push(match usable {
                    true => SSH_BOUND,
                    false => "antigravity_ssh_agent_not_bound",
                });
                usable.then(|| socket.to_path_buf())
            });
        if user_homes.is_empty() {
            notes.push("antigravity_user_home_unknown");
        }
        let mut folders = runtime;
        for home in user_homes {
            for live in LIVE_FOLDERS {
                folders.extend(folder(&home.join(live.iter().collect::<PathBuf>()))?);
            }
        }
        folders.sort();
        folders.dedup_by(|later, earlier| later.starts_with(earlier));
        Ok(Self {
            folders,
            ssh_socket,
            notes,
        })
    }

    /// Refuses when something the process needs would be hidden from it; bubblewrap itself would not complain.
    pub(crate) fn check_visible(&self, what: &str, path: &Path) -> Result<(), String> {
        match hiding(&self.folders, path)? {
            None => Ok(()),
            Some(cover) => Err(format!(
                "{} must be hidden from Antigravity, because it can lead to another account's login, but it holds {what} {}",
                cover.display(),
                path.display()
            )),
        }
    }

    pub(crate) fn into_folders(self) -> Vec<PathBuf> {
        self.folders
    }

    /// Bubblewrap's options, in the order it has to apply them.
    pub(crate) fn args(&self) -> Result<Vec<String>, String> {
        for code in &self.notes {
            match *code {
                SSH_BOUND => tracing::info!(code, "Antigravity may use the SSH agent"),
                _ => tracing::warn!(
                    code,
                    "part of the desktop session is missing for Antigravity"
                ),
            }
        }
        let mut args = Vec::new();
        for folder in &self.folders {
            args.extend(["--tmpfs".to_owned(), text(folder)?]);
        }
        if let Some(socket) = &self.ssh_socket {
            let socket = text(socket)?;
            args.extend(["--bind".to_owned(), socket.clone(), socket]);
        }
        Ok(args)
    }
}

/// The one of `covers` that hides `path` or what it leads to.
pub(crate) fn hiding<'a>(covers: &'a [PathBuf], path: &Path) -> Result<Option<&'a Path>, String> {
    let resolved = resolve(path)?;
    Ok(covers
        .iter()
        .find(|cover| path.starts_with(cover) || resolved.starts_with(cover))
        .map(PathBuf::as_path))
}

/// The real folder behind `path`, or `None` when there is nothing; anything that cannot be covered is an error.
fn folder(path: &Path) -> Result<Option<PathBuf>, String> {
    let refused = |problem: &dyn std::fmt::Display| {
        format!("{} cannot be closed off: {problem}", path.display())
    };
    match std::fs::canonicalize(path) {
        Ok(real) if real.is_dir() => Ok(Some(real)),
        Ok(_) => Err(refused(&"it is not a folder")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(refused(&error)),
    }
}

/// `path` without links; the part that does not exist yet is kept as it is.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    match (std::fs::canonicalize(path), path.parent(), path.file_name()) {
        (Ok(real), ..) => Ok(real),
        (Err(error), Some(parent), Some(name)) if error.kind() == ErrorKind::NotFound => {
            Ok(resolve(parent)?.join(name))
        }
        (Err(error), ..) => Err(format!("{} does not resolve: {error}", path.display())),
    }
}

fn names_a_secret(socket: &Path, below: &Path) -> bool {
    socket
        .strip_prefix(below)
        .unwrap_or(socket)
        .components()
        .any(|part| {
            let name = part.as_os_str().to_string_lossy();
            SECRET_NAMES.iter().any(|secret| name.starts_with(secret))
        })
}

/// A socket of this user with no link anywhere on the way.
#[cfg(unix)]
fn is_plain_socket(path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    std::fs::canonicalize(path).is_ok_and(|real| real.as_os_str() == path.as_os_str())
        && std::fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_type().is_socket() && meta.uid() == crate::host_files::current_uid()
        })
}

#[cfg(not(unix))]
fn is_plain_socket(_path: &Path) -> bool {
    false
}

pub(crate) fn text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not a UTF-8 path", path.display()))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "covers_tests.rs"]
mod tests;
