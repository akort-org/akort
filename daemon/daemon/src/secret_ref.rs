//! Resolution of a route's [`SecretRef`]; `file:` goes through one descriptor and fails closed.

#[cfg(unix)]
use std::io::Read;

#[cfg(unix)]
use zeroize::Zeroize;
use zeroize::Zeroizing;

use crate::state::SecretRef;

const MAX_SECRET_BYTES: u64 = 64 * 1024;

/// The secret text with trailing newlines trimmed; errors never carry secret bytes.
pub fn resolve(secret: &SecretRef) -> Result<Zeroizing<String>, String> {
    match secret {
        SecretRef::Env(name) => match std::env::var(name) {
            Ok(value) => non_empty(Zeroizing::new(value), &format!("env var {name}")),
            Err(_) => Err(format!("secret env var {name} is not set")),
        },
        SecretRef::File(path) => read_file(path),
    }
}

fn non_empty(mut secret: Zeroizing<String>, origin: &str) -> Result<Zeroizing<String>, String> {
    let trimmed = secret.trim_end_matches(['\r', '\n']).len();
    secret.truncate(trimmed);
    if secret.is_empty() {
        return Err(format!("secret in {origin} is empty"));
    }
    if secret.chars().any(char::is_control) {
        return Err(format!("secret in {origin} contains control characters"));
    }
    Ok(secret)
}

/// The `fstat` fields a secret file is judged on.
pub struct Stat {
    pub regular: bool,
    pub uid: u32,
    pub mode: u32,
    pub len: u64,
}

/// Regular file, owned by `euid`, no group/other access, within the size cap.
pub fn check_stat(stat: &Stat, euid: u32) -> Result<(), String> {
    if !stat.regular {
        return Err("is not a regular file".into());
    }
    if stat.uid != euid {
        return Err("is not owned by the daemon user".into());
    }
    if stat.mode & 0o077 != 0 {
        return Err(format!(
            "must not be accessible by group or others (mode {:o})",
            stat.mode & 0o777
        ));
    }
    if stat.len > MAX_SECRET_BYTES {
        return Err(format!("exceeds {MAX_SECRET_BYTES} bytes"));
    }
    Ok(())
}

/// Walks `path` from `/` one `openat(O_NOFOLLOW)` at a time, so a symlink in any component fails the open.
#[cfg(unix)]
fn open_no_symlinks(path: &str) -> Result<std::fs::File, String> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags, openat};

    let path = std::path::Path::new(path);
    if !path.is_absolute() {
        return Err("must be an absolute path".into());
    }
    let names: Vec<_> = path
        .components()
        .skip(1)
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err("must not contain `.` or `..` components"),
        })
        .collect::<Result<_, _>>()?;
    let (file_name, ancestors) = names.split_last().ok_or("must name a file")?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = openat(rustix::fs::CWD, "/", dir_flags, Mode::empty())
        .map_err(|err| format!("cannot open /: {err}"))?;
    for name in ancestors {
        dir = openat(&dir, *name, dir_flags, Mode::empty())
            .map_err(|err| format!("cannot open directory {name:?} without symlinks: {err}"))?;
    }
    // O_NONBLOCK keeps a FIFO from blocking the open; the type check rejects it afterwards.
    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    openat(&dir, *file_name, file_flags, Mode::empty())
        .map(std::fs::File::from)
        .map_err(|err| format!("cannot open file {file_name:?} without symlinks: {err}"))
}

/// Opens `path` without following a symlink in any component, then checks regular file, owner == euid, mode and size on that one descriptor and reads from it.
#[cfg(unix)]
pub fn read_file(path: &str) -> Result<Zeroizing<String>, String> {
    use std::os::unix::fs::MetadataExt;

    let mut file =
        open_no_symlinks(path).map_err(|reason| format!("secret file {path} {reason}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("cannot stat secret file {path}: {err}"))?;
    let stat = Stat {
        regular: meta.is_file(),
        uid: meta.uid(),
        mode: meta.mode(),
        len: meta.len(),
    };
    check_stat(&stat, rustix::process::geteuid().as_raw())
        .map_err(|reason| format!("secret file {path} {reason}"))?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(meta.len() as usize + 1));
    (&mut file)
        .take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read secret file {path}: {err}"))?;
    if bytes.len() as u64 > MAX_SECRET_BYTES {
        return Err(format!(
            "secret file {path} exceeds {MAX_SECRET_BYTES} bytes"
        ));
    }
    let text = String::from_utf8(std::mem::take(&mut *bytes)).map_err(|err| {
        err.into_bytes().zeroize();
        format!("secret file {path} is not UTF-8")
    })?;
    non_empty(Zeroizing::new(text), &format!("file {path}"))
}

#[cfg(not(unix))]
pub fn read_file(path: &str) -> Result<Zeroizing<String>, String> {
    Err(format!("secret file {path}: file secrets need a unix host"))
}
