use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::Arc;

use super::removal::aside_of;
use super::*;
use crate::plan_engine::pipelining::git::test_support::{Repo, write};

const BRANCH: &str = "akort/m/a";

fn place(repo: &Repo) -> PathBuf {
    repo.dir().join("state-worktrees/p/a")
}

fn spec<'a>(path: &'a Path, base_sha: &'a str) -> CheckoutSpec<'a> {
    CheckoutSpec {
        path,
        branch: BRANCH,
        base_sha,
        tip_sha: None,
        was_ready: false,
    }
}

fn shown(path: &Path) -> &str {
    path.to_str().expect("utf8")
}

/// A repository with a finished checkout at `main`.
async fn created() -> (Repo, RepoGit, PathBuf, String) {
    let repo = Repo::new();
    let (git, path, base) = (repo.open().await, place(&repo), repo.tip("main"));
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("create");
    git.verify_checkout(&path, BRANCH).await.expect("verify");
    (repo, git, path, base)
}

fn reason(inspection: Inspection) -> String {
    match inspection {
        Inspection::Keep { reason } => reason,
        Inspection::Removable { tip } => panic!("removable at {tip}"),
    }
}

fn refusal(removal: Removal) -> String {
    match removal {
        Removal::Refused { reason } => reason,
        Removal::Removed => panic!("removed"),
    }
}

fn lock(repo: &Repo, path: &Path, reason: &str) {
    let args = ["worktree", "lock", "--reason", reason, shown(path)];
    repo.git(repo.main(), &args);
}

fn move_aside(repo: &Repo, path: &Path) -> PathBuf {
    let aside = aside_of(path).expect("aside");
    let args = ["worktree", "move", shown(path), shown(&aside)];
    repo.git(repo.main(), &args);
    aside
}

fn assert_gone(repo: &Repo, path: &Path) {
    let listed = repo.git(repo.main(), &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains(shown(path)), "{listed}");
    assert!(!path.exists());
    assert!(!aside_of(path).expect("aside").exists());
}

#[tokio::test]
async fn a_new_checkout_starts_at_its_base_and_creation_repeats() {
    let (repo, git, path, base) = created().await;
    repo.commit(repo.main(), &[("later.txt", "later\n")]);
    write(&path, "kept.txt", "kept\n");
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("repeat");
    assert_eq!(repo.tip(BRANCH), base);
    assert!(path.join("kept.txt").exists());
    assert_eq!(git.adopted_branch(&path).await.as_deref(), Ok(BRANCH));
}

#[tokio::test]
async fn an_interrupted_creation_starts_over() {
    let (repo, git, path, base) = created().await;
    lock(&repo, &path, INITIALIZING);
    fs::remove_file(path.join("a.txt")).expect("half a checkout");
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("again");
    assert!(path.join("a.txt").exists());
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
}

#[tokio::test]
async fn an_occupied_path_is_never_touched() {
    let repo = Repo::new();
    let (git, path, base) = (repo.open().await, place(&repo), repo.tip("main"));
    write(&path, "mine.txt", "mine\n");
    let error = git
        .create_checkout(&spec(&path, &base))
        .await
        .expect_err("occupied");
    assert!(error.stderr.contains(shown(&path)), "{error:?}");
    assert!(error.stderr.contains(BRANCH), "{error:?}");
    refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(path.join("mine.txt").exists());
}

#[tokio::test]
async fn a_deleted_folder_comes_back_from_its_branch() {
    let (repo, git, path, base) = created().await;
    let tip = repo.commit(&path, &[("work.txt", "work\n")]);
    fs::remove_dir_all(&path).expect("someone deletes it");
    let ready = CheckoutSpec {
        was_ready: true,
        ..spec(&path, &base)
    };
    git.create_checkout(&ready).await.expect("again");
    git.verify_checkout(&path, BRANCH).await.expect("verify");
    assert_eq!(repo.git(&path, &["rev-parse", "HEAD"]), tip);

    fs::remove_dir_all(&path).expect("someone deletes it");
    repo.git(repo.main(), &["update-ref", "-d", "refs/heads/akort/m/a"]);
    let error = git.create_checkout(&ready).await.expect_err("branch gone");
    assert!(error.stderr.contains(BRANCH), "{error:?}");
    assert!(!path.exists());
}

