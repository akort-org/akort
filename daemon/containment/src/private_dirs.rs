//! The folders under a user home that hold logins and keys, which no sandbox may show.

#[cfg(target_os = "linux")]
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::path::{Component, Path, PathBuf};

/// The user's own CLI folders, as path components under a user home; constant, so it holds even for a provider that is not registered.
pub const LIVE_CLI_DIRS: &[&[&str]] = &[
    &[".claude"],
    &[".codex"],
    &[".gemini"],
    &[".antigravity"],
    &[".config", "antigravity"],
    &[".t3", "userdata", "providers"],
    &[".local", "share", "opencode"],
    &[".config", "opencode"],
];

#[cfg(target_os = "linux")]
const SECRET_DIRS: &[&[&str]] = &[
    &[".config"],
    &[".ssh"],
    &[".aws"],
    &[".azure"],
    &[".docker"],
    &[".gnupg"],
    &[".kube"],
    &[".mozilla"],
    &[".password-store"],
    &[".pki"],
    &[".local", "share", "keyrings"],
];

/// Why `path` sits directly inside a user home (e.g. `~/.claude.json`, `~/.netrc`), or `None`.
#[cfg(target_os = "linux")]
pub(crate) fn exposes_home_top_level(path: &Path, user_homes: &[PathBuf]) -> Option<String> {
    for home in user_homes {
        let real = std::fs::canonicalize(home);
        for home in [Some(home.as_path()), real.as_deref().ok()]
            .into_iter()
            .flatten()
        {
            if path.parent() == Some(home) {
                return Some(format!(
                    "is a top-level file or folder directly inside user home {}",
                    home.display()
                ));
            }
        }
    }
    None
}

/// Why mounting the canonical `path` would show a user home or a private folder, or `None`. A private folder's name counts under any parent.
#[cfg(target_os = "linux")]
pub(crate) fn exposes_private_dir(path: &Path, user_homes: &[PathBuf]) -> Option<String> {
    let names: Vec<&OsStr> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    if let Some(reason) = exposes_home_top_level(path, user_homes) {
        return Some(reason);
    }
    for dir in LIVE_CLI_DIRS.iter().chain(SECRET_DIRS) {
        if names.windows(dir.len()).any(|window| window == *dir) {
            return Some(format!("is inside the private folder {}", dir.join("/")));
        }
        for home in user_homes {
            let mut private = home.clone();
            private.extend(*dir);
            let real = std::fs::canonicalize(&private);
            for private in [Some(private), real.ok()].into_iter().flatten() {
                if path.starts_with(&private) || private.starts_with(path) {
                    return Some(format!("shows the private folder {}", private.display()));
                }
            }
        }
    }
    None
}
