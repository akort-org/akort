use super::*;

impl RepoGit {
    /// Lets `change` happen between the next look at a worktree's files and whatever git reads after it.
    pub(in crate::plan_engine::pipelining) fn after_status(
        &self,
        change: impl FnOnce() + Send + 'static,
    ) {
        *self.after_status.lock().expect("hook") = Some(Box::new(change));
    }

    /// What `worktree`, one of the bound repository, has checked out now.
    pub(super) async fn at(&self, worktree: &Path) -> Head {
        let head = self.head(worktree).await.expect("head");
        head.expect("a worktree of this repository")
    }

    pub(in crate::plan_engine::pipelining::git) fn changed_meanwhile(&self) {
        let change = self.after_status.lock().expect("hook").take();
        if let Some(change) = change {
            change();
        }
    }
}

/// A lane at `main` and an `upstream` commit ahead of it that carries `files`.
fn ahead(repo: &Repo, files: &[(&str, &str)]) -> (PathBuf, String) {
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    let to = repo.commit(&upstream, files);
    (lane, to)
}

fn exclude(repo: &Repo, pattern: &str) {
    write(repo.main(), ".git/info/exclude", pattern);
}

/// The refusal of a move that must leave HEAD, the index and every file as they were.
async fn refused(repo: &Repo, lane: &Path, to: &str) -> NeedsReconcile {
    let git = repo.open().await;
    let (before, at) = (repo.snapshot(lane), git.at(lane).await);
    let outcome = git.fast_forward(lane, &at, to).await.expect("run");
    assert_eq!(before, repo.snapshot(lane), "{outcome:?}");
    let record = outcome.refusal().expect("the move must be refused");
    assert_eq!(record.paths_total, record.paths.len() as u64);
    record
}

#[tokio::test]
async fn dirty_worktrees_are_refused_with_their_paths() {
    let repo = Repo::new();
    repo.commit(repo.main(), &[("b.txt", "b\n"), ("c.txt", "c\n")]);
    let (lane, to) = ahead(&repo, &[("a.txt", "upstream\n")]);
    write(&lane, "a.txt", "touched by both\n");
    write(&lane, "b.txt", "touched by the lane only\n");
    write(&lane, "staged é.txt", "staged\n");
    repo.git(&lane, &["add", "staged é.txt"]);
    repo.git(&lane, &["mv", "c.txt", "renamed.txt"]);
    write(&lane, "un tracked/new\nline.txt", "untracked\n");
    let record = refused(&repo, &lane, &to).await;
    assert_eq!(record.reason, ReconcileReason::WorktreeDirty);
    let expected = [
        "a.txt",
        "b.txt",
        "c.txt",
        "renamed.txt",
        "staged é.txt",
        "un tracked/new\nline.txt",
    ];
    assert_eq!(record.paths, expected);
}

#[tokio::test]
async fn an_edit_hidden_from_status_is_still_refused() {
    let repo = Repo::new();
    let (lane, to) = ahead(&repo, &[("a.txt", "upstream\n")]);
    repo.git(&lane, &["update-index", "--skip-worktree", "a.txt"]);
    write(&lane, "a.txt", "hidden edit\n");
    assert_eq!(repo.open().await.dirty(&lane).await, Ok(Vec::new()));
    let record = refused(&repo, &lane, &to).await;
    assert_eq!(record.reason, ReconcileReason::WorktreeDirty);
    assert_eq!(record.paths, ["a.txt"]);
}

#[tokio::test]
async fn untracked_and_ignored_collisions_are_refused_with_their_paths() {
    let repo = Repo::new();
    exclude(&repo, "*.log\nbuild/\nblocker\n");
    repo.commit(repo.main(), &[("tree/tracked", "t\n")]);
    let upstream = repo.worktree("upstream");
    repo.git(&upstream, &["rm", "-qr", "tree"]);
    for (path, contents) in [
        ("build", "a file where the lane has a directory\n"),
        ("blocker/inner", "a directory where the lane has a file\n"),
        ("run.log", "upstream log\n"),
        (ODD_PATH, "upstream\n"),
        ("tree", "a file where the lane has a tracked directory\n"),
        ("free.txt", "no collision\n"),
    ] {
        write(&upstream, path, contents);
    }
    repo.git(&upstream, &["add", "-A", "-f"]);
    repo.git(&upstream, &["commit", "-q", "-m", "upstream"]);
    let to = repo.tip("upstream");

    let cases = [
        ("ignored file", "run.log"),
        ("ignored directory", "build/out.bin"),
        ("ignored file above", "blocker"),
        ("ignored file inside a tracked directory", "tree/k.log"),
        ("untracked file", ODD_PATH),
    ];
    for (index, (name, path)) in cases.into_iter().enumerate() {
        let lane = repo.worktree(&format!("lane{index}"));
        write(&lane, path, "the lane's only copy\n");
        let record = refused(&repo, &lane, &to).await;
        assert_eq!(record.reason, ReconcileReason::WorktreeCollision, "{name}");
        assert_eq!(record.paths, [path], "{name}");
    }
    let lane = repo.worktree("lane");
    write(&lane, "other.log", "ignored and out of the way\n");
    let git = repo.open().await;
    let at = git.at(&lane).await;
    let moved = git.fast_forward(&lane, &at, &to).await;
    assert_eq!(moved, Ok(FastForward::Moved));
    assert_eq!(repo.tip("lane"), to);
}

