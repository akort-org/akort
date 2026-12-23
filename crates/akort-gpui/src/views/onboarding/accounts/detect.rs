//! Finds the CLI logins of this computer and which account each one belongs to. Blocking; reads only, never writes.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};

use akort_proto::upstream_identity::{
    UpstreamIdentity, claude_account_files, upstream_identity_keys,
};

use super::auth_json::{AuthShape, holds_credentials};
use super::provider::Provider;

const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
/// Claude keeps its whole project history in this file.
const MAX_ACCOUNT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_T3_ANTIGRAVITY_PROFILES: usize = 64;

/// A login the host can copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetectedLogin {
    pub(super) provider: Provider,
    /// The CLI's own folder, which the host copies the login from.
    pub(super) folder: String,
    /// Every key the login is known by, strongest first; empty when it names no account.
    pub(super) identities: Vec<UpstreamIdentity>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Detection {
    pub(super) logins: Vec<DetectedLogin>,
    /// Signed in on this computer, but the host cannot copy these logins.
    pub(super) not_copyable: Vec<Provider>,
}

impl Detection {
    /// What the demo host's computer holds.
    pub(super) fn demo() -> Self {
        let login = |provider, folder: &str| DetectedLogin {
            provider,
            folder: folder.to_owned(),
            identities: Vec::new(),
        };
        Self {
            logins: vec![
                login(Provider::Claude, "/shadow/home/.claude"),
                login(Provider::Codex, "/shadow/home/.codex"),
            ],
            not_copyable: vec![Provider::OpenCode, Provider::Antigravity],
        }
    }
}

pub(super) fn detect_logins(home: Option<&Path>) -> Detection {
    let mut found = Detection::default();
    let Some(home) = home else {
        tracing::warn!("no home folder is known, so no logins can be found on this computer");
        return found;
    };
    let copyable = [
        (Provider::Claude, ".claude", ".credentials.json"),
        (Provider::Codex, ".codex", "auth.json"),
    ];
    for (provider, folder, file) in copyable {
        let folder = home.join(folder);
        let shape = match provider {
            Provider::Claude => AuthShape::Claude,
            _ => AuthShape::Codex,
        };
        let Some(credentials) = read_credentials(&folder, file, shape) else {
            continue;
        };
        if !cfg!(unix) {
            found.not_copyable.push(provider);
            continue;
        }
        found.logins.push(DetectedLogin {
            provider,
            identities: identify(provider, &credentials.0, &folder),
            folder: folder.to_string_lossy().into_owned(),
        });
    }
    let open_code = [".local/share/opencode", ".config/opencode"];
    if open_code.iter().any(|folder| {
        read_credentials(&home.join(folder), "auth.json", AuthShape::NonEmptyObject).is_some()
    }) {
        found.not_copyable.push(Provider::OpenCode);
    }
    if has_antigravity_login(home) {
        found.not_copyable.push(Provider::Antigravity);
    }
    found
}

/// Mirrors the host: an account file that is missing or says nothing new only leaves fewer keys.
fn identify(provider: Provider, credentials: &[u8], folder: &Path) -> Vec<UpstreamIdentity> {
    let own = upstream_identity_keys(provider.key(), credentials, None);
    let account_files = match provider {
        Provider::Claude => claude_account_files(folder),
        _ => Vec::new(),
    };
    let with_file = account_files.iter().find_map(|path| {
        let file = read_owned_file(path, MAX_ACCOUNT_FILE_BYTES)?;
        let keys = upstream_identity_keys(provider.key(), credentials, Some(&file.0));
        (keys != own).then_some(keys)
    });
    let keys = with_file.unwrap_or(own);
    if keys.is_empty() {
        tracing::warn!(
            provider = provider.key(),
            "a login names no account, so it may not be recognised as already connected"
        );
    }
    keys
}

struct ZeroedBuf(Vec<u8>);

