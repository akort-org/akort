// SPDX-License-Identifier: AGPL-3.0-only
//! Reads a CLI login from a folder of the user and copies it into an isolated account home.

mod folder;
#[cfg(all(test, unix))]
pub(super) mod test_port;
#[cfg(all(test, unix))]
mod tests;
mod write;

use std::path::Path;
#[cfg(unix)]
use std::path::{Component, PathBuf};

use akort_daemon_kernel::login_files::{LoginConflict, LoginFiles, LoginLayout, SidePlace};
use akort_proto::upstream_identity::UpstreamIdentity;

use super::accounts::AccountError;
#[cfg(unix)]
use super::accounts::{CASE_INSENSITIVE_PATHS, paths_nest};
use super::provider_port::AccountProviders;

pub use folder::{CheckedDir, Children, FolderRule, Problem, Refused, open_dir_below};
pub use write::{WrittenLogin, write_login};

/// The files of one login and the open folder they were read from.
#[derive(Debug)]
pub struct FoundLogin {
    provider: String,
    #[cfg(unix)]
    layout: &'static LoginLayout,
    folder: CheckedDir,
    files: LoginFiles,
}

/// Every key a login yields, strongest first, and the side files that could not add to them.
#[derive(Debug)]
pub(super) struct LoginKeys {
    pub(super) keys: Vec<UpstreamIdentity>,
    pub(super) skipped: Vec<Refused>,
}

impl FoundLogin {
    /// `None` when the folder holds none of the provider's login files.
    pub(super) fn read(
        provider: &str,
        layout: &'static LoginLayout,
        folder: CheckedDir,
        budget: &mut usize,
    ) -> Result<Option<Self>, Refused> {
        let mut files = Vec::new();
        for file in layout.files {
            if let Some(bytes) = folder.read_file(Path::new(file.name), file.max_bytes, budget)? {
                files.push((file.name, bytes));
            }
        }
        Ok((!files.is_empty()).then(|| Self {
            provider: provider.to_owned(),
            #[cfg(unix)]
            layout,
            folder,
            files: LoginFiles::new(files),
        }))
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn files(&self) -> &LoginFiles {
        &self.files
    }

    /// Every key this login yields, strongest first; an unreadable side file is logged and only leaves fewer keys.
    pub fn identify(
        &self,
        port: &dyn AccountProviders,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let LoginKeys { keys, skipped } = self.identify_within(port, &mut { usize::MAX })?;
        for refused in skipped {
            tracing::warn!(
                code = "login_side_file_skipped",
                provider = self.provider,
                %refused,
                "a side file was skipped while identifying a login"
            );
        }
        Ok(keys)
    }

    /// The first side file that changes the keys decides them.
    pub(in crate::routing) fn identify_within(
        &self,
        port: &dyn AccountProviders,
        budget: &mut usize,
    ) -> Result<LoginKeys, LoginConflict> {
        let own = port.identify(&self.provider, &self.files, None)?;
        let mut skipped = Vec::new();
        for side in port.side_files(&self.provider) {
            let read = |dir: &CheckedDir, budget: &mut usize| {
                dir.read_file(Path::new(side.name), side.max_bytes, budget)
            };
            let bytes = match side.place {
                SidePlace::InsideFolder => read(&self.folder, budget),
                SidePlace::BesideFolderNamed(name)
                    if self
                        .folder
                        .path()
                        .file_name()
                        .is_some_and(|own| own == name) =>
                {
                    self.folder.parent().and_then(|dir| read(&dir, budget))
                }
                SidePlace::BesideFolderNamed(_) => continue,
            };
            match bytes {
                Ok(Some(bytes)) => {
                    let keys = port.identify(&self.provider, &self.files, Some(&bytes))?;
                    if keys != own {
                        return Ok(LoginKeys { keys, skipped });
                    }
                }
                Ok(None) => {}
                Err(refused) => skipped.push(refused),
            }
        }
        Ok(LoginKeys { keys: own, skipped })
    }
}

fn bad_import(reason: impl ToString) -> AccountError {
    AccountError::Invalid {
        field: "import_source_path",
        reason: reason.to_string(),
    }
}

/// Reads the login in `source` for an import; below `user_home` no component of the path may be a link.
#[cfg(unix)]
pub fn stage_login(
    port: &dyn AccountProviders,
    state_dir: &Path,
    provider: &str,
    source: &Path,
    user_home: Option<&Path>,
    uid: u32,
) -> Result<FoundLogin, AccountError> {
    let layout = port.login_layout(provider).ok_or_else(|| {
        bad_import("provider runtime does not yet support isolated local credential import")
    })?;
    // A trailing slash would make every "last component is no link" check follow it.
    let source: PathBuf = plain_absolute(source, "import_source_path")?
        .components()
        .collect();
    let folder = open_source(state_dir, &source, user_home, uid)?;
    let found = FoundLogin::read(provider, layout, folder, &mut { usize::MAX })
        .map_err(bad_import)?
        .ok_or_else(|| bad_import("no usable credentials found in source home"))?;
    port.check_login(provider, &found.files)
        .map_err(bad_import)?;
    Ok(found)
}

#[cfg(not(unix))]
pub fn stage_login(
    _: &dyn AccountProviders,
    _: &Path,
    _: &str,
    _: &Path,
    _: Option<&Path>,
    _: u32,
) -> Result<FoundLogin, AccountError> {
    Err(bad_import(
        "local credential import cannot be verified as private on this platform",
    ))
}

/// The login in an account home, below its layout folder; `None` when there is none.
pub fn read_home_login(
    port: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    uid: u32,
) -> Result<Option<FoundLogin>, AccountError> {
    let Some(layout) = port.login_layout(provider) else {
        return Ok(None);
    };
    let read = || {
        let home = CheckedDir::open_exact(home, uid, FolderRule::OwnedByUser)?;
        match home.open_below(layout.folder.as_slice())? {
            Some(folder) => FoundLogin::read(provider, layout, folder, &mut { usize::MAX }),
            None => Ok(None),
        }
    };
    read().map_err(|refused| AccountError::Invalid {
        field: "home_path",
        reason: refused.to_string(),
    })
}

#[cfg(unix)]
fn plain_absolute<'a>(path: &'a Path, field: &'static str) -> Result<&'a Path, AccountError> {
    let refused = |reason: &str| {
        Err(AccountError::Invalid {
            field,
            reason: reason.into(),
        })
    };
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return refused("must be non-empty without NUL bytes");
    }
    if !path.is_absolute() {
        return refused("must be an absolute path");
    }
    if path
        .components()
        .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return refused("must not contain `.` or `..` components");
    }
    Ok(path)
}