#[tokio::test]
async fn collisions_beyond_gits_message_limit_are_all_counted() {
    let repo = Repo::new();
    exclude(&repo, "out/\n");
    let names: Vec<String> = (0..200)
        .map(|n| format!("out/a rather long generated file name {n:03}"))
        .collect();
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    for name in &names {
        write(&upstream, name, "upstream\n");
        write(&lane, name, "lane\n");
    }
    repo.git(&upstream, &["add", "-A", "-f"]);
    repo.git(&upstream, &["commit", "-q", "-m", "upstream"]);
    let to = repo.tip("upstream");

    let args = ["merge", "--ff-only", "--no-overwrite-ignore", "-q", &to];
    let raw = repo.output(&lane, &args);
    assert!(!raw.status.success());
    let raw = String::from_utf8_lossy(&raw.stderr).into_owned();
    assert!(names.concat().len() > 4096 && !raw.contains(&names[199]));

    let before = repo.snapshot(&lane);
    let git = repo.open().await;
    let at = git.at(&lane).await;
    let outcome = git.fast_forward(&lane, &at, &to).await.expect("run");
    assert_eq!(before, repo.snapshot(&lane));
    let record = outcome.refusal().expect("refused");
    let FastForward::Refused { paths, .. } = outcome else {
        panic!("moved");
    };
    assert_eq!(paths, names);
    assert_eq!(record.reason, ReconcileReason::WorktreeCollision);
    assert_eq!(record.paths, names[..MAX_PATHS]);
    assert_eq!(record.paths_total, 200);
}

#[tokio::test]
async fn detached_moved_and_busy_worktrees_are_refused() {
    let repo = Repo::new();
    let (lane, to) = ahead(&repo, &[("u.txt", "u\n")]);
    let git = repo.open().await;
    let at = git.at(&lane).await;
    repo.git(&lane, &["checkout", "-q", "--detach"]);
    let before = repo.snapshot(&lane);
    let left = git.fast_forward(&lane, &at, &to).await;
    assert_eq!(left, Ok(FastForward::Left));
    assert_eq!(before, repo.snapshot(&lane));
    assert_eq!(git.head_branch(&lane).await, Ok(None));

    repo.git(&lane, &["checkout", "-q", "lane"]);
    let git_dir = repo.git(&lane, &["rev-parse", "--absolute-git-dir"]);
    let lock = Path::new(&git_dir).join("index.lock");
    fs::write(&lock, "").expect("lock");
    let record = refused(&repo, &lane, &to).await;
    assert_eq!(record.reason, ReconcileReason::GitFailed);
    assert!(record.detail.contains("index.lock"), "{}", record.detail);
    fs::remove_file(&lock).expect("unlock");

    repo.commit(&lane, &[("l.txt", "committed after planning\n")]);
    let record = refused(&repo, &lane, &to).await;
    assert_eq!(record.reason, ReconcileReason::GitFailed);
    assert!(record.detail.contains("fast-forward"), "{}", record.detail);
}

#[tokio::test]
async fn a_worktree_without_its_git_file_never_moves_the_repository_around_it() {
    let repo = Repo::new();
    let nested = repo.main().join("nested");
    let shown = nested.to_str().expect("utf8");
    repo.git(repo.main(), &["worktree", "add", "-q", "-b", "lane", shown]);
    let upstream = repo.worktree("upstream");
    let to = repo.commit(&upstream, &[("u.txt", "u\n")]);
    fs::remove_file(nested.join(".git")).expect("remove .git");
    let before = repo.tip("main");
    let git = repo.open().await;
    let at = Head {
        branch: Some("lane".into()),
        tip: Some(before.clone()),
    };
    let error = git.fast_forward(&nested, &at, &to).await;
    let error = error.expect_err("no repo");
    assert!(error.stderr.contains("not a git repository"), "{error:?}");
    assert_eq!(repo.tip("main"), before);
}