#[tokio::test]
async fn an_existing_branch_is_used_only_when_it_is_ours() {
    let repo = Repo::new();
    let (git, path, base) = (repo.open().await, place(&repo), repo.tip("main"));
    let ahead = repo.commit(repo.main(), &[("b.txt", "b\n")]);
    repo.git(repo.main(), &["branch", BRANCH, &ahead]);
    let new = spec(&path, &base);
    let error = git.create_checkout(&new).await.expect_err("not ours");
    assert!(error.stderr.contains(&ahead), "{error:?}");
    assert!(!path.exists());

    let ready = CheckoutSpec {
        was_ready: true,
        ..new
    };
    git.create_checkout(&ready).await.expect("was ours before");
    assert_eq!(repo.git(&path, &["rev-parse", "HEAD"]), ahead);

    let (other, base) = (repo.dir().join("state-worktrees/p/b"), repo.tip("main"));
    repo.git(repo.main(), &["branch", "akort/m/b", &base]);
    let crashed = CheckoutSpec {
        branch: "akort/m/b",
        ..spec(&other, &base)
    };
    git.create_checkout(&crashed).await.expect("still at base");
}

#[tokio::test]
async fn a_branch_checked_out_elsewhere_is_not_used_twice() {
    let (repo, git, path, base) = created().await;
    fs::remove_dir_all(&path).expect("someone deletes it");
    let other = repo.dir().join("other");
    let args = ["worktree", "add", "-q", "-f", shown(&other), BRANCH];
    repo.git(repo.main(), &args);
    let error = git
        .create_checkout(&spec(&path, &base))
        .await
        .expect_err("in use");
    assert!(error.stderr.contains(shown(&other)), "{error:?}");
    assert_eq!(git.delete_checkout_branch(BRANCH, &base).await, Ok(false));
}

#[tokio::test]
async fn a_removed_checkout_returns_at_its_last_commit() {
    let (repo, git, path, base) = created().await;
    let tip = repo.commit(&path, &[("work.txt", "work\n")]);
    repo.git(repo.main(), &["merge", "-q", "--no-ff", "-m", "m", BRANCH]);
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_eq!(git.delete_checkout_branch(BRANCH, &tip).await, Ok(true));
    assert_eq!(git.delete_checkout_branch(BRANCH, &tip).await, Ok(true));
    let lost = CheckoutSpec {
        was_ready: true,
        ..spec(&path, &base)
    };
    git.create_checkout(&lost).await.expect_err("never at base");
    let again = CheckoutSpec {
        tip_sha: Some(&tip),
        ..lost
    };
    git.create_checkout(&again).await.expect("create again");
    assert_eq!(repo.git(&path, &["rev-parse", "HEAD"]), tip);
}

#[tokio::test]
async fn names_outside_our_branches_are_refused() {
    let repo = Repo::new();
    let (git, path, base) = (repo.open().await, place(&repo), repo.tip("main"));
    for branch in ["main", "akort/", "akort/a..b", "akort/m/a.lock", "-f"] {
        let bad = CheckoutSpec {
            branch,
            ..spec(&path, &base)
        };
        git.create_checkout(&bad).await.expect_err(branch);
        git.delete_checkout_branch(branch, &base)
            .await
            .expect_err(branch);
    }
    assert!(!path.exists());
    assert_eq!(repo.tip("main"), base);
}

