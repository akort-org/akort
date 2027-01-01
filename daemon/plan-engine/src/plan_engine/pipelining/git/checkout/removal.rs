//! Removes a worktree through a sibling folder, so its own path is always either whole or gone.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt as _;

use super::{Checked, Removal, TREE_LIMITS, present};
use crate::plan_engine::pipelining::git::exec::{exec, fail};
use crate::plan_engine::pipelining::git::{GitError, RepoGit};

const SUFFIX: &str = ".removing";
const OP: &str = "worktree remove";

/// What is left of an earlier removal of the same path.
pub(super) enum Pending {
    Nothing,
    /// The folder set aside holds work that no commit has; only missing tracked files were restored in it.
    Unsaved(String),
    /// A folder that git does not know; whatever is in it stays.
    Leftover(String),
}

/// What a look at a worktree found.
#[derive(Default)]
struct Found {
    /// Missing files that the index still has, each ended by NUL.
    missing: Vec<u8>,
    /// Why the worktree must not be deleted.
    unsaved: Option<String>,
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

/// Every folder above `path`.
fn folders(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    ends.map(move |(end, _)| &path[..end])
}

/// Untracked files, and the folders they are in.
struct Untracked<'a> {
    files: HashSet<&'a [u8]>,
    folders: HashSet<&'a [u8]>,
}

impl<'a> Untracked<'a> {
    fn of(records: &[&'a [u8]]) -> Self {
        let files: HashSet<&'a [u8]> = records
            .iter()
            .filter_map(|record| record.strip_prefix(b"?? "))
            .collect();
        let folders = files.iter().copied().flat_map(folders).collect();
        Self { files, folders }
    }

    /// Whether something untracked now stands at `path` or where it needs a folder.
    fn replaces(&self, path: &[u8]) -> bool {
        self.folders.contains(path) || folders(path).any(|folder| self.files.contains(folder))
    }
}

/// Sorts the records of `git status -z`, whose first three bytes are the state and a space.
fn sort_changes(status: &[u8], shown: &str) -> Found {
    let records: Vec<&[u8]> = status
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .collect();
    let untracked = Untracked::of(&records);
    let mut found = Found::default();
    for record in records {
        let (state, path) = record.split_at(record.len().min(3));
        let in_index = !matches!(state, b"DD " | b"UD ");
        if in_index && state.ends_with(b"D ") && !untracked.replaces(path) {
            found.missing.extend_from_slice(path);
            found.missing.push(0);
        }
        if state != b" D " && found.unsaved.is_none() {
            let path = String::from_utf8_lossy(path);
            let why = format!("{shown} has uncommitted or untracked files, such as {path:?}");
            found.unsaved = Some(why);
        }
    }
    found
}

fn kept(aside: &Path, why: String) -> Pending {
    tracing::warn!(
        code = "checkout_removal_kept",
        path = %aside.display(),
        reason = %why,
        "the worktree is not deleted: by the repository's own ignore rules it holds unsaved files"
    );
    Pending::Unsaved(why)
}

/// Leaves a folder alone that git does not know: nothing can tell whether it holds work.
fn left_over(aside: &Path) -> Pending {
    let shown = aside.display();
    let why = format!(
        "the folder {shown} is in the way: git does not know it, so a person has to check and delete it"
    );
    tracing::warn!(
        code = "worktree_folder_unknown",
        path = %shown,
        reason = %why,
        "a folder that git does not know is not touched"
    );
    Pending::Leftover(why)
}

/// Git deletes the link of a worktree in no fixed order; without it nothing in the folder can be checked.
async fn restore_link(aside: &Path, admin: &Path) -> Result<(), GitError> {
    let shown = aside.display();
    tracing::warn!(
        code = "checkout_link_missing",
        path = %shown,
        "a half-deleted worktree lost its .git file; it is written again to check what is left"
    );
    let link = format!("gitdir: {}\n", admin.display());
    // Renamed into place, so a crash leaves either the whole file or none.
    let draft = aside.with_added_extension(format!("link-{}", uuid::Uuid::now_v7()));
    let written = write_link(&draft, &link, &aside.join(".git")).await;
    written.map_err(|error| fail(OP, None, format!("cannot link {shown} to git: {error}")))
}

async fn write_link(draft: &Path, link: &str, target: &Path) -> io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    let mut file = options.write(true).create_new(true).open(draft).await?;
    let written: io::Result<()> = async {
        file.write_all(link.as_bytes()).await?;
        file.sync_all().await?;
        tokio::fs::rename(draft, target).await
    }
    .await;
    if written.is_err()
        && let Err(error) = tokio::fs::remove_file(draft).await
    {
        tracing::warn!(
            code = "checkout_link_draft_left",
            path = %draft.display(),
            %error,
            "an unused draft of a .git file could not be deleted"
        );
    }
    written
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
        // Once it is moved, missing files are restored, which would undo deletions in a worktree that stays.
        if let Some(why) = self.look(path).await?.unsaved {
            return refused(why);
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
                return Ok(left_over(&aside));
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
        if let Some(reason) = registered.locks.get(&aside) {
            let detail = format!("{shown} is locked by someone else: {reason:?}");
            return Err(fail(OP, None, detail));
        }
        if !there {
            self.unregister_missing(&aside).await?;
            return Ok(Pending::Nothing);
        }
        if !present(&aside.join(".git")).await? {
            restore_link(&aside, &self.admin_dir(&aside).await?).await?;
        }
        match self.unsaved(&aside).await? {
            Some(why) => Ok(kept(&aside, why)),
            None => self.delete_clean(&aside).await,
        }
    }