#[tokio::test]
async fn a_clone_that_took_the_path_of_a_worktree_is_not_moved() {
    let repo = Repo::new();
    let (lane, to) = ahead(&repo, &[("u.txt", "u\n")]);
    fs::rename(&lane, repo.dir().join("away")).expect("move away");
    let shown = lane.to_str().expect("utf8");
    repo.git(repo.main(), &["clone", "-q", "-b", "lane", ".", shown]);
    let git = repo.open().await;
    assert_eq!(git.head(&lane).await, Ok(None));
    let before = repo.tip("lane");
    let at = Head {
        branch: Some("lane".into()),
        tip: Some(before.clone()),
    };
    let snapshot = repo.snapshot(&lane);
    let outcome = git.fast_forward(&lane, &at, &to).await.expect("run");
    assert_eq!(snapshot, repo.snapshot(&lane));
    let record = outcome.refusal().expect("refused");
    assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
    assert_eq!(repo.tip("lane"), before);
}

#[tokio::test]
async fn a_very_dirty_tree_is_listed_exactly() {
    let repo = Repo::new();
    let mut names: Vec<String> = (0..5000).map(|n| format!("n/{n:04}")).collect();
    for name in &names {
        write(repo.main(), name, "");
    }
    repo.git(repo.main(), &["mv", "a.txt", "z.txt"]);
    names.insert(0, "a.txt".into());
    names.push("z.txt".into());
    assert_eq!(repo.open().await.dirty(repo.main()).await, Ok(names));
}

#[tokio::test]
async fn no_hook_runs_whether_a_file_or_a_config_entry() {
    let repo = Repo::new();
    let (lane, to) = ahead(&repo, &[("u.txt", "u\n")]);
    let ran = repo.dir().join("ran");
    let events = [
        "post-merge",
        "post-checkout",
        "post-index-change",
        "reference-transaction",
    ];
    for event in events {
        use std::os::unix::fs::PermissionsExt as _;
        let hook = repo.main().join(".git/hooks").join(event);
        let script = format!("#!/bin/sh\necho file-{event} >> '{}'\n", ran.display());
        write(repo.main(), &format!(".git/hooks/{event}"), &script);
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
        let section = format!("hook.my={event}.x");
        let command = format!("echo config-{event} >> '{}'", ran.display());
        repo.git(repo.main(), &["config", &format!("{section}.event"), event]);
        repo.git(
            repo.main(),
            &["config", &format!("{section}.command"), &command],
        );
    }

    let _ = fs::remove_file(&ran);
    let git = repo.open().await;
    let name = "refs/akort/baseline/aa";
    git.keep_ref(name, &to).await.expect("keep");
    git.prune_refs(name, &BTreeSet::new()).await.expect("prune");
    assert_eq!(git.dirty(&lane).await, Ok(Vec::new()));
    let at = git.at(&lane).await;
    let moved = git.fast_forward(&lane, &at, &to).await;
    assert_eq!(moved, Ok(FastForward::Moved));
    let log = fs::read_to_string(&ran).unwrap_or_default();
    assert_eq!(log, "", "a hook ran");

    // The same hooks do fire for a plain git, so their silence above means something.
    let control = repo.worktree("control");
    repo.git(&control, &["merge", "-q", "--ff-only", &to]);
    let log = fs::read_to_string(&ran).expect("hooks fire for a plain git");
    assert!(log.contains("file-post-merge"), "{log}");
    let version = repo.git(repo.main(), &["version"]);
    if version.as_str() >= "git version 2.54" {
        assert!(log.contains("config-post-merge"), "{log}");
    }
}

#[tokio::test]
async fn filtered_paths_reads_the_attributes_on_both_sides() {
    let repo = Repo::new();
    let old = ("old/.gitattributes", "*.psd filter=lfs\n*.txt -filter\n");
    let from = repo.commit(
        repo.main(),
        &[old, ("old/gone.psd", "x"), ("old/same.psd", "x")],
    );
    let (lane, upstream) = (repo.worktree("lane"), repo.worktree("upstream"));
    fs::remove_file(upstream.join("old/gone.psd")).expect("remove");
    let to = repo.commit(
        &upstream,
        &[
            ("old/a\nb é.psd", "x"),
            ("old/plain.txt", "x"),
            ("new/.gitattributes", "*.bin filter=lfs\n"),
            ("new/x.bin", "x"),
        ],
    );
    let git = repo.open().await;
    let filtered = git.filtered_paths(&lane, &from, &to).await;
    assert_eq!(
        filtered,
        Ok(vec!["new/x.bin".into(), "old/a\nb é.psd".into()])
    );
    assert_eq!(
        git.filtered_paths(&lane, &from, &from).await,
        Ok(Vec::new())
    );
}