#[tokio::test]
async fn only_clean_and_merged_checkouts_are_removable() {
    let (repo, git, path, base) = created().await;
    let look = || git.inspect_checkout(&path, BRANCH, &base, Some("main"));
    let removable = |tip: &str| {
        Ok(Inspection::Removable {
            tip: tip.to_owned(),
        })
    };
    assert_eq!(look().await, removable(&base));

    write(&path, "new.txt", "new\n");
    let why = reason(look().await.expect("dirty"));
    assert!(why.contains("uncommitted"), "{why}");
    let tip = repo.commit(&path, &[]);
    let why = reason(look().await.expect("unmerged"));
    assert!(why.contains("main"), "{why}");

    repo.git(&path, &["checkout", "-q", "--detach"]);
    repo.commit(&path, &[("lost.txt", "lost\n")]);
    let why = reason(look().await.expect("detached"));
    assert!(why.contains("detached"), "{why}");
    repo.git(&path, &["checkout", "-q", BRANCH]);

    repo.git(repo.main(), &["merge", "-q", "--no-ff", "-m", "m", BRANCH]);
    assert_eq!(look().await, removable(&tip));

    let committer = path.clone();
    let args = ["-c", "user.name=t", "-c", "user.email=t@t", "commit"];
    git.after_status(move || {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&committer)
            .args(args)
            .args(["-q", "--allow-empty", "-m", "late"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status();
        assert!(status.expect("run git").success());
    });
    reason(look().await.expect("late commit"));
}

#[tokio::test]
async fn a_missing_folder_is_judged_by_its_branch() {
    let (repo, git, path, base) = created().await;
    let tip = repo.commit(&path, &[("work.txt", "work\n")]);
    fs::remove_dir_all(&path).expect("remove");
    let look = || git.inspect_checkout(&path, BRANCH, &base, Some("main"));
    reason(look().await.expect("unmerged"));
    repo.git(repo.main(), &["merge", "-q", "--no-ff", "-m", "m", BRANCH]);
    assert_eq!(look().await, Ok(Inspection::Removable { tip }));
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    repo.git(repo.main(), &["update-ref", "-d", "refs/heads/akort/m/a"]);
    let why = reason(look().await.expect("branch gone"));
    assert!(why.contains(BRANCH), "{why}");
}

#[tokio::test]
async fn a_merge_into_the_source_branch_is_enough() {
    let repo = Repo::new();
    let (git, path) = (repo.open().await, place(&repo));
    let parent = repo.worktree("parent");
    let base = repo.commit(&parent, &[("parent.txt", "p\n")]);
    let source = git.resolve_base(&parent).await.expect("base");
    assert_eq!(source.branch.as_deref(), Some("parent"));
    assert_eq!(source.sha, base);
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("create");
    let tip = repo.commit(&path, &[("work.txt", "work\n")]);
    let look = |source| git.inspect_checkout(&path, BRANCH, &base, source);

    for tag in ["parent", "refs/heads/parent"] {
        let name = format!("refs/tags/{tag}");
        repo.git(repo.main(), &["update-ref", &name, &tip]);
    }
    let why = reason(look(Some("parent")).await.expect("only tags have it"));
    assert!(why.contains("parent"), "{why}");

    repo.git(&parent, &["merge", "-q", "--no-ff", "-m", "m", BRANCH]);
    let merged = look(Some("parent")).await;
    assert_eq!(merged, Ok(Inspection::Removable { tip }));

    repo.git(&parent, &["checkout", "-q", "--detach"]);
    repo.git(repo.main(), &["update-ref", "-d", "refs/heads/parent"]);
    for source in [Some("parent"), None, Some(BRANCH)] {
        let why = reason(look(source).await.expect("source gone"));
        assert!(source == Some(BRANCH) || why.contains("gone"), "{why}");
    }
}

#[tokio::test]
async fn a_moved_branch_is_not_deleted() {
    let (repo, git, path, base) = created().await;
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    let ahead = repo.commit(repo.main(), &[("b.txt", "b\n")]);
    repo.git(repo.main(), &["branch", "-f", BRANCH, &ahead]);
    assert_eq!(git.delete_checkout_branch(BRANCH, &base).await, Ok(false));
    let tips = git.branch_tips().await.expect("tips");
    assert_eq!(tips.get("refs/heads/akort/m/a"), Some(&ahead));
    assert_eq!(tips.get("HEAD"), Some(&ahead));
}

#[tokio::test]
async fn only_registered_worktrees_at_their_real_path_verify() {
    let (repo, git, path, base) = created().await;
    let clone = repo.dir().join("clone");
    let args = ["clone", "-q", shown(repo.main()), shown(&clone)];
    repo.git(repo.main(), &args);
    let plain = repo.dir().join("plain");
    write(&plain, "a.txt", "a\n");
    let link = repo.dir().join("link");
    symlink(&path, &link).expect("symlink");
    let stolen = repo.dir().join("stolen");
    fs::create_dir(&stolen).expect("dir");
    fs::copy(path.join(".git"), stolen.join(".git")).expect("foreign .git file");
    for bad in [&clone, &plain, &link, &stolen] {
        git.verify_checkout(bad, BRANCH).await.expect_err("verify");
        git.adopted_branch(bad).await.expect_err("adopt");
    }
    let error = git.verify_checkout(&path, "akort/m/b").await;
    let error = error.expect_err("another branch").stderr;
    assert!(error.contains(BRANCH) && error.contains("akort/m/b"));

    let linked = repo.dir().join("linked");
    symlink(path.parent().expect("parent"), &linked).expect("symlink");
    let below_path = linked.join("b");
    let below = CheckoutSpec {
        branch: "akort/m/b",
        ..spec(&below_path, &base)
    };
    git.create_checkout(&below)
        .await
        .expect_err("linked parent");
    assert!(!below_path.exists());
}

#[tokio::test]
async fn sources_and_notes_are_read_from_subfolders() {
    let (repo, git, path, _) = created().await;
    write(&path, "sub/new.txt", "new\n");
    write(&path, "other.txt", "other\n");
    let sub = path.join("sub");
    assert_eq!(git.uncommitted(&sub).await, Ok(2));
    assert_eq!(RepoGit::top_level(&sub).await, Ok(path.clone()));
    let base = git.resolve_base(&sub).await.expect("base");
    assert_eq!(base.branch.as_deref(), Some(BRANCH));
    let quiet = Notes {
        submodules: false,
        filters: false,
    };
    assert_eq!(git.checkout_notes(&path).await, Ok(quiet));
    write(&path, ".gitattributes", "*.bin filter=lfs\n");
    write(&path, ".gitmodules", "");
    write(&path, "q.bin", "q\n");
    repo.git(&path, &["add", "-A"]);
    let both = Notes {
        submodules: true,
        filters: true,
    };
    assert_eq!(git.checkout_notes(&path).await, Ok(both));

    let empty = repo.dir().join("empty");
    fs::create_dir(&empty).expect("dir");
    repo.git(&empty, &["init", "-q", "-b", "fresh"]);
    git.resolve_base(&empty)
        .await
        .expect_err("another repository");
    let own = RepoGit::open(&empty).await.expect("open");
    let error = own.resolve_base(&empty).await.expect_err("unborn");
    assert!(error.stderr.contains("fresh"), "{error:?}");
}

/// Ignored files below a tracked `.gitignore` and below one that ignores itself.
fn with_ignored(repo: &Repo, path: &Path) -> String {
    let tip = repo.commit(path, &[(".gitignore", "build/\n")]);
    write(path, "build/out", "out\n");
    write(path, ".venv/.gitignore", "*\n");
    write(path, ".venv/lib", "lib\n");
    tip
}

#[tokio::test]
async fn late_files_put_the_folder_back() {
    let (repo, git, path, _) = created().await;
    write(&path, "late.txt", "late\n");
    fs::remove_file(path.join("a.txt")).expect("remove");
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("untracked"), "{why}");
    assert!(path.join("late.txt").exists());
    git.verify_checkout(&path, BRANCH).await.expect("whole");

    let aside = move_aside(&repo, &path);
    refusal(git.remove_checkout(&path).await.expect("after a crash"));
    assert!(path.join("late.txt").exists() && !aside.exists());
}

