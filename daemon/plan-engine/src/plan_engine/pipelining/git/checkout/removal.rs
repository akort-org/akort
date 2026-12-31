//! Removes a worktree through a sibling folder, so its own path is always either whole or gone.

use std::io;
use std::path::{Path, PathBuf};

use super::{Checked, Head, Removal, TREE_LIMITS, present};
use crate::plan_engine::pipelining::git::exec::fail;
use crate::plan_engine::pipelining::git::{GitError, RepoGit};

/// Lock reason of a worktree that was found clean and is being deleted.
pub(super) const MARKER: &str = "akort: deleting";
const SUFFIX: &str = ".removing";
const OP: &str = "worktree remove";

/// What is left of an earlier removal of the same path.
pub(super) enum Pending {
    Nothing,
    /// The folder set aside holds work that no commit has; it was not touched.
    Unsaved(String),
    /// Files that git no longer knows and that could not be deleted.
    Leftover(String),
}

enum Changes {
    None,
    /// Tracked files are missing, which the commit still has.
    MissingOnly,
    Unsaved,
}

/// The sibling folder in which the worktree at `path` is deleted.
pub(super) fn aside_of(path: &Path) -> Result<PathBuf, GitError> {
    let Some(name) = path.file_name() else {
        let detail = format!("{} does not name a folder", path.display());
        return Err(fail(OP, None, detail));
    };
    let mut name = name.to_owned();
    name.push(SUFFIX);
    Ok(path.with_file_name(name))
}

async fn delete_folder(folder: &Path) -> Result<(), String> {
    match tokio::time::timeout(TREE_LIMITS.time, tokio::fs::remove_dir_all(folder)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!("not deleted within {:?}", TREE_LIMITS.time)),
    }
}

/// Deletes files of a removed worktree that git has already forgotten.
async fn clear_leftover(aside: &Path) -> Pending {
    let link = aside.join(".git");
    let holds_repository = tokio::fs::symlink_metadata(&link)
        .await
        .is_ok_and(|meta| meta.is_dir());
    let failed = if holds_repository {
        Err("it holds a repository of its own".to_owned())
    } else {
        // Its link goes first: a folder that still has one is taken for an interrupted move.
        match tokio::fs::remove_file(&link).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.to_string()),
            _ => delete_folder(aside).await,
        }
    };
    let Err(why) = failed else {
        return Pending::Nothing;
    };
    let shown = aside.display();
    tracing::warn!(
        code = "worktree_leftover",
        path = %shown,
        error = %why,
        "files of a removed worktree could not be deleted"
    );
    Pending::Leftover(format!("cannot delete what is left in {shown}: {why}"))
}

impl RepoGit {
    /// Removes the worktree, or refuses and leaves it whole. Succeeds when it is already gone.
    #[doc(hidden)]
    pub async fn remove_checkout(&self, path: &Path) -> Result<Removal, GitError> {
        let aside = aside_of(path)?;
        let shown = path.display();
        let refused = |reason: String| Ok(Removal::Refused { reason });
        match self.finish_removal(path).await? {
            Pending::Nothing => {}
            Pending::Unsaved(reason) => return self.put_back(&aside, path, reason).await,
            Pending::Leftover(reason) => {
                if present(path).await? {
                    return refused(reason);
                }
            }
        }
        let registered = self.registered().await?;
        match (registered.at(path).is_some(), present(path).await?) {
            (false, false) => return Ok(Removal::Removed),
            (false, true) => return refused(format!("{shown} is not a registered worktree")),
            (true, false) => {
                self.unregister_missing(path).await?;
                return Ok(Removal::Removed);
            }
            (true, true) => {}
        }
        if let Some(reason) = registered.locks.get(path) {
            return refused(format!("{shown} is locked: {reason:?}"));
        }
        let moved = self.move_worktree(path, &aside).await?;
        if let Err(error) = moved {
            if present(path).await? {
                return refused(error.stderr);
            }
            let detail = format!("{shown} was only partly moved: {}", error.stderr);
            return Err(fail(OP, error.code, detail));
        }
        match self.finish_removal(path).await? {
            Pending::Nothing | Pending::Leftover(_) => Ok(Removal::Removed),
            Pending::Unsaved(reason) => self.put_back(&aside, path, reason).await,
        }
    }

