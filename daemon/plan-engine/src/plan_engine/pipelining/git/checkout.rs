//! Worktrees that belong to agents: created, checked and removed without touching anything else.

mod removal;

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use self::removal::Pending;
use super::exec::{LIMITS, Limits, exec, fail};
use super::parse::{check_revs, text, worktree_entries};
use super::{GitError, Head, RepoGit, WorktreeEntry};
use crate::plan_engine::resolve_validated_git_dirs;

/// Writing or deleting a whole tree takes minutes in a large repository.
const TREE_LIMITS: Limits = Limits {
    time: Duration::from_secs(300),
    output: LIMITS.output,
};
const HEADS: &str = "refs/heads/";
const OWN_BRANCHES: &str = "akort/";
/// Git locks a worktree with this reason until its creation has finished.
const INITIALIZING: &str = "initializing";

/// `branch` is the short name; `None` when HEAD is detached.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Base {
    pub sha: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub struct CheckoutSpec<'a> {
    pub path: &'a Path,
    pub branch: &'a str,
    pub base_sha: &'a str,
    /// The branch's tip when the checkout was last removed.
    pub tip_sha: Option<&'a str>,
    pub was_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum Inspection {
    Removable { tip: String },
    Keep { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum Removal {
    Removed,
    Refused { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct Notes {
    pub submodules: bool,
    pub filters: bool,
}

/// What stands at a path that should hold a worktree of the bound repository.
enum Checked {
    Ours(Head),
    Foreign(String),
}

struct Registered {
    entries: Vec<WorktreeEntry>,
    /// Reasons of locked worktrees; empty when none was given.
    locks: BTreeMap<PathBuf, String>,
}

impl Registered {
    fn at(&self, path: &Path) -> Option<&WorktreeEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }
}

fn full_name(branch: &str) -> String {
    format!("{HEADS}{branch}")
}

fn locks(listed: &[u8]) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut path = None;
    for field in listed.split(|byte| *byte == 0) {
        let field = String::from_utf8_lossy(field);
        if let Some(value) = field.strip_prefix("worktree ") {
            path = Some(PathBuf::from(value));
        } else if let Some(reason) = field.strip_prefix("locked")
            && let Some(path) = path.take()
        {
            found.insert(path, reason.trim().to_owned());
        }
    }
    found
}

/// Whether anything is at `path`, a dangling link included.
async fn present(path: &Path) -> Result<bool, GitError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(fail(
            "worktree check",
            None,
            format!("cannot look at {}: {error}", path.display()),
        )),
    }
}

/// Refuses a path that git would register under another name than the recorded one.
async fn check_target(op: &'static str, path: &Path) -> Result<(), GitError> {
    let plain = path
        .components()
        .all(|part| !matches!(part, Component::ParentDir | Component::CurDir));
    if !path.is_absolute() || !plain {
        let detail = format!("{} is not a plain absolute path", path.display());
        return Err(fail(op, None, detail));
    }
    for parent in path.ancestors().skip(1) {
        match tokio::fs::canonicalize(parent).await {
            Ok(real) if real == parent => return Ok(()),
            Ok(real) => {
                let detail = format!(
                    "cannot create worktree {}: {} is a link to {}",
                    path.display(),
                    parent.display(),
                    real.display()
                );
                return Err(fail(op, None, detail));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                let detail = format!("cannot look at {}: {error}", parent.display());
                return Err(fail(op, None, detail));
            }
        }
    }
    Ok(())
}

/// Why `path` is not a worktree registered in `bound`; `None` when it is one.
fn foreign(path: &Path, bound: &Path) -> Option<String> {
    let shown = path.display();
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(error) => return Some(format!("{shown} cannot be opened: {error}")),
    };
    if real != path {
        return Some(format!("{shown} leads to {}", real.display()));
    }
    let bound = match std::fs::canonicalize(bound) {
        Ok(bound) => bound,
        Err(error) => {
            let bound = bound.display();
            return Some(format!("repository {bound} cannot be opened: {error}"));
        }
    };
    resolve_validated_git_dirs(path, Some(&bound))
        .is_err()
        .then(|| {
            format!(
                "{shown} is not a registered worktree of repository {}",
                bound.display()
            )
        })
}