impl Drop for ZeroedBuf {
    fn drop(&mut self) {
        self.0.fill(0);
        compiler_fence(Ordering::SeqCst);
        std::hint::black_box(&self.0);
    }
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn read_credentials(folder: &Path, file: &str, shape: AuthShape) -> Option<ZeroedBuf> {
    if !is_real_dir(folder) {
        return None;
    }
    read_owned_file(&folder.join(file), MAX_AUTH_FILE_BYTES)
        .filter(|buf| holds_credentials(&buf.0, shape))
}

/// A regular, non-empty file of this user up to `max` bytes, never through a symlink; a refusal other than "missing" is logged.
fn read_owned_file(path: &Path, max: u64) -> Option<ZeroedBuf> {
    let refused = |reason: &str| {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        tracing::warn!(%file, reason, "a login file was skipped");
        None
    };
    let file = match open_readonly(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return refused(&error.kind().to_string()),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return refused(&error.kind().to_string()),
    };
    if !meta.is_file() {
        return refused("not a regular file");
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::uid(&meta) != rustix::process::geteuid().as_raw() {
        return refused("owned by another user");
    }
    if meta.len() > max {
        return refused("too large");
    }
    // One allocation, so growing never leaves an unzeroed copy behind.
    let mut buf = ZeroedBuf(Vec::with_capacity(meta.len() as usize + 1));
    match file.take(meta.len() + 1).read_to_end(&mut buf.0) {
        Err(error) => refused(&error.kind().to_string()),
        Ok(_) if buf.0.len() as u64 > meta.len() => refused("changed while it was read"),
        Ok(_) => (!buf.0.is_empty()).then_some(buf),
    }
}

#[cfg(unix)]
fn open_readonly(path: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    Ok(rustix::fs::open(path, flags, Mode::empty())?.into())
}

#[cfg(not(unix))]
fn open_readonly(path: &Path) -> std::io::Result<std::fs::File> {
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    std::fs::File::open(path)
}

fn is_antigravity_login(folder: &Path) -> bool {
    [
        ("acp_token.json", AuthShape::AntigravityToken),
        ("antigravity-oauth-token", AuthShape::AntigravityToken),
        ("auth.json", AuthShape::NonEmptyObject),
        ("credentials.json", AuthShape::NonEmptyObject),
    ]
    .into_iter()
    .any(|(file, shape)| read_credentials(folder, file, shape).is_some())
}

/// `None` when any folder on the way is missing or a symlink.
fn real_dir_under(home: &Path, segments: &[&str]) -> Option<PathBuf> {
    let mut dir = home.to_path_buf();
    for segment in segments {
        dir.push(segment);
        if !is_real_dir(&dir) {
            return None;
        }
    }
    Some(dir)
}

fn has_antigravity_login(home: &Path) -> bool {
    let own_folders: [&[&str]; 5] = [
        &[".gemini", "antigravity-cli"],
        &[".gemini", "antigravity-acp"],
        &[".gemini", "antigravity"],
        &[".antigravity"],
        &[".config", "antigravity"],
    ];
    if own_folders.iter().any(|segments| {
        real_dir_under(home, segments).is_some_and(|folder| is_antigravity_login(&folder))
    }) {
        return true;
    }
    let t3 = [".t3", "userdata", "providers", "antigravity"];
    let Some(profiles) = real_dir_under(home, &t3).and_then(|dir| std::fs::read_dir(dir).ok())
    else {
        return false;
    };
    profiles
        .flatten()
        .map(|entry| entry.path())
        .filter(|profile| is_real_dir(profile))
        .take(MAX_T3_ANTIGRAVITY_PROFILES)
        .any(|profile| {
            ["antigravity-acp", "antigravity-cli"]
                .iter()
                .any(|folder| is_antigravity_login(&profile.join(folder)))
        })
}

#[cfg(test)]
#[path = "detect_tests.rs"]
mod tests;
