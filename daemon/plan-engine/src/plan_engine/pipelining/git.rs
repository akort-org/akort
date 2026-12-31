//! Pinned git invocations of the reconciler against the bound repository.

mod advance;
#[doc(hidden)]
pub mod checkout;
mod exec;
mod parse;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::plan_engine::parse_adopt_status;
use crate::plan_engine::verify::TempHome;
pub(super) use advance::FastForward;
#[doc(hidden)]
pub use advance::Held;
use exec::{LIMITS, exec, fail};
#[doc(hidden)]
pub use parse::needs;
pub(super) use parse::short_branch;
use parse::{
    check_own_ref, check_revs, conflict_path, fields, require_minimum, text, worktree_entries,
};

/// Below `MAX_ADOPT_DIRTY_PATHS`, so a very dirty tree is still listed exactly.
const STATUS_CHUNK: usize = 1024;

#[doc(hidden)]
pub struct RepoGit {
    repo_root: PathBuf,
    home: TempHome,
    /// Runs once, right after the next `dirty` has looked at the worktree.
    #[cfg(any(test, feature = "test-support"))]
    after_status: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct GitError {
    pub op: &'static str,
    pub code: Option<i32>,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merge {
    Clean {
        tree: String,
    },
    /// `paths` lists every conflicting path by its real name.
    Conflict {
        tree: String,
        paths: Vec<String>,
        /// Git made up a file name in `tree`, as it does when a file meets a directory.
        generated: bool,
    },
}

/// `branch` is the short name; `None` when HEAD is detached.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
}

/// What a worktree has checked out; `branch` is the short name, `None` when HEAD is detached.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Head {
    pub branch: Option<String>,
    pub tip: Option<String>,
}

impl RepoGit {
    /// Refuses git below the minimum version.
    #[doc(hidden)]
    pub async fn open(repo_root: &Path) -> Result<Self, GitError> {
        const OP: &str = "version";
        let home = TempHome::new()
            .map_err(|error| fail(OP, None, format!("cannot create a git home: {error}")))?;
        let git = Self {
            repo_root: repo_root.to_owned(),
            home,
            #[cfg(any(test, feature = "test-support"))]
            after_status: std::sync::Mutex::new(None),
        };
        let version = git.run(OP, &[OP]).await?.success(OP)?;
        require_minimum(&String::from_utf8_lossy(&version))?;
        Ok(git)
    }

    /// `None` when `rev` names no commit in this repository.
    #[doc(hidden)]
    pub async fn commit(&self, rev: &str) -> Result<Option<String>, GitError> {
        const OP: &str = "rev-parse";
        check_revs(OP, &[rev])?;
        let spec = format!("{rev}^{{commit}}");
        let done = self.run(OP, &[OP, "--verify", "--quiet", &spec]).await?;
        match done.code {
            0 => Ok(Some(text(OP, done.stdout.trim_ascii())?)),
            1 => Ok(None),
            _ => Err(done.error(OP)),
        }
    }

    pub(super) async fn contains(
        &self,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, GitError> {
        const OP: &str = "merge-base";
        check_revs(OP, &[ancestor, descendant])?;
        let args = [OP, "--is-ancestor", ancestor, descendant];
        let done = self.run(OP, &args).await?;
        match done.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(done.error(OP)),
        }
    }

    pub(super) async fn merge_bases(&self, a: &str, b: &str) -> Result<Vec<String>, GitError> {
        const OP: &str = "merge-base";
        check_revs(OP, &[a, b])?;
        let done = self.run(OP, &[OP, "--all", a, b]).await?;
        match done.code {
            0 => Ok(text(OP, &done.stdout)?.lines().map(str::to_owned).collect()),
            1 if done.stdout.is_empty() => Ok(Vec::new()),
            _ => Err(done.error(OP)),
        }
    }