fn shown_head(branch: Option<&str>) -> String {
    branch.map_or_else(
        || "a detached HEAD".to_owned(),
        |name| format!("branch {name}"),
    )
}

impl RepoGit {
    /// Top level of the repository around `dir`.
    #[doc(hidden)]
    pub async fn top_level(dir: &Path) -> Result<PathBuf, GitError> {
        Self::open(dir).await?.top_of(dir).await
    }

    async fn top_of(&self, dir: &Path) -> Result<PathBuf, GitError> {
        const OP: &str = "rev-parse --show-toplevel";
        let args = ["rev-parse", "--path-format=absolute", "--show-toplevel"];
        let done = exec(self.command(dir, &args), OP, &[], LIMITS).await?;
        let found = text(OP, &done.success(OP)?)?;
        let found = found.strip_suffix('\n').unwrap_or(&found);
        tokio::fs::canonicalize(found)
            .await
            .map_err(|error| fail(OP, None, format!("{found}: {error}")))
    }

    /// HEAD of `dir`, which must belong to this repository; an error names an unborn HEAD.
    #[doc(hidden)]
    pub async fn resolve_base(&self, dir: &Path) -> Result<Base, GitError> {
        const OP: &str = "rev-parse HEAD";
        let top = self.top_of(dir).await?;
        let shown = dir.display();
        let Some(Head { branch, tip }) = self.head(&top).await? else {
            let bound = self.repo_root.display();
            let detail = format!("{shown} does not belong to repository {bound}");
            return Err(fail(OP, None, detail));
        };
        match tip {
            Some(sha) => Ok(Base { sha, branch }),
            None => {
                let head = shown_head(branch.as_deref());
                let detail = format!("{shown} has no commit yet on {head}");
                Err(fail(OP, None, detail))
            }
        }
    }

    /// Creates the worktree or finishes an interrupted creation; safe to repeat.
    #[doc(hidden)]
    pub async fn create_checkout(&self, spec: &CheckoutSpec<'_>) -> Result<(), GitError> {
        const OP: &str = "worktree add";
        let CheckoutSpec { path, branch, .. } = *spec;
        let shown = path.display();
        let refuse = |why: String| {
            let detail = format!("cannot create worktree {shown} on branch {branch}: {why}");
            Err(fail(OP, None, detail))
        };
        self.check_own_branch(branch).await?;
        check_target(OP, path).await?;
        if let Pending::Unsaved(why) = self.finish_removal(path).await? {
            return refuse(format!("an earlier removal is unfinished: {why}"));
        }
        let mut registered = self.registered().await?;
        if registered.locks.get(path).map(String::as_str) == Some(INITIALIZING) {
            tracing::warn!(
                code = "checkout_creation_interrupted",
                path = %shown,
                branch,
                "an unfinished worktree is removed and created again"
            );
            self.discard_unfinished(path).await?;
            registered = self.registered().await?;
        }
        let ours = registered.at(path);
        match (ours, present(path).await?) {
            (Some(_), true) => return self.verify_checkout(path, branch).await,
            (None, true) => {
                return refuse("something that is not its worktree is already there".to_owned());
            }
            (_, false) => {}
        }
        // `--force` below would check a branch out twice.
        let elsewhere = registered
            .entries
            .iter()
            .find(|entry| entry.path != path && entry.branch.as_deref() == Some(branch));
        if let Some(entry) = elsewhere {
            let other = entry.path.display();
            return refuse(format!("the branch is checked out in {other}"));
        }
        if let Some(entry) = ours
            && entry.branch.as_deref() != Some(branch)
        {
            tracing::warn!(
                code = "checkout_head_replaced",
                path = %shown,
                branch,
                head = %entry.head,
                "a deleted worktree was not on its recorded branch"
            );
        }
        let start = match self.branch_tip(branch).await? {
            Some(tip) => {
                let known = spec.was_ready
                    || tip == spec.base_sha
                    || spec.tip_sha == Some(tip.as_str())
                    || ours.is_some_and(|entry| entry.branch.as_deref() == Some(branch));
                if !known {
                    let base = spec.base_sha;
                    return refuse(format!(
                        "the branch already exists at commit {tip}, not at {base}, so it belongs to someone else"
                    ));
                }
                None
            }
            None => match (spec.tip_sha, spec.was_ready) {
                (Some(tip), _) => Some(tip),
                (None, true) => return refuse("someone deleted the branch".to_owned()),
                (None, false) => Some(spec.base_sha),
            },
        };
        if let Some(sha) = start
            && self.commit(sha).await?.as_deref() != Some(sha)
        {
            return refuse(format!("{sha:?} is not a commit of the repository"));
        }
        let mut command = self.command(&self.repo_root, &["worktree", "add", "--quiet"]);
        if ours.is_some() {
            command.arg("--force");
        }
        match start {
            Some(sha) => command.args(["-b", branch]).arg(path).arg(sha),
            None => command.arg(path).arg(branch),
        };
        let done = self
            .run_hookless_within(&self.repo_root, command, OP, &[], TREE_LIMITS)
            .await;
        match done.and_then(|done| done.success(OP)) {
            Ok(_) => Ok(()),
            Err(GitError { code, stderr, .. }) => {
                let detail = format!("cannot create worktree {shown} on branch {branch}: {stderr}");
                Err(fail(OP, code, detail))
            }
        }
    }

