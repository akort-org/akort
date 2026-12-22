//! Moves a worktree forward, and reads what it is like right before anything relies on it.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use super::exec::{LIMITS, exec, fail};
use super::parse::{COLLISION, DIRTY, FOREIGN, check_revs, fields};
use super::{GitError, Head, RepoGit};

/// How a worktree stands to the checkout a plan was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::plan_engine::pipelining) enum Held {
    Still,
    /// Another branch or commit is checked out.
    Left,
    /// Another repository took the path.
    Foreign,
    InTheWay {
        paths: Vec<String>,
        why: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::plan_engine::pipelining) enum FastForward {
    Moved,
    /// The worktree is no longer where the move starts; nothing was changed.
    Left,
    Refused {
        paths: Vec<String>,
        stderr: String,
    },
}

impl RepoGit {
    /// Untracked and ignored paths standing where the files that `to` adds must go.
    async fn collisions(&self, worktree: &Path, to: &str) -> Result<Vec<String>, GitError> {
        const OP: &str = "ls-files";
        let added = self
            .changed(worktree, "--diff-filter=A", "HEAD", to)
            .await?;
        let removed: BTreeSet<String> = self
            .changed(worktree, "--diff-filter=D", "HEAD", to)
            .await?
            .into_iter()
            .collect();
        let mut found = BTreeSet::new();
        for path in &added {
            let parents = path.match_indices('/').map(|(at, _)| at);
            for end in parents.chain([path.len()]) {
                let part = &path[..end];
                let kind = match tokio::fs::symlink_metadata(worktree.join(part)).await {
                    Ok(meta) => meta.file_type(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(fail(OP, None, format!("{part}: {error}"))),
                };
                if !kind.is_dir() {
                    if !removed.contains(part) {
                        found.insert(part.to_owned());
                    }
                    break;
                }
                if end == path.len() {
                    let args = ["--literal-pathspecs", OP, "-z", "--others", "--", part];
                    let inside = self.run_in(worktree, OP, &args).await?.success(OP)?;
                    found.extend(fields(OP, &inside)?);
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    /// Everything in the worktree that a commit does not hold, or that a move to `to` would hit.
    async fn in_the_way(
        &self,
        worktree: &Path,
        to: Option<&str>,
    ) -> Result<Option<(Vec<String>, &'static str)>, GitError> {
        if let Some(to) = to {
            let colliding = self.collisions(worktree, to).await?;
            if !colliding.is_empty() {
                return Ok(Some((colliding, COLLISION)));
            }
        }
        let dirty = self.dirty(worktree).await?;
        Ok((!dirty.is_empty()).then_some((dirty, DIRTY)))
    }

    /// The one check before a step that cannot be undone: the slow look at the files first, HEAD last.
    pub(in crate::plan_engine::pipelining) async fn held(
        &self,
        worktree: &Path,
        at: &Head,
        to: Option<&str>,
    ) -> Result<Held, GitError> {
        let in_the_way = self.in_the_way(worktree, to).await;
        Ok(match self.head(worktree).await? {
            None => Held::Foreign,
            Some(head) if head != *at => Held::Left,
            Some(_) => match in_the_way? {
                Some((paths, why)) => Held::InTheWay { paths, why },
                None => Held::Still,
            },
        })
    }

    /// Moves a clean worktree and its branch forward from `at` to `to`, or refuses and changes nothing.
    pub(in crate::plan_engine::pipelining) async fn fast_forward(
        &self,
        worktree: &Path,
        at: &Head,
        to: &str,
    ) -> Result<FastForward, GitError> {
        const OP: &str = "merge";
        check_revs(OP, &[to])?;
        let args = [
            OP,
            "--ff-only",
            "--no-squash",
            "--no-overwrite-ignore",
            "--no-autostash",
            "--no-verify-signatures",
            "-q",
            to,
        ];
        let command = self.command_in(worktree, &args);
        let command = self.without_hooks(worktree, command).await?;
        // Computed rather than read from git's message, which git cuts at 4096 bytes.
        let refused = |paths, why: &str| {
            Ok(FastForward::Refused {
                paths,
                stderr: why.to_owned(),
            })
        };
        match self.held(worktree, at, Some(to)).await? {
            Held::Still => {}
            Held::Left => return Ok(FastForward::Left),
            Held::Foreign => return refused(Vec::new(), FOREIGN),
            Held::InTheWay { paths, why } => return refused(paths, why),
        }
        let done = exec(command, OP, &[], LIMITS).await?;
        if done.code == 0 {
            return Ok(FastForward::Moved);
        }
        let mut stderr = done.error(OP).stderr;
        let paths = match self.in_the_way(worktree, Some(to)).await {
            Ok(Some((paths, _))) => paths,
            // Such as an edit hidden by skip-worktree, which only git's own message names.
            Ok(None) => stderr
                .lines()
                .filter_map(|line| line.strip_prefix('\t'))
                .map(str::to_owned)
                .collect(),
            Err(error) => {
                stderr.push_str(&format!("\nakortd: paths unavailable: {}", error.stderr));
                Vec::new()
            }
        };
        Ok(FastForward::Refused { paths, stderr })
    }
}
