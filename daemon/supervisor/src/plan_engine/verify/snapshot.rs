use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::git::{self, pinned_git};

pub(super) fn git_ok(dir: &Path, home: &Path, args: &[&OsStr]) -> bool {
    pinned_git(dir, home)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Resolves a full SHA to the same commit id, or `None`; replace refs never redirect it.
pub(super) fn resolve_commit(repo: &Path, home: &Path, rev: &str) -> Option<String> {
    let output = pinned_git(repo, home)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{commit}}"))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let sha = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && git::is_sha_pair(&sha, &sha)).then_some(sha)
}

/// A detached worktree at the attested head; removed (and pruned) on drop unless `kept`.
pub(super) struct Snapshot<'a> {
    pub(super) repo: &'a Path,
    pub(super) home: &'a Path,
    pub(super) dir: PathBuf,
    /// Set while a command may still write to it; recovery removes it once nothing does.
    pub(super) kept: Cell<bool>,
}

impl Snapshot<'_> {
    pub(super) fn add(&self, head: &str) -> io::Result<()> {
        if let Some(parent) = self.dir.parent() {
            fs::create_dir_all(parent)?;
        }
        let args: [&OsStr; 7] = [
            "-c".as_ref(),
            "core.hooksPath=/dev/null".as_ref(),
            "worktree".as_ref(),
            "add".as_ref(),
            "--detach".as_ref(),
            self.dir.as_os_str(),
            head.as_ref(),
        ];
        if git_ok(self.repo, self.home, &args) {
            Ok(())
        } else {
            Err(io::Error::other("git worktree add failed"))
        }
    }

    /// `rev-parse HEAD == head` and an empty `status --porcelain=v2 -z --untracked-files=all`.
    pub(super) fn pristine(&self, head: &str) -> bool {
        resolve_commit(&self.dir, self.home, "HEAD").as_deref() == Some(head)
            && status_is_clean(&self.dir, self.home)
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        if !self.kept.get() {
            remove_worktree(self.repo, self.home, &self.dir);
        }
    }
}

pub(super) fn remove_worktree(repo: &Path, home: &Path, dir: &Path) {
    let _ = git_ok(
        repo,
        home,
        &[
            "worktree".as_ref(),
            "remove".as_ref(),
            "--force".as_ref(),
            dir.as_os_str(),
        ],
    );
    let _ = git_ok(repo, home, &["worktree".as_ref(), "prune".as_ref()]);
    let _ = fs::remove_dir_all(dir);
}

/// Reads at most one byte of status output, so a heavily mutated tree costs nothing to reject.
fn status_is_clean(dir: &Path, home: &Path) -> bool {
    let Ok(mut child) = pinned_git(dir, home)
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut first = [0u8; 1];
    let empty = child
        .stdout
        .take()
        .is_some_and(|mut stdout| matches!(stdout.read(&mut first), Ok(0)));
    if !empty {
        let _ = child.kill();
    }
    child.wait().is_ok_and(|status| status.success()) && empty
}
