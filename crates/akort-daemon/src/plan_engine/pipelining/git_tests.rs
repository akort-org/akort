use std::collections::BTreeMap;
use std::fs;
use std::process::Command as StdCommand;
use std::time::Duration;

use super::exec::Limits;
use super::*;
use crate::plan_engine::pipelining::{MAX_PATHS, NeedsReconcile, ReconcileReason};

#[path = "git/move_tests.rs"]
mod moves;

const ODD_PATH: &str = "d ir/new\nline é.txt";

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

    fn output(&self, dir: &Path, args: &[&str]) -> std::process::Output {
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

    /// HEAD, its commit, the index bytes and every file outside `.git`, ignored ones included.
    fn snapshot(&self, dir: &Path) -> Snapshot {
        let git_dir = self.git(dir, &["rev-parse", "--absolute-git-dir"]);
        let mut files = BTreeMap::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(next) = pending.pop() {
            for entry in fs::read_dir(next).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let contents = fs::read(&path).expect("read file");
                    files.insert(path, contents);
                }
            }
        }
        Snapshot {
            head: fs::read(Path::new(&git_dir).join("HEAD")).expect("HEAD"),
            tip: self.git(dir, &["rev-parse", "HEAD"]),
            index: fs::read(Path::new(&git_dir).join("index")).expect("index"),
            files,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    head: Vec<u8>,
    tip: String,
    index: Vec<u8>,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

fn write(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    fs::write(path, contents).expect("write file");
}

fn conflict_paths(merge: Merge) -> Vec<String> {
    match merge {
        Merge::Conflict { paths, .. } => paths,
        Merge::Clean { tree } => panic!("expected a conflict, got {tree}"),
    }
}

fn clean_tree(merge: Merge) -> String {
    match merge {
        Merge::Clean { tree } => tree,
        Merge::Conflict { paths, .. } => panic!("unexpected conflict on {paths:?}"),
    }
}

#[tokio::test]
async fn a_clean_merge_is_built_on_objects_then_moved() {
    let repo = Repo::new();
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    let mine = repo.commit(&lane, &[("mine.txt", "mine\n")]);
    let theirs = repo.commit(&upstream, &[(ODD_PATH, "theirs\n")]);
    let (git, base) = (repo.open().await, repo.tip("main"));
    let before = (repo.snapshot(&lane), repo.snapshot(repo.main()));

    let tree = clean_tree(git.merge_tree(&base, &mine, &theirs).await.expect("merge"));
    let merged = git
        .commit_tree(&tree, &[&mine, &theirs], "akort: reconcile", false)
        .await
        .expect("commit");
    assert_eq!(before, (repo.snapshot(&lane), repo.snapshot(repo.main())));
    let parents = repo.git(
        repo.main(),
        &["show", "-s", "--format=%P|%an|%ce|%s", &merged],
    );
    assert_eq!(
        parents,
        format!("{mine} {theirs}|akortd|akortd@localhost|akort: reconcile")
    );

    let at = git.at(&lane).await;
    let moved = git.fast_forward(&lane, &at, &merged).await.expect("move");
    assert_eq!(moved, FastForward::Moved);
    assert_eq!(moved.refusal(), None);
    assert_eq!(repo.tip("lane"), merged);
    assert_eq!(
        fs::read_to_string(lane.join(ODD_PATH)).expect("file"),
        "theirs\n"
    );
    assert_eq!(git.dirty(&lane).await, Ok(Vec::new()));
    assert_eq!(git.head_branch(&lane).await, Ok(Some("lane".into())));
}

#[tokio::test]
async fn a_same_line_conflict_names_the_exact_path() {
    let repo = Repo::new();
    let base = repo.commit(repo.main(), &[(ODD_PATH, "base\n"), ("b.txt", "b\n")]);
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    let mine = repo.commit(&lane, &[(ODD_PATH, "mine\n"), ("b.txt", "mine\n")]);
    let theirs = repo.commit(&upstream, &[(ODD_PATH, "theirs\n"), ("c.txt", "c\n")]);
    let git = repo.open().await;
    let before = repo.snapshot(&lane);
    let merge = git.merge_tree(&base, &mine, &theirs).await.expect("merge");
    assert!(matches!(
        &merge,
        Merge::Conflict {
            generated: false,
            ..
        }
    ));
    assert_eq!(conflict_paths(merge), [ODD_PATH]);
    assert_eq!(before, repo.snapshot(&lane));
}

#[tokio::test]
async fn a_file_directory_conflict_names_the_real_path() {
    let repo = Repo::new();
    let base = repo.commit(repo.main(), &[("d/x", "x\n")]);
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    repo.git(&lane, &["rm", "-qr", "d"]);
    let mine = repo.commit(&lane, &[("d", "a file\n")]);
    let theirs = repo.commit(&upstream, &[("d/x", "edited\n"), ("d/y", "y\n")]);
    let git = repo.open().await;
    for (a, b) in [(&mine, &theirs), (&theirs, &mine)] {
        let merge = git.merge_tree(&base, a, b).await.expect("merge");
        assert!(matches!(
            &merge,
            Merge::Conflict {
                generated: true,
                ..
            }
        ));
        assert_eq!(conflict_paths(merge), ["d", "d/x"]);
    }
    assert_eq!(conflict_path("d~s_2", ["r", "s"]), "d");
    assert_eq!(conflict_path("d~sx", ["r", "s"]), "d~sx");
}

#[tokio::test]
async fn an_amended_upstream_drops_its_hunk_only_with_the_old_base() {
    let repo = Repo::new();
    let upstream = repo.worktree("upstream");
    let c1 = repo.commit(
        &upstream,
        &[("api.txt", "api\n"), ("debug.txt", "drop me\n")],
    );
    let lane = repo.worktree_at("lane", "upstream");
    let mine = repo.commit(&lane, &[("mine.txt", "mine\n")]);
    fs::remove_file(upstream.join("debug.txt")).expect("remove");
    repo.git(&upstream, &["add", "-A"]);
    repo.git(&upstream, &["commit", "-q", "--amend", "-m", "amended"]);
    let f1 = repo.tip("upstream");
    let git = repo.open().await;

    assert_eq!(git.contains(&c1, &f1).await, Ok(false));
    assert_eq!(git.contains(&c1, &mine).await, Ok(true));
    let natural = git.merge_bases(&f1, &mine).await.expect("bases");
    assert_eq!(natural, [repo.tip("main")]);
    let names = |tree: String| repo.git(repo.main(), &["ls-tree", "--name-only", &tree]);
    let with_c1 = git.merge_tree(&c1, &mine, &f1).await.expect("merge");
    assert_eq!(names(clean_tree(with_c1)), "a.txt\napi.txt\nmine.txt");
    let with_natural = git
        .merge_tree(&natural[0], &mine, &f1)
        .await
        .expect("merge");
    assert!(names(clean_tree(with_natural)).contains("debug.txt"));
}

#[tokio::test]
async fn revisions_and_ancestry_separate_no_from_failure() {
    let repo = Repo::new();
    let (left, right) = (repo.worktree("left"), repo.worktree("right"));
    let l1 = repo.commit(&left, &[("l", "l\n")]);
    let r1 = repo.commit(&right, &[("r", "r\n")]);
    repo.git(&left, &["merge", "-q", "--no-edit", &r1]);
    repo.git(&right, &["merge", "-q", "--no-edit", &l1]);
    repo.git(repo.main(), &["checkout", "-q", "--orphan", "island"]);
    let island = repo.commit(repo.main(), &[]);
    let git = repo.open().await;

    let mut bases = git.merge_bases("left", "right").await.expect("bases");
    bases.sort();
    let mut expected = vec![l1.clone(), r1];
    expected.sort();
    assert_eq!(bases, expected);
    assert_eq!(git.merge_bases(&l1, &island).await, Ok(Vec::new()));

    let missing = "1234567890".repeat(4);
    assert_eq!(git.commit("refs/heads/island").await, Ok(Some(island)));
    for rev in [missing.as_str(), "nope", "left^{tree}"] {
        assert_eq!(git.commit(rev).await, Ok(None), "{rev}");
    }
    let error = git.contains(&missing, &l1).await.expect_err("bad object");
    assert_eq!(error.code, Some(128));
    let record = NeedsReconcile::from(error);
    assert_eq!(record.reason, ReconcileReason::GitFailed);
    assert!(record.detail.contains("merge-base"), "{}", record.detail);
    for rev in ["", "--all"] {
        assert!(git.commit(rev).await.is_err());
        assert!(git.contains(rev, &l1).await.is_err());
        assert!(git.merge_tree(&l1, &l1, rev).await.is_err());
        assert!(
            git.fast_forward(&left, &git.at(&left).await, rev)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn kept_commits_are_reproducible_and_survive_gc_until_pruned() {
    let repo = Repo::new();
    let git = repo.open().await;
    let (tree, parent) = (repo.tip("main^{tree}"), repo.tip("main"));
    let parents = [parent.as_str()];
    let build = || git.commit_tree(&tree, &parents, "baseline", true);
    let sha = build().await.expect("commit");
    assert_eq!(build().await, Ok(sha.clone()));
    let date = repo.git(repo.main(), &["show", "-s", "--format=%at %ct", &sha]);
    assert_eq!(date, "0 0");

    let (kept, dropped) = ("refs/akort/baseline/aa", "refs/akort/baseline/bb");
    git.keep_ref(kept, &sha).await.expect("keep");
    git.keep_ref(dropped, &parent).await.expect("keep");
    repo.git(repo.main(), &["gc", "-q", "--prune=now"]);
    assert_eq!(git.commit(&sha).await, Ok(Some(sha)));

    let keep = BTreeSet::from([kept.to_owned()]);
    for _ in 0..2 {
        git.prune_refs("refs/akort/baseline/", &keep)
            .await
            .expect("prune");
    }
    let format = "--format=%(refname)";
    let refs = repo.git(repo.main(), &["for-each-ref", format]);
    assert_eq!(refs, format!("{kept}\nrefs/heads/main"));
    assert!(git.keep_ref("refs/heads/main", &parent).await.is_err());
    assert!(git.prune_refs("refs/heads/", &keep).await.is_err());
}

#[tokio::test]
async fn worktrees_are_listed_with_odd_paths_and_detached_heads() {
    let repo = Repo::new();
    let lane = repo.worktree("feat/new-é");
    let detached = repo.dir().join("new\nline");
    let shown = detached.to_str().expect("utf8");
    repo.git(repo.main(), &["worktree", "add", "-q", "--detach", shown]);
    let head = repo.tip("main");
    let entry = |path: &Path, branch: Option<&str>| WorktreeEntry {
        path: path.to_owned(),
        head: head.clone(),
        branch: branch.map(str::to_owned),
    };
    let listed = repo.open().await.worktrees().await.expect("worktrees");
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0], entry(repo.main(), Some("main")));
    assert!(listed.contains(&entry(&detached, None)));
    assert!(listed.contains(&entry(&lane, Some("feat/new-é"))));
    let bare = b"worktree /bare\0bare\0\0worktree /w\0HEAD 12\0branch refs/heads/b\0\0";
    let parsed = worktree_entries("test", bare).expect("parse");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].branch.as_deref(), Some("b"));
}