    /// Git checks once more and is never forced; only a file written while it deletes can still be lost.
    async fn delete_clean(&self, aside: &Path) -> Result<Pending, GitError> {
        // Git's own check would otherwise follow a setting that hides untracked files.
        let args = ["-c", "status.showUntrackedFiles=all", "worktree", "remove"];
        let mut command = self.command(&self.repo_root, &args);
        command.arg(aside);
        let done = self
            .run_hookless_within(&self.repo_root, command, OP, &[], TREE_LIMITS)
            .await?;
        if done.code != 0 && self.registered().await?.at(aside).is_some() {
            return match self.unsaved(aside).await? {
                Some(why) => Ok(kept(aside, why)),
                None => Err(done.error(OP)),
            };
        }
        // Git forgets a folder that it could not delete whole; what is left may be newer than its check.
        match present(aside).await? {
            true => Ok(left_over(aside)),
            false => Ok(Pending::Nothing),
        }
    }

    /// Restores missing tracked files, then says why the worktree must stay; `None` when it is clean.
    async fn unsaved(&self, aside: &Path) -> Result<Option<String>, GitError> {
        let before = self.look(aside).await?;
        if before.missing.is_empty() {
            return Ok(before.unsaved);
        }
        let failed = self.restore(aside, &before.missing).await?;
        // A restored .gitignore can change the answer.
        let after = self.look(aside).await?;
        // A failed restore can leave half a file, which looks like an edit.
        if failed.is_some() || !after.missing.is_empty() {
            let shown = aside.display();
            let detail = format!(
                "{shown} stays there until its missing files can be restored: {}",
                failed.unwrap_or_else(|| "they went missing again".to_owned())
            );
            return Err(fail(OP, None, detail));
        }
        Ok(after.unsaved)
    }

    /// Git's own folder of the worktree at `aside`, found without the link that leads to it.
    async fn admin_dir(&self, aside: &Path) -> Result<PathBuf, GitError> {
        let shown = aside.display();
        let all = self.common_dir(&self.repo_root).await?.join("worktrees");
        let unread = |error: io::Error| {
            let detail = format!("cannot look for {shown} in {}: {error}", all.display());
            fail(OP, None, detail)
        };
        let mut listed = tokio::fs::read_dir(&all).await.map_err(unread)?;
        while let Some(entry) = listed.next_entry().await.map_err(unread)? {
            let admin = entry.path();
            let Ok(link) = tokio::fs::read_to_string(admin.join("gitdir")).await else {
                continue;
            };
            let link = admin.join(link.trim_end_matches(['\n', '\r']));
            if let Some(folder) = link.parent()
                && let Ok(real) = tokio::fs::canonicalize(folder).await
                && real == aside
            {
                return Ok(admin);
            }
        }
        let detail = format!("no folder in {} belongs to {shown}", all.display());
        Err(fail(OP, None, detail))
    }

    /// Writes missing files back from the index, never over an existing one; returns what git failed on.
    async fn restore(&self, aside: &Path, missing: &[u8]) -> Result<Option<String>, GitError> {
        const OP: &str = "checkout-index";
        let shown = aside.display();
        tracing::warn!(
            code = "checkout_files_missing",
            path = %shown,
            "tracked files are missing; they are restored from the index before anything else is decided"
        );
        let command = self.command_in(aside, &[OP, "-z", "--stdin"]);
        let done = exec(command, OP, missing, TREE_LIMITS).await?;
        if done.code == 0 {
            return Ok(None);
        }
        let error = done.error(OP).stderr;
        tracing::warn!(
            code = "checkout_restore_incomplete",
            path = %shown,
            %error,
            "not every missing file was restored; the worktree stays aside"
        );
        Ok(Some(error))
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

    async fn look(&self, worktree: &Path) -> Result<Found, GitError> {
        const OP: &str = "status";
        let shown = worktree.display().to_string();
        let detached = match self.checked(worktree).await? {
            Checked::Foreign(why) => return Err(fail(OP, None, why)),
            Checked::Ours(head) => head.branch.is_none(),
        };
        let args = [
            OP,
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--ignore-submodules=none",
        ];
        let status = self.run_in(worktree, OP, &args).await?.success(OP)?;
        #[cfg(any(test, feature = "test-support"))]
        self.changed_meanwhile();
        let mut found = sort_changes(&status, &shown);
        if detached {
            found.unsaved = Some(format!("{shown} has a detached HEAD"));
        }
        Ok(found)
    }
}
