//! A real repository with worktrees, and a hook into [`RepoGit`] for changes that race with it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use super::RepoGit;

impl RepoGit {
    /// Lets `change` happen between the next look at a worktree's files and whatever git reads after it.
    pub(in crate::plan_engine::pipelining) fn after_status(
        &self,
        change: impl FnOnce() + Send + 'static,
    ) {
        *self.after_status.lock().expect("hook") = Some(Box::new(change));
    }

    pub(in crate::plan_engine::pipelining::git) fn changed_meanwhile(&self) {
        let change = self.after_status.lock().expect("hook").take();
        if let Some(change) = change {
            change();
        }
    }
}

/// A main checkout plus real `git worktree add` lanes, below a directory with spaces and non-ASCII letters.
pub(in crate::plan_engine::pipelining) struct Repo {
    dir: PathBuf,
    main: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    pub(in crate::plan_engine::pipelining) fn new() -> Self {
        let name = format!("akort pipelining é {}", uuid::Uuid::now_v7());
        let dir = fs::canonicalize(std::env::temp_dir())
            .expect("temp dir")
            .join(name);
        let main = dir.join("main");
        fs::create_dir_all(&main).expect("create repo");
        let repo = Self { dir, main };
        repo.git(&repo.main, &["init", "-q", "-b", "main"]);
        repo.commit(&repo.main, &[("a.txt", "one\ntwo\nthree\n")]);
        repo
    }

    pub(in crate::plan_engine::pipelining) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(in crate::plan_engine::pipelining) fn main(&self) -> &Path {
        &self.main
    }

    pub(in crate::plan_engine::pipelining) async fn open(&self) -> RepoGit {
        RepoGit::open(&self.main).await.expect("open repo")
    }

    pub(super) fn output(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        StdCommand::new("timeout")
            .args(["30", "git", "-C"])
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git")
    }

    pub(in crate::plan_engine::pipelining) fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.output(dir, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {stderr}");
        let stdout = String::from_utf8(output.stdout).expect("utf8");
        stdout.trim_end_matches('\n').to_owned()
    }

    pub(in crate::plan_engine::pipelining) fn tip(&self, rev: &str) -> String {
        self.git(&self.main, &["rev-parse", rev])
    }

    /// A new branch and worktree at `main`.
    pub(in crate::plan_engine::pipelining) fn worktree(&self, branch: &str) -> PathBuf {
        self.worktree_at(branch, "main")
    }

    pub(in crate::plan_engine::pipelining) fn worktree_at(
        &self,
        branch: &str,
        start: &str,
    ) -> PathBuf {
        let path = self.dir.join(format!("wt {branch}"));
        let shown = path.to_str().expect("utf8");
        let args = ["worktree", "add", "-q", "-b", branch, shown, start];
        self.git(&self.main, &args);
        path
    }

    pub(in crate::plan_engine::pipelining) fn commit(
        &self,
        dir: &Path,
        files: &[(&str, &str)],
    ) -> String {
        for (path, contents) in files {
            write(dir, path, contents);
        }
        self.git(dir, &["add", "-A"]);
        // Equal commits made within one second would share an id.
        let message = uuid::Uuid::now_v7().to_string();
        self.git(dir, &["commit", "-q", "--allow-empty", "-m", &message]);
        self.git(dir, &["rev-parse", "HEAD"])
    }
}

pub(super) fn write(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    fs::write(path, contents).expect("write file");
}