    /// Fails unless `path` is a worktree of this repository, under its real name and on `branch`.
    #[doc(hidden)]
    pub async fn verify_checkout(&self, path: &Path, branch: &str) -> Result<(), GitError> {
        const OP: &str = "worktree check";
        let head = match self.checked(path).await? {
            Checked::Ours(head) => head,
            Checked::Foreign(why) => {
                let detail = format!("cannot use the worktree of branch {branch}: {why}");
                return Err(fail(OP, None, detail));
            }
        };
        if head.branch.as_deref() == Some(branch) {
            return Ok(());
        }
        let shown = path.display();
        let found = shown_head(head.branch.as_deref());
        let detail = format!("worktree {shown} is on {found}, not on branch {branch}");
        Err(fail(OP, None, detail))
    }

    /// Branch checked out in an adopted worktree that passes the same check; an error when detached.
    #[doc(hidden)]
    pub async fn adopted_branch(&self, path: &Path) -> Result<String, GitError> {
        const OP: &str = "worktree check";
        let why = match self.checked(path).await? {
            Checked::Ours(Head {
                branch: Some(branch),
                ..
            }) => return Ok(branch),
            Checked::Ours(_) => format!("{} has a detached HEAD", path.display()),
            Checked::Foreign(why) => why,
        };
        Err(fail(OP, None, format!("cannot adopt the worktree: {why}")))
    }

    /// Read-only: verified, clean, HEAD on `branch`, and merged.
    #[doc(hidden)]
    pub async fn inspect_checkout(
        &self,
        path: &Path,
        branch: &str,
        base_sha: &str,
        base_branch: Option<&str>,
    ) -> Result<Inspection, GitError> {
        let keep = |reason: String| Ok(Inspection::Keep { reason });
        let shown = path.display();
        let tip = if present(path).await? {
            if let Checked::Foreign(why) = self.checked(path).await? {
                return keep(why);
            }
            if !self.dirty(path).await?.is_empty() {
                return keep(format!("{shown} has uncommitted or untracked files"));
            }
            // Read last, so a commit made during the slow look at the files counts.
            let Some(head) = self.head(path).await? else {
                return keep(format!("{shown} now belongs to another repository"));
            };
            if head.branch.as_deref() != Some(branch) {
                let found = shown_head(head.branch.as_deref());
                return keep(format!("{shown} is on {found}, not on branch {branch}"));
            }
            match head.tip {
                Some(tip) => tip,
                None => return keep(format!("branch {branch} has no commit")),
            }
        } else {
            match self.branch_tip(branch).await? {
                Some(tip) => tip,
                None => {
                    return keep(format!("{shown} and its branch {branch} are both gone"));
                }
            }
        };
        Ok(
            match self.unmerged(&tip, branch, base_sha, base_branch).await? {
                Some(reason) => Inspection::Keep { reason },
                None => Inspection::Removable { tip },
            },
        )
    }