#[tokio::test]
async fn a_crash_after_the_move_is_finished() {
    let (repo, git, path, base) = created().await;
    with_ignored(&repo, &path);
    move_aside(&repo, &path);
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);

    let ready = CheckoutSpec {
        was_ready: true,
        ..spec(&path, &base)
    };
    git.create_checkout(&ready).await.expect("create");
    let aside = move_aside(&repo, &path);
    git.create_checkout(&ready).await.expect("finish, create");
    assert!(path.exists() && !aside.exists());

    let aside = move_aside(&repo, &path);
    write(&aside, "late.txt", "late\n");
    let error = git.create_checkout(&ready).await.expect_err("unsaved");
    assert!(error.stderr.contains(shown(&aside)), "{error:?}");
    assert!(aside.join("late.txt").exists() && !path.exists());
}

/// Back at its own path, whole and unlocked.
async fn assert_put_back(repo: &Repo, git: &RepoGit, path: &Path) {
    git.verify_checkout(path, BRANCH).await.expect("whole");
    assert!(!aside_of(path).expect("aside").exists());
    let listed = repo.git(repo.main(), &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("locked"), "{listed}");
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).expect("kept")
}

#[tokio::test]
async fn a_half_finished_deletion_never_returns() {
    for gone in [
        &["a.txt"][..],
        &[".gitignore", "a.txt"][..],
        &[".gitignore", ".git", "a.txt", "build/out"][..],
    ] {
        let (repo, git, path, _) = created().await;
        with_ignored(&repo, &path);
        let aside = move_aside(&repo, &path);
        for file in gone {
            fs::remove_file(aside.join(file)).expect("delete");
        }
        let removed = git.remove_checkout(&path).await;
        assert_eq!(removed, Ok(Removal::Removed), "{gone:?}");
        assert_gone(&repo, &path);
    }
}

