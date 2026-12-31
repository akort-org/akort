//! What a process was started with, kept in its durable record so a later launch can tell whether it still fits.
#![cfg(unix)]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use akort_provider_types::launch_env::{ENV_CHECKOUT_RW_DIRS, checkout_fence, checkout_rw_dirs};
use serde::{Deserialize, Serialize};

use crate::pool::{AccountStamp, LaunchSpec, PoolError};

/// One folder as it was when a process was started on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderId {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}

impl FolderId {
    /// `source` says where the path came from, for the refusal.
    fn read(path: &Path, source: &str) -> Result<Self, PoolError> {
        let refused = |reason: &str| {
            PoolError::LaunchRefused(format!("{source} {}: {reason}", path.display()))
        };
        if !path.is_absolute() {
            return Err(refused("not an absolute path"));
        }
        let canonical = std::fs::canonicalize(path).map_err(|error| refused(&error.to_string()))?;
        let found =
            std::fs::symlink_metadata(&canonical).map_err(|error| refused(&error.to_string()))?;
        if !found.is_dir() {
            return Err(refused("not a folder"));
        }
        Ok(Self {
            device: found.dev(),
            inode: found.ino(),
            path: canonical,
        })
    }
}

/// What a process was started with, kept in its durable record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRecord {
    /// Whether the agent's socket folder, attachments included, is visible to the process.
    pub attachments_readable: bool,
    pub checkout_fence: Option<String>,
    /// The worktree first, then `checkout_rw_dirs`; canonical paths.
    pub folders: Vec<FolderId>,
    pub account_generation: Option<u64>,
    pub credential_epoch: Option<u64>,
}

impl LaunchRecord {
    /// Reads fence, folders and account numbers now, before the process starts. An unusable folder is `LaunchRefused`, naming the folder or variable.
    pub fn capture(spec: &LaunchSpec, attachments_readable: bool) -> Result<Self, PoolError> {
        let extra = checkout_rw_dirs(&spec.env).map_err(PoolError::LaunchRefused)?;
        let mut folders = Vec::with_capacity(extra.len() + 1);
        folders.push(FolderId::read(&spec.cwd, "worktree")?);
        for dir in &extra {
            folders.push(FolderId::read(dir, ENV_CHECKOUT_RW_DIRS)?);
        }
        Ok(Self {
            attachments_readable,
            checkout_fence: checkout_fence(&spec.env),
            folders,
            account_generation: spec.account.map(|stamp| stamp.generation),
            credential_epoch: spec.account.map(|stamp| stamp.credential_epoch),
        })
    }

    /// Why a process started with `self` cannot serve `now`: fence or folders differ. Account numbers are not compared here; the runner's gate does that.
    pub fn stale_mounts(&self, now: &LaunchRecord) -> Option<String> {
        if self.checkout_fence != now.checkout_fence {
            let name = |fence: &Option<String>| fence.clone().unwrap_or_else(|| "none".into());
            return Some(format!(
                "started for checkout {}, now {}",
                name(&self.checkout_fence),
                name(&now.checkout_fence)
            ));
        }
        if self.folders.len() != now.folders.len() {
            return Some(format!(
                "started on {} folders, now {}",
                self.folders.len(),
                now.folders.len()
            ));
        }
        let (old, new) = self
            .folders
            .iter()
            .zip(&now.folders)
            .find(|(old, new)| old != new)?;
        Some(match old.path == new.path {
            true => format!("folder {} was replaced since the start", old.path.display()),
            false => format!(
                "started on folder {}, now {}",
                old.path.display(),
                new.path.display()
            ),
        })
    }

    pub fn account(&self) -> Option<AccountStamp> {
        Some(AccountStamp {
            generation: self.account_generation?,
            credential_epoch: self.credential_epoch?,
        })
    }
}

#[cfg(test)]
#[path = "launch_record_tests.rs"]
mod tests;