    /// Deletes `branch` if it is still at `tip`; false when it stays. Already gone counts as deleted.
    #[doc(hidden)]
    pub async fn delete_checkout_branch(&self, branch: &str, tip: &str) -> Result<bool, GitError> {
        const OP: &str = "update-ref";
        self.check_own_branch(branch).await?;
        check_revs(OP, &[tip])?;
        match self.branch_tip(branch).await? {
            None => return Ok(true),
            Some(now) if now != tip => return Ok(false),
            Some(_) => {}
        }
        for entry in self.registered().await?.entries {
            if entry.branch.as_deref() == Some(branch) && present(&entry.path).await? {
                tracing::warn!(
                    code = "checkout_branch_in_use",
                    branch,
                    path = %entry.path.display(),
                    "the branch stays because a worktree has it checked out"
                );
                return Ok(false);
            }
        }
        let name = full_name(branch);
        let command = self.command(&self.repo_root, &[OP, "--no-deref", "-d", &name, tip]);
        let done = self.run_hookless(&self.repo_root, command, OP, &[]).await?;
        if done.code == 0 {
            return Ok(true);
        }
        match self.branch_tip(branch).await? {
            None => Ok(true),
            Some(now) if now != tip => Ok(false),
            Some(_) => {
                let GitError { code, stderr, .. } = done.error(OP);
                let detail = format!("cannot delete branch {branch}: {stderr}");
                Err(fail(OP, code, detail))
            }
        }
    }

    /// Every branch by its full ref name, plus "HEAD" of the bound repository unless it is unborn.
    #[doc(hidden)]
    pub async fn branch_tips(&self) -> Result<BTreeMap<String, String>, GitError> {
        let mut tips = self.refs(HEADS).await?;
        if let Some(head) = self.commit("HEAD").await? {
            tips.insert("HEAD".to_owned(), head);
        }
        Ok(tips)
    }

    #[doc(hidden)]
    pub async fn checkout_notes(&self, path: &Path) -> Result<Notes, GitError> {
        const OP: &str = "ls-files";
        // One letter per file keeps the output of a large repository below the limit.
        let args = [
            OP,
            "--format=x",
            "--",
            ":(exclude,attr:!filter)",
            ":(exclude,attr:-filter)",
        ];
        let filtered = self.run_in(path, OP, &args).await?.success(OP)?;
        Ok(Notes {
            submodules: present(&path.join(".gitmodules")).await?,
            filters: !filtered.is_empty(),
        })
    }

    /// Uncommitted and untracked files of the whole worktree around `dir`.
    #[doc(hidden)]
    pub async fn uncommitted(&self, dir: &Path) -> Result<usize, GitError> {
        let top = self.top_of(dir).await?;
        Ok(self.dirty(&top).await?.len())
    }

    async fn registered(&self) -> Result<Registered, GitError> {
        const OP: &str = "worktree list";
        let args = ["worktree", "list", "--porcelain", "-z"];
        let listed = self.run(OP, &args).await?.success(OP)?;
        Ok(Registered {
            entries: worktree_entries(OP, &listed)?,
            locks: locks(&listed),
        })
    }