    /// Merges on objects only; `a` and `b` must be full commit ids so conflict paths can be mapped back.
    pub(super) async fn merge_tree(&self, base: &str, a: &str, b: &str) -> Result<Merge, GitError> {
        const OP: &str = "merge-tree";
        check_revs(OP, &[base, a, b])?;
        let base = format!("--merge-base={base}");
        let args = [
            OP,
            "--write-tree",
            &base,
            "-z",
            "--name-only",
            "--no-messages",
            a,
            b,
        ];
        let done = self.run(OP, &args).await?;
        if !matches!(done.code, 0 | 1) {
            return Err(done.error(OP));
        }
        let mut listed = fields(OP, &done.stdout)?.into_iter();
        let tree = listed.next();
        let mut generated = false;
        let mut paths = BTreeSet::new();
        for listed in listed {
            let path = conflict_path(&listed, [a, b]);
            generated |= path != listed;
            paths.insert(path.to_owned());
        }
        match (done.code, tree) {
            (0, Some(tree)) => Ok(Merge::Clean { tree }),
            (1, Some(tree)) if !paths.is_empty() => Ok(Merge::Conflict {
                tree,
                paths: paths.into_iter().collect(),
                generated,
            }),
            _ => Err(done.error(OP)),
        }
    }

    /// `fixed_date` makes equal inputs give an equal commit id.
    pub(super) async fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        fixed_date: bool,
    ) -> Result<String, GitError> {
        const OP: &str = "commit-tree";
        check_revs(OP, &[tree])?;
        check_revs(OP, parents)?;
        let mut args = vec!["-c", "i18n.commitEncoding=UTF-8", OP, tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        let mut command = self.command(&self.repo_root, &args);
        for role in ["AUTHOR", "COMMITTER"] {
            command
                .env(format!("GIT_{role}_NAME"), "akortd")
                .env(format!("GIT_{role}_EMAIL"), "akortd@localhost");
            if fixed_date {
                command.env(format!("GIT_{role}_DATE"), "@0 +0000");
            }
        }
        let done = exec(command, OP, &[], LIMITS).await?;
        text(OP, done.success(OP)?.trim_ascii())
    }

    #[doc(hidden)]
    pub async fn worktrees(&self) -> Result<Vec<WorktreeEntry>, GitError> {
        const OP: &str = "worktree list";
        let args = ["worktree", "list", "--porcelain", "-z"];
        worktree_entries(OP, &self.run(OP, &args).await?.success(OP)?)
    }

    /// The object store and refs `dir` works on, which all worktrees of one repository share.
    async fn common_dir(&self, dir: &Path) -> Result<PathBuf, GitError> {
        const OP: &str = "rev-parse --git-common-dir";
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let found = text(OP, &self.run_in(dir, OP, &args).await?.success(OP)?)?;
        let found = found.strip_suffix('\n').unwrap_or(&found);
        tokio::fs::canonicalize(found)
            .await
            .map_err(|error| fail(OP, None, format!("{found}: {error}")))
    }

    /// Whether `worktree` is a checkout of the bound repository and not of a clone that took its path.
    pub(super) async fn owns(&self, worktree: &Path) -> Result<bool, GitError> {
        Ok(self.common_dir(worktree).await? == self.common_dir(&self.repo_root).await?)
    }

    /// Read in `worktree` itself; `None` when it belongs to another repository.
    pub(super) async fn head(&self, worktree: &Path) -> Result<Option<Head>, GitError> {
        const OP: &str = "rev-parse";
        if !self.owns(worktree).await? {
            return Ok(None);
        }
        let branch = self.head_branch(worktree).await?;
        let args = [OP, "--verify", "--quiet", "HEAD^{commit}"];
        let done = self.run_in(worktree, OP, &args).await?;
        let tip = match done.code {
            0 => Some(text(OP, done.stdout.trim_ascii())?),
            1 => None,
            _ => return Err(done.error(OP)),
        };
        Ok(Some(Head { branch, tip }))
    }

    /// The short name of the checked-out branch; `None` when HEAD is detached.
    pub(super) async fn head_branch(&self, worktree: &Path) -> Result<Option<String>, GitError> {
        const OP: &str = "symbolic-ref";
        let done = self.run_in(worktree, OP, &[OP, "--quiet", "HEAD"]).await?;
        match done.code {
            0 => {
                let name = text(OP, done.stdout.trim_ascii())?;
                Ok(Some(short_branch(&name).to_owned()))
            }
            1 => Ok(None),
            _ => Err(done.error(OP)),
        }
    }

    /// Staged, unstaged, unmerged and untracked paths; ignored files are not listed.
    pub(super) async fn dirty(&self, worktree: &Path) -> Result<Vec<String>, GitError> {
        const OP: &str = "status";
        // Without renames every record is exactly one field, so the stream can be split anywhere.
        let args = [
            OP,
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ];
        let status = self.run_in(worktree, OP, &args).await?.success(OP)?;
        let records: Vec<&[u8]> = status
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
            .collect();
        let mut paths = BTreeSet::new();
        for chunk in records.chunks(STATUS_CHUNK) {
            let parsed = parse_adopt_status(&chunk.join(&0))
                .map_err(|_| fail(OP, None, "git status listed a path that is not UTF-8"))?;
            paths.extend(parsed);
        }
        #[cfg(any(test, feature = "test-support"))]
        self.changed_meanwhile();
        Ok(paths.into_iter().collect())
    }

    async fn changed(
        &self,
        worktree: &Path,
        filter: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<String>, GitError> {
        const OP: &str = "diff-tree";
        check_revs(OP, &[from, to])?;
        let args = [
            OP,
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--no-relative",
            filter,
            from,
            to,
        ];
        fields(OP, &self.run_in(worktree, OP, &args).await?.success(OP)?)
    }

    /// Paths written by moving `from` to `to` that name a content filter in the worktree or in `to`.
    pub(super) async fn filtered_paths(
        &self,
        worktree: &Path,
        from: &str,
        to: &str,
    ) -> Result<Vec<String>, GitError> {
        const OP: &str = "check-attr";
        let written = self
            .changed(worktree, "--diff-filter=d", from, to)
            .await?
            .join("\0");
        let mut filtered = BTreeSet::new();
        if written.is_empty() {
            return Ok(Vec::new());
        }
        let source = format!("--source={to}");
        for source in [None, Some(source.as_str())] {
            let mut args = vec![OP];
            args.extend(source);
            args.extend(["-z", "--stdin", "filter"]);
            let command = self.command_in(worktree, &args);
            let done = exec(command, OP, written.as_bytes(), LIMITS).await?;
            for record in fields(OP, &done.success(OP)?)?.chunks(3) {
                let [path, _, value] = record else {
                    return Err(fail(OP, None, "git check-attr printed a partial record"));
                };
                if !matches!(value.as_str(), "unspecified" | "unset") {
                    filtered.insert(path.clone());
                }
            }
        }
        Ok(filtered.into_iter().collect())
    }

    /// Points `name`, a full ref under `refs/akort/`, at `sha` so gc keeps it.
    #[doc(hidden)]
    pub async fn keep_ref(&self, name: &str, sha: &str) -> Result<(), GitError> {
        const OP: &str = "update-ref";
        check_own_ref(OP, name)?;
        check_revs(OP, &[sha])?;
        let command = self.command(&self.repo_root, &[OP, "--no-deref", "--", name, sha]);
        let done = self.run_hookless(&self.repo_root, command, OP, &[]).await?;
        done.success(OP).map(drop)
    }

    /// Deletes every ref below `prefix` that `keep` does not list by its full name.
    #[doc(hidden)]
    pub async fn prune_refs(&self, prefix: &str, keep: &BTreeSet<String>) -> Result<(), GitError> {
        const LIST: &str = "for-each-ref";
        const OP: &str = "update-ref";
        check_own_ref(OP, prefix)?;
        let pattern = prefix.trim_end_matches('/');
        let args = [LIST, "--format=%(objectname) %(refname)", pattern];
        let listed = self.run(LIST, &args).await?.success(LIST)?;
        let mut deletes = String::new();
        for line in text(LIST, &listed)?.lines() {
            let (sha, name) = line
                .split_once(' ')
                .ok_or_else(|| fail(LIST, None, format!("unexpected line {line:?}")))?;
            if !keep.contains(name) {
                deletes.push_str(&format!("delete {name}\0{sha}\0"));
            }
        }
        if deletes.is_empty() {
            return Ok(());
        }
        let command = self.command(&self.repo_root, &[OP, "--no-deref", "--stdin", "-z"]);
        let done = self
            .run_hookless(&self.repo_root, command, OP, deletes.as_bytes())
            .await?;
        done.success(OP).map(drop)
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;
