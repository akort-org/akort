// SPDX-License-Identifier: AGPL-3.0-only
//! Reads a CLI login from a folder of the user and copies it into an isolated account home.

#[cfg(all(test, unix))]
mod derived_tests;
mod folder;
#[cfg(all(test, unix))]
mod path_tests;
mod snapshot;
#[cfg(all(test, unix))]
pub(super) mod test_port;
#[cfg(all(test, unix))]
mod tests;
mod write;

use std::path::{Path, PathBuf};

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{LoginConflict, LoginFiles, LoginLayout, SidePlace};

use super::accounts::AccountError;
#[cfg(unix)]
use super::accounts::{CASE_INSENSITIVE_PATHS, paths_nest};
use super::provider_port::AccountProviders;

use folder::FileId;
pub use folder::{CheckedDir, Children, FolderRule, Problem, Refused, open_dir_below};
pub use snapshot::{LoginSnapshot, snapshot_home_login};
pub use write::{WrittenLogin, write_login};

/// The files of one login and the open folder they were read from.
#[derive(Debug)]
pub struct FoundLogin {
    provider: String,
    #[cfg(unix)]
    layout: &'static LoginLayout,
    folder: CheckedDir,
    files: LoginFiles,
    origin: Origin,
}

/// What tells this login from an earlier one in the same folder.
#[derive(Debug)]
enum Origin {
    Files(Vec<(&'static str, FileId)>),
    /// The provider's own mark of the sign-in.
    Derived([u8; 32]),
}

/// Every key a login yields, strongest first, and the side files that could not add to them.
#[derive(Debug)]
pub(super) struct LoginKeys {
    pub(super) keys: Vec<UpstreamIdentity>,
    pub(super) skipped: Vec<Refused>,
}

impl FoundLogin {
    /// `None` when the folder holds no login of the provider.
    pub(super) fn read(
        port: &dyn AccountProviders,
        provider: &str,
        layout: &'static LoginLayout,
        folder: CheckedDir,
        budget: &mut usize,
    ) -> Result<Option<Self>, Refused> {
        let (files, origin) = match folder.derived_login(port, provider)? {
            Some((files, mark)) => {
                charge_derived(layout, &files, budget)?;
                (files, Origin::Derived(mark))
            }
            None => {
                let (mut files, mut ids) = (Vec::new(), Vec::new());
                for file in layout.files {
                    let name = Path::new(file.name);
                    let read = folder.read_identified(name, file.max_bytes, budget)?;
                    if let Some((id, bytes)) = read {
                        files.push((file.name, bytes));
                        ids.push((file.name, id));
                    }
                }
                (LoginFiles::new(files), Origin::Files(ids))
            }
        };
        Ok((!files.is_empty()).then(|| Self {
            provider: provider.to_owned(),
            #[cfg(unix)]
            layout,
            folder,
            files,
            origin,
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

/// Holds a derived login to the same limits as the files it stands for.
fn charge_derived(
    layout: &LoginLayout,
    files: &LoginFiles,
    budget: &mut usize,
) -> Result<(), Refused> {
    for (name, bytes) in files.iter() {
        let file = layout
            .files
            .iter()
            .find(|file| file.name == name)
            .ok_or_else(|| Refused::new(name, Problem::BadName))?;
        if bytes.len() > file.max_bytes {
            let max = file.max_bytes;
            return Err(Refused::new(name, Problem::TooLarge { max }));
        }
        *budget = budget
            .checked_sub(bytes.len())
            .ok_or_else(|| Refused::new(name, Problem::OverBudget))?;
    }
    Ok(())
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
    let source = plain_absolute(source, "import_source_path")?;
    let folder = open_source(state_dir, &source, user_home, uid)?;
    let found = FoundLogin::read(port, provider, layout, folder, &mut { usize::MAX })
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
    let home = plain_absolute(home, "home_path")?;
    let read = || {
        let home = CheckedDir::open_exact(&home, uid, FolderRule::OwnedByUser)?;
        match home.open_below(layout.folder)? {
            Some(folder) => FoundLogin::read(port, provider, layout, folder, &mut { usize::MAX }),
            None => Ok(None),
        }
    };
    read().map_err(|refused| AccountError::Invalid {
        field: "home_path",
        reason: refused.to_string(),
    })
}

fn plain_absolute(path: &Path, field: &'static str) -> Result<PathBuf, AccountError> {
    folder::plain_absolute(path).map_err(|problem| AccountError::Invalid {
        field,
        reason: problem.to_string(),
    })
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
    let real_home = match std::fs::canonicalize(home) {
        Ok(real_home) => real_home,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                code = "login_source_home_missing",
                "the home folder does not exist, so only the last folder of an import source is checked for links"
            );
            return CheckedDir::open_exact(source, uid, rule).map_err(bad_import);
        }
        Err(error) => {
            let reason = format!("the user's home folder does not resolve: {error}");
            return Err(bad_import(reason));
        }
    };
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