#[tokio::test]
async fn a_crash_while_the_link_is_written_is_finished() {
    let (repo, git, path, _) = created().await;
    let aside = move_aside(&repo, &path);
    fs::remove_file(aside.join(".git")).expect("delete");
    let parent = aside.parent().expect("parent");
    // Neither half a draft of an earlier try nor a file of someone else is touched.
    let others = ["a.removing.link", "a.removing.link-old"];
    for other in others {
        write(parent, other, "gitd");
    }
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
    for other in others {
        assert_eq!(read(parent, other), "gitd");
        fs::remove_file(parent.join(other)).expect("remove");
    }
    assert_eq!(fs::read_dir(parent).expect("list").count(), 0);
}

/// Half-deleted, without its link, pruned by a person, and with late work in it.
#[tokio::test]
async fn a_pruned_half_deleted_folder_is_never_deleted() {
    let (repo, git, path, base) = created().await;
    with_ignored(&repo, &path);
    let aside = move_aside(&repo, &path);
    for file in [".git", "a.txt"] {
        fs::remove_file(aside.join(file)).expect("delete");
    }
    write(&aside, "late.txt", "late\n");
    repo.git(repo.main(), &["worktree", "prune"]);
    let untouched = || {
        assert_eq!(read(&aside, "late.txt"), "late\n");
        assert_eq!(read(&aside, "build/out"), "out\n");
        assert!(!aside.join(".git").exists() && !aside.join("a.txt").exists());
    };
    // Nothing is left at the path itself, so there is nothing to refuse.
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    untouched();

    let ready = CheckoutSpec {
        was_ready: true,
        ..spec(&path, &base)
    };
    git.create_checkout(&ready)
        .await
        .expect("its branch is free");
    untouched();
    for _ in 0..2 {
        let why = refusal(git.remove_checkout(&path).await.expect("in the way"));
        assert!(why.contains(shown(&aside)), "{why}");
        assert!(why.contains("a person has to check"), "{why}");
        git.verify_checkout(&path, BRANCH).await.expect("whole");
        untouched();
    }
    fs::remove_dir_all(&aside).expect("a person deletes it");
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
}

#[tokio::test]
async fn an_unrelated_folder_in_the_way_is_never_deleted() {
    let (repo, git, path, base) = created().await;
    let aside = aside_of(&path).expect("aside");
    write(&aside, "notes.txt", "notes\n");
    let why = refusal(git.remove_checkout(&path).await.expect("in the way"));
    assert!(why.contains(shown(&aside)), "{why}");
    git.verify_checkout(&path, BRANCH).await.expect("whole");
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("already there");
    assert_eq!(read(&aside, "notes.txt"), "notes\n");

    let other = repo.dir().join("state-worktrees/p/b");
    let beside = CheckoutSpec {
        branch: "akort/m/b",
        ..spec(&other, &base)
    };
    git.create_checkout(&beside).await.expect("another one");
    assert_eq!(git.remove_checkout(&other).await, Ok(Removal::Removed));
    assert_eq!(read(&aside, "notes.txt"), "notes\n");
}

#[tokio::test]
async fn a_failed_restore_is_not_put_back() {
    let (repo, git, path, _) = created().await;
    repo.commit(&path, &[("d/b.txt", "b\n"), ("d/c.txt", "c\n")]);
    let aside = move_aside(&repo, &path);
    fs::remove_file(aside.join("d/b.txt")).expect("delete");
    write(&aside, "late.txt", "late\n");
    let mode = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(aside.join("d"), mode).expect("chmod");
    };
    mode(0o555);
    for _ in 0..2 {
        let error = git.remove_checkout(&path).await.expect_err("incomplete");
        assert!(error.stderr.contains(shown(&aside)), "{error:?}");
        assert!(error.stderr.contains("d/b.txt"), "{error:?}");
        assert!(!path.exists());
        assert_eq!(read(&aside, "late.txt"), "late\n");
    }
    mode(0o755);
    refusal(git.remove_checkout(&path).await.expect("whole again"));
    assert_eq!(read(&path, "d/b.txt"), "b\n");
    assert_eq!(read(&path, "late.txt"), "late\n");
    assert_put_back(&repo, &git, &path).await;
}