#[test]
fn git_below_the_minimum_is_unsupported() {
    for good in [
        "2.40.0",
        "2.40.1.windows.1",
        "2.56.1",
        "3.0.0",
        "2.41.0 (Apple Git-1)",
    ] {
        assert_eq!(require_minimum(&format!("git version {good}\n")), Ok(()));
    }
    for bad in [
        "git version 2.39.3 (Apple Git-146)",
        "git version 1.99.0",
        "git",
        "",
    ] {
        let record = NeedsReconcile::from(require_minimum(bad).expect_err("too old"));
        assert_eq!(record.reason, ReconcileReason::GitUnsupported);
        assert!(record.detail.contains("2.40.0"), "{}", record.detail);
        assert!(record.detail.contains(bad), "{}", record.detail);
    }
}

#[tokio::test]
async fn only_repository_and_pinned_config_is_read() {
    let repo = Repo::new();
    let git = repo.open().await;
    let args = ["config", "--list", "--show-scope"];
    let listed = git.run("config", &args).await.expect("run");
    let listed = String::from_utf8(listed.stdout).expect("utf8");
    for line in listed.lines() {
        assert!(
            line.starts_with("local\t") || line.starts_with("command\t"),
            "{line}"
        );
    }
    for pin in [
        "core.hookspath=/dev/null",
        "core.fsmonitor=false",
        "gc.auto=0",
        "maintenance.auto=false",
    ] {
        assert!(
            listed.contains(&format!("command\t{pin}\n")),
            "{pin}: {listed}"
        );
    }
}