    /// Only for a worktree that git still marks as initializing: no agent has worked in it.
    async fn discard_unfinished(&self, path: &Path) -> Result<(), GitError> {
        const OP: &str = "worktree remove";
        let mut command = self.command(&self.repo_root, &["worktree", "remove", "-f", "-f"]);
        command.arg(path);
        let done = self
            .run_hookless_within(&self.repo_root, command, OP, &[], TREE_LIMITS)
            .await?;
        if done.code == 0 {
            return Ok(());
        }
        let GitError { code, stderr, .. } = done.error(OP);
        let shown = path.display();
        let detail = format!("cannot remove the unfinished worktree {shown}: {stderr}");
        Err(fail(OP, code, detail))
    }

    async fn checked(&self, path: &Path) -> Result<Checked, GitError> {
        const OP: &str = "worktree check";
        let (folder, bound) = (path.to_owned(), self.repo_root.clone());
        let refused = tokio::task::spawn_blocking(move || foreign(&folder, &bound))
            .await
            .map_err(|error| fail(OP, None, format!("the check did not finish: {error}")))?;
        if let Some(why) = refused {
            return Ok(Checked::Foreign(why));
        }
        Ok(match self.head(path).await? {
            Some(head) => Checked::Ours(head),
            None => Checked::Foreign(format!("{} is in another repository", path.display())),
        })
    }

    /// Why commits of `tip` would be lost with `branch`; `None` when it is merged.
    async fn unmerged(
        &self,
        tip: &str,
        branch: &str,
        base_sha: &str,
        base_branch: Option<&str>,
    ) -> Result<Option<String>, GitError> {
        if tip == base_sha {
            return Ok(None);
        }
        // A branch cannot prove its own merge.
        let source = match base_branch {
            Some(name) if name != branch => self.branch_tip(name).await?,
            _ => None,
        };
        if let Some(source) = &source
            && self.contains(tip, source).await?
        {
            return Ok(None);
        }
        if let Some(Head {
            branch: on,
            tip: Some(head),
        }) = self.head(&self.repo_root).await?
            && on.as_deref() != Some(branch)
            && self.contains(tip, &head).await?
        {
            return Ok(None);
        }
        Ok(Some(match (base_branch, source) {
            (Some(name), Some(_)) => format!(
                "branch {branch} has commits that are neither in branch {name} nor in the project's HEAD"
            ),
            (Some(name), None) => format!(
                "branch {branch} has commits that are not in the project's HEAD, and its source branch {name} is gone"
            ),
            (None, _) => format!(
                "branch {branch} has commits that are not in the project's HEAD, and its source branch is gone: it was created from a detached HEAD"
            ),
        }))
    }

    /// Commit of exactly `refs/heads/<branch>`; `rev-parse` would also find a tag of that name.
    async fn branch_tip(&self, branch: &str) -> Result<Option<String>, GitError> {
        let name = full_name(branch);
        Ok(self.refs(&name).await?.remove(&name))
    }

    async fn refs(&self, pattern: &str) -> Result<BTreeMap<String, String>, GitError> {
        const OP: &str = "for-each-ref";
        let args = [OP, "--format=%(objectname) %(refname)", pattern];
        let listed = self.run(OP, &args).await?.success(OP)?;
        text(OP, &listed)?
            .lines()
            .map(|line| {
                line.split_once(' ')
                    .map(|(sha, name)| (name.to_owned(), sha.to_owned()))
                    .ok_or_else(|| fail(OP, None, format!("unexpected line {line:?}")))
            })
            .collect()
    }

    async fn check_own_branch(&self, branch: &str) -> Result<(), GitError> {
        const OP: &str = "check-ref-format";
        if !branch.starts_with(OWN_BRANCHES) {
            let detail = format!("branch {branch:?} is not below {OWN_BRANCHES}");
            return Err(fail(OP, None, detail));
        }
        let done = self.run(OP, &[OP, &full_name(branch)]).await?;
        match done.code {
            0 => Ok(()),
            code => {
                let detail = format!("{branch:?} is not a valid branch name");
                Err(fail(OP, Some(code), detail))
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "checkout_tests.rs"]
mod tests;