#[tokio::test]
async fn late_work_returns_with_the_missing_tracked_files() {
    let (repo, git, path, _) = created().await;
    with_ignored(&repo, &path);
    let files = [("gone.txt", "gone\n"), ("d/b.txt", "b\n"), ("z.txt", "z\n")];
    repo.commit(&path, &files);
    repo.commit(&path, &[("f", "a folder later\n")]);
    let aside = move_aside(&repo, &path);
    for file in [".git", ".gitignore", "gone.txt", "d/b.txt", "f", "z.txt"] {
        fs::remove_file(aside.join(file)).expect("delete");
    }
    fs::remove_dir(aside.join("d")).expect("delete");
    write(&aside, "late.txt", "late\n");
    write(&aside, "a.txt", "edited\n");
    write(&aside, "d", "a file now\n");
    write(&aside, "f/new.txt", "a folder now\n");
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("uncommitted"), "{why}");
    for (file, text) in [
        ("late.txt", "late\n"),
        ("a.txt", "edited\n"),
        ("d", "a file now\n"),
        ("f/new.txt", "a folder now\n"),
        ("gone.txt", "gone\n"),
        ("z.txt", "z\n"),
        (".gitignore", "build/\n"),
        ("build/out", "out\n"),
    ] {
        assert_eq!(read(&path, file), text, "{file}");
    }
    assert_put_back(&repo, &git, &path).await;
}

#[tokio::test]
async fn a_self_ignoring_folder_without_its_rule_is_kept() {
    let (repo, git, path, _) = created().await;
    with_ignored(&repo, &path);
    let aside = move_aside(&repo, &path);
    fs::remove_file(aside.join(".venv/.gitignore")).expect("delete");
    fs::remove_file(aside.join("a.txt")).expect("delete");
    write(&aside, ".venv/late", "late\n");
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains(".venv/"), "{why}");
    assert_eq!(read(&path, ".venv/late"), "late\n");
    assert!(path.join(".venv/lib").exists() && path.join("a.txt").exists());
    assert_put_back(&repo, &git, &path).await;
}

#[tokio::test]
async fn a_file_like_an_ignored_name_is_kept() {
    let (repo, git, path, _) = created().await;
    repo.commit(&path, &[(".gitignore", "note?file\n!notexfile\n")]);
    write(&path, "note\nfile", "ignored\n");
    let aside = move_aside(&repo, &path);
    fs::remove_file(aside.join(".gitignore")).expect("delete");
    write(&aside, "notexfile", "work\n");
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("notexfile"), "{why}");
    assert_eq!(read(&path, "notexfile"), "work\n");
    assert_put_back(&repo, &git, &path).await;
}

/// The committed rule calls everything in `build/` disposable, so git deletes a late file there too.
#[tokio::test]
async fn a_late_file_below_a_committed_ignore_rule_goes() {
    let (repo, git, path, _) = created().await;
    with_ignored(&repo, &path);
    let aside = move_aside(&repo, &path);
    fs::remove_file(aside.join(".gitignore")).expect("delete");
    write(&aside, "build/late", "late\n");
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
}

#[tokio::test]
async fn a_refused_removal_leaves_deletions_alone() {
    for late in ["new.rs", "untracked.rs"] {
        let (repo, git, path, _) = created().await;
        repo.commit(&path, &[("old.rs", "old\n"), ("new.rs", "new\n")]);
        fs::remove_file(path.join("old.rs")).expect("the agent deletes it");
        write(&path, late, "work\n");
        // Any rename of the worktree would change its parent folder.
        let parent = path.parent().expect("parent");
        let changed = || fs::metadata(parent).and_then(|meta| meta.modified());
        let before = changed().expect("time");
        let why = refusal(git.remove_checkout(&path).await.expect("run"));
        assert!(why.contains(late), "{why}");
        assert_eq!(changed().expect("time"), before, "moved");
        assert!(!path.join("old.rs").exists());
        assert_eq!(read(&path, late), "work\n");
        assert_put_back(&repo, &git, &path).await;
    }
}