fn shell(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

#[tokio::test]
async fn slow_and_oversized_children_are_stopped() {
    let short = Limits {
        time: Duration::from_millis(200),
        output: 1024,
    };
    let slow = exec(shell("exec sleep 30"), "test", &[], short).await;
    let slow = slow.err().expect("timeout");
    assert!(slow.stderr.contains("did not finish"), "{}", slow.stderr);
    let long = Limits {
        time: Duration::from_secs(20),
        output: 1024,
    };
    for script in ["exec yes", "exec yes >&2"] {
        let flood = exec(shell(script), "test", &[], long).await;
        let flood = flood.err().expect("overflow");
        assert!(
            flood.stderr.contains("exceeds 1024 bytes"),
            "{}",
            flood.stderr
        );
        assert_eq!(flood.code, None);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_dropped_call_kills_its_child() {
    let repo = Repo::new();
    let pid_file = repo.dir().join("pid");
    let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
    let call = tokio::spawn(async move { exec(shell(&script), "test", &[], LIMITS).await.is_ok() });
    let until = async |done: &dyn Fn() -> bool| {
        for _ in 0..2000 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    };
    let pid = || fs::read_to_string(&pid_file).unwrap_or_default();
    assert!(
        until(&|| pid().ends_with('\n')).await,
        "child never started"
    );
    let cmdline = PathBuf::from(format!("/proc/{}/cmdline", pid().trim()));
    let running = || fs::read(&cmdline).is_ok_and(|line| !line.is_empty());
    // The command line reads empty for a moment while the shell execs.
    assert!(until(&running).await, "child never ran");
    call.abort();
    assert!(call.await.expect_err("aborted").is_cancelled());
    assert!(until(&|| !running()).await, "child outlived its call");
}