/// Opens an import source and proves that the opened folder shares nothing with the state dir.
#[cfg(unix)]
fn open_source(
    state_dir: &Path,
    source: &Path,
    user_home: Option<&Path>,
    uid: u32,
) -> Result<CheckedDir, AccountError> {
    use std::os::unix::fs::MetadataExt;

    let overlap = || bad_import("source path must be disjoint from state_dir");
    if paths_nest(source, state_dir, CASE_INSENSITIVE_PATHS) {
        return Err(overlap());
    }
    let folder = open_source_folder(source, user_home, uid)?;
    let opened = folder
        .metadata()
        .map_err(|e| bad_import(format!("source directory unreadable: {e}")))?;
    let source_id = (opened.dev(), opened.ino());
    let canon_source = std::fs::canonicalize(source)
        .map_err(|e| bad_import(format!("source directory does not resolve: {e}")))?;
    let canon_state = std::fs::canonicalize(state_dir)
        .map_err(|e| bad_import(format!("state_dir does not resolve: {e}")))?;
    if paths_nest(&canon_source, &canon_state, CASE_INSENSITIVE_PATHS) {
        return Err(overlap());
    }
    let id_of = |path: &Path| {
        std::fs::metadata(path)
            .map(|meta| (meta.dev(), meta.ino()))
            .map_err(|e| bad_import(format!("cannot compare source with state_dir: {e}")))
    };
    if id_of(&canon_source)? != source_id {
        return Err(bad_import("source directory changed during open"));
    }
    let state_id = id_of(&canon_state)?;
    for (path, other) in [(&canon_source, state_id), (&canon_state, source_id)] {
        for ancestor in path.ancestors() {
            if id_of(ancestor)? == other {
                return Err(overlap());
            }
        }
    }
    Ok(folder)
}

#[cfg(unix)]
fn open_source_folder(
    source: &Path,
    user_home: Option<&Path>,
    uid: u32,
) -> Result<CheckedDir, AccountError> {
    let rule = FolderRule::OwnedByUser;
    let Some(home) = user_home else {
        tracing::warn!(
            code = "login_source_home_unknown",
            "no home folder is known, so only the last folder of an import source is checked for links"
        );
        return CheckedDir::open_exact(source, uid, rule).map_err(bad_import);
    };
    let real_home = std::fs::canonicalize(home)
        .map_err(|e| bad_import(format!("the user's home folder does not resolve: {e}")))?;
    let below = source
        .strip_prefix(home)
        .or_else(|_| source.strip_prefix(&real_home))
        .ok()
        .filter(|rest| !rest.as_os_str().is_empty());
    match below {
        Some(rest) => {
            let parts: Vec<_> = rest.components().collect();
            open_dir_below(home, &parts, uid, rule)
                .map_err(bad_import)?
                .ok_or_else(|| bad_import("source directory does not exist"))
        }
        None => CheckedDir::open_exact(source, uid, rule).map_err(bad_import),
    }
}