#[tokio::test]
async fn a_file_written_before_the_move_is_kept() {
    let (repo, git, path, _) = created().await;
    let folder = path.clone();
    git.after_status(move || write(&folder, "late.txt", "late\n"));
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("late.txt"), "{why}");
    assert_eq!(read(&path, "late.txt"), "late\n");
    assert_put_back(&repo, &git, &path).await;
}

#[tokio::test]
async fn a_file_written_after_the_check_is_refused_by_git() {
    let (repo, git, path, _) = created().await;
    with_ignored(&repo, &path);
    repo.git(repo.main(), &["config", "status.showUntrackedFiles", "no"]);
    let git = Arc::new(git);
    let (aside, again) = (aside_of(&path).expect("aside"), Arc::clone(&git));
    // The first look is before the move, the second after it.
    git.after_status(move || {
        again.after_status(move || write(&aside, "late.txt", "late\n"));
    });
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("untracked"), "{why}");
    assert!(path.join("late.txt").exists() && path.join("build/out").exists());
    assert_put_back(&repo, &git, &path).await;

    fs::remove_file(path.join("late.txt")).expect("remove");
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
}

#[tokio::test]
async fn an_initialized_submodule_stays() {
    const LOCAL: [&str; 2] = ["-c", "protocol.file.allow=always"];
    let (repo, other) = (Repo::new(), Repo::new());
    let (git, path) = (repo.open().await, place(&repo));
    let add = ["submodule", "--quiet", "add", shown(other.main()), "sm"];
    repo.git(repo.main(), &[&LOCAL[..], &add].concat());
    let base = repo.commit(repo.main(), &[]);
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("create");
    let init = ["submodule", "--quiet", "update", "--init"];
    repo.git(&path, &[&LOCAL[..], &init].concat());
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("submodules"), "{why}");
    assert!(path.join("sm/a.txt").exists());
    assert_put_back(&repo, &git, &path).await;
}

#[tokio::test]
async fn an_interrupted_move_is_undone_and_repeated() {
    let (repo, git, path, base) = created().await;
    let aside = aside_of(&path).expect("aside");
    fs::rename(&path, &aside).expect("renamed, not registered");
    git.create_checkout(&spec(&path, &base))
        .await
        .expect("whole again");
    assert!(!aside.exists());
    fs::rename(&path, &aside).expect("renamed, not registered");
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
}

#[tokio::test]
async fn a_foreign_lock_is_never_forced() {
    let (repo, git, path, _) = created().await;
    lock(&repo, &path, "mine");
    let why = refusal(git.remove_checkout(&path).await.expect("run"));
    assert!(why.contains("mine"), "{why}");
    assert!(path.join("a.txt").exists());
    repo.git(repo.main(), &["worktree", "unlock", shown(&path)]);

    let aside = move_aside(&repo, &path);
    lock(&repo, &aside, "mine");
    let error = git.remove_checkout(&path).await.expect_err("locked");
    assert!(error.stderr.contains("mine"), "{error:?}");
    assert!(error.stderr.contains(shown(&aside)), "{error:?}");
    assert!(aside.join("a.txt").exists());
}

#[tokio::test]
async fn files_that_cannot_be_deleted_never_stay_at_the_path() {
    let (repo, git, path, base) = created().await;
    with_ignored(&repo, &path);
    let mode = |dir: &Path, mode| {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("chmod");
    };
    mode(&path.join("build"), 0o555);
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    let aside = aside_of(&path).expect("aside");
    assert!(!path.exists() && aside.join("build/out").exists());

    let ready = CheckoutSpec {
        was_ready: true,
        ..spec(&path, &base)
    };
    git.create_checkout(&ready).await.expect("not in the way");
    let why = refusal(git.remove_checkout(&path).await.expect("in the way"));
    assert!(why.contains(shown(&aside)), "{why}");
    git.verify_checkout(&path, BRANCH).await.expect("whole");
    mode(&aside.join("build"), 0o755);
    refusal(git.remove_checkout(&path).await.expect("still in the way"));
    fs::remove_dir_all(&aside).expect("a person deletes it");
    assert_eq!(git.remove_checkout(&path).await, Ok(Removal::Removed));
    assert_gone(&repo, &path);
}