    /// Continues a removal of `path` that stopped at any point; the start of every removal and creation.
    pub(super) async fn finish_removal(&self, path: &Path) -> Result<Pending, GitError> {
        let aside = aside_of(path)?;
        let shown = aside.display();
        let registered = self.registered().await?;
        let there = present(&aside).await?;
        if registered.at(&aside).is_none() {
            if !there {
                return Ok(Pending::Nothing);
            }
            let linked = tokio::fs::symlink_metadata(aside.join(".git"))
                .await
                .is_ok_and(|meta| meta.is_file());
            if !linked || registered.at(path).is_none() || present(path).await? {
                return Ok(clear_leftover(&aside).await);
            }
            // Git renames the folder before it updates the registration.
            tracing::warn!(
                code = "checkout_move_interrupted",
                path = %path.display(),
                "a worktree was renamed but not registered; the rename is undone"
            );
            tokio::fs::rename(&aside, path).await.map_err(|error| {
                let detail = format!("cannot rename {shown} to {}: {error}", path.display());
                fail(OP, None, detail)
            })?;
            return Ok(Pending::Nothing);
        }
        match registered.locks.get(&aside).map(String::as_str) {
            Some(MARKER) => return self.delete_marked(&aside).await,
            Some(reason) => {
                let detail = format!("{shown} is locked by someone else: {reason:?}");
                return Err(fail(OP, None, detail));
            }
            None => {}
        }
        if !there {
            self.unregister_missing(&aside).await?;
            return Ok(Pending::Nothing);
        }
        match self.checked(&aside).await? {
            Checked::Foreign(why) => return Err(fail(OP, None, why)),
            Checked::Ours(Head { branch: None, .. }) => {
                return Ok(Pending::Unsaved(format!("{shown} has a detached HEAD")));
            }
            Checked::Ours(_) => {}
        }
        match self.changes(&aside).await? {
            Changes::Unsaved => {
                return Ok(Pending::Unsaved(format!(
                    "{shown} has uncommitted or untracked files"
                )));
            }
            Changes::MissingOnly => tracing::warn!(
                code = "checkout_files_missing",
                path = %shown,
                "tracked files are missing; the commit has them, so the worktree is deleted"
            ),
            Changes::None => {}
        }
        self.mark(&aside).await?;
        self.delete_marked(&aside).await
    }

    /// Forces only on our marker; a file written between the check before it and this deletion is lost.
    async fn delete_marked(&self, aside: &Path) -> Result<Pending, GitError> {
        let shown = aside.display();
        let ours = aside
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(SUFFIX));
        let registered = self.registered().await?;
        let marked = registered.locks.get(aside).map(String::as_str) == Some(MARKER);
        if !ours || registered.at(aside).is_none() || !marked {
            let detail = format!("{shown} is not marked for deletion");
            return Err(fail(OP, None, detail));
        }
        // Git refuses a folder that lost its link, but clears the registration of a missing one.
        if present(aside).await? && !present(&aside.join(".git")).await? {
            delete_folder(aside).await.map_err(|why| {
                let detail = format!("cannot delete the rest of {shown}: {why}");
                fail(OP, None, detail)
            })?;
        }
        let mut command = self.command(&self.repo_root, &["worktree", "remove", "-f", "-f"]);
        command.arg(aside);
        let done = self
            .run_hookless_within(&self.repo_root, command, OP, &[], TREE_LIMITS)
            .await?;
        if done.code != 0 && self.registered().await?.at(aside).is_some() {
            return Err(done.error(OP));
        }
        if present(aside).await? {
            return Ok(clear_leftover(aside).await);
        }
        Ok(Pending::Nothing)
    }

    async fn mark(&self, aside: &Path) -> Result<(), GitError> {
        const OP: &str = "worktree lock";
        let args = ["worktree", "lock", "--reason", MARKER];
        let mut command = self.command(&self.repo_root, &args);
        command.arg(aside);
        let done = self.run_hookless(&self.repo_root, command, OP, &[]).await?;
        done.success(OP).map(drop)
    }

    /// Clears the registration of a worktree whose folder is gone; git refuses a locked one.
    async fn unregister_missing(&self, path: &Path) -> Result<(), GitError> {
        let mut command = self.command(&self.repo_root, &["worktree", "remove"]);
        command.arg(path);
        let done = self.run_hookless(&self.repo_root, command, OP, &[]).await?;
        done.success(OP).map(drop)
    }

    /// The inner error is git's refusal. Git would move into an existing `to`, so it must be absent.
    async fn move_worktree(
        &self,
        from: &Path,
        to: &Path,
    ) -> Result<Result<(), GitError>, GitError> {
        const OP: &str = "worktree move";
        if present(to).await? {
            let detail = format!("{} is in the way", to.display());
            return Ok(Err(fail(OP, None, detail)));
        }
        let mut command = self.command(&self.repo_root, &["worktree", "move"]);
        command.arg(from).arg(to);
        let done = self.run_hookless(&self.repo_root, command, OP, &[]).await?;
        Ok(done.success(OP).map(drop))
    }

    async fn put_back(
        &self,
        aside: &Path,
        path: &Path,
        reason: String,
    ) -> Result<Removal, GitError> {
        match self.move_worktree(aside, path).await? {
            Ok(()) => Ok(Removal::Refused { reason }),
            Err(error) => {
                let detail = format!(
                    "{reason}, and it cannot be moved back to {}: {}",
                    path.display(),
                    error.stderr
                );
                Err(fail(OP, error.code, detail))
            }
        }
    }

    async fn changes(&self, worktree: &Path) -> Result<Changes, GitError> {
        const OP: &str = "status";
        let args = [
            OP,
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--ignore-submodules=none",
        ];
        let status = self.run_in(worktree, OP, &args).await?.success(OP)?;
        let mut found = Changes::None;
        for record in status.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
            if !record.starts_with(b" D ") {
                return Ok(Changes::Unsaved);
            }
            found = Changes::MissingOnly;
        }
        Ok(found)
    }
}
