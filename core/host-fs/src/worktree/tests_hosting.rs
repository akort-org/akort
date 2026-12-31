// SPDX-License-Identifier: AGPL-3.0-only

use super::hosting::{Hosting, worktree_hosting};
use super::tests::*;
use std::fs;

#[test]
fn a_repository_with_a_commit_hosts_worktrees_from_every_subfolder() {
    let tmp = TempDir::new("hosting-ok");
    let repo = tmp.0.join("repo");
    init_repo_with_commit(&repo);
    let sub = repo.join("packages/app");
    fs::create_dir_all(&sub).unwrap();
    assert_eq!(worktree_hosting(&repo), Hosting::Works);
    assert_eq!(worktree_hosting(&sub), Hosting::Works);

    git(&repo, &["checkout", "-b", "feat/deep"]);
    assert_eq!(worktree_hosting(&sub), Hosting::Works, "a nested branch");
    git(&repo, &["pack-refs", "--all"]);
    assert!(!repo.join(".git/refs/heads/feat/deep").exists());
    assert_eq!(worktree_hosting(&sub), Hosting::Works, "a packed branch");
    git(&repo, &["checkout", "--detach"]);
    assert_eq!(worktree_hosting(&sub), Hosting::Works, "a detached HEAD");
}

#[test]
fn a_folder_without_a_repository_or_commit_is_told_apart() {
    let tmp = TempDir::new("hosting-none");
    let plain = tmp.0.join("plain");
    fs::create_dir_all(plain.join(".git")).unwrap();
    assert_eq!(
        worktree_hosting(&plain),
        Hosting::NoRepository,
        "an empty .git folder is no repository"
    );

    let fresh = tmp.0.join("fresh");
    fs::create_dir_all(&fresh).unwrap();
    git(&fresh, &["init", "-b", "main"]);
    assert_eq!(worktree_hosting(&fresh), Hosting::NoCommit);
    git(&fresh, &["commit", "--allow-empty", "-m", "init"]);
    assert_eq!(worktree_hosting(&fresh), Hosting::Works);
    git(&fresh, &["checkout", "--orphan", "blank"]);
    assert_eq!(worktree_hosting(&fresh), Hosting::NoCommit);
}

#[test]
fn a_git_file_is_a_separate_copy_already() {
    let tmp = TempDir::new("hosting-linked");
    let main = tmp.0.join("repo");
    let linked = tmp.0.join("linked");
    init_repo_with_commit(&main);
    git(&main, &["worktree", "add", "-b", "feat", &pstr(&linked)]);
    let sub = linked.join("src");
    fs::create_dir_all(&sub).unwrap();
    assert_eq!(worktree_hosting(&linked), Hosting::GitFile);
    assert_eq!(worktree_hosting(&sub), Hosting::GitFile);
}

#[test]
fn what_cannot_be_judged_is_unknown() {
    let tmp = TempDir::new("hosting-unknown");
    assert_eq!(worktree_hosting(&tmp.0.join("gone")), Hosting::Unknown);

    let other = tmp.0.join("reftable");
    init_repo_with_commit(&other);
    fs::write(other.join(".git/HEAD"), "ref: refs/heads/.invalid\n").unwrap();
    assert_eq!(worktree_hosting(&other), Hosting::Unknown);
}

#[cfg(unix)]
#[test]
fn a_linked_git_folder_is_refused_and_a_linked_project_folder_is_followed() {
    let tmp = TempDir::new("hosting-symlink");
    let repo = tmp.0.join("repo");
    init_repo_with_commit(&repo);
    let alias = tmp.0.join("alias");
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    assert_eq!(worktree_hosting(&alias), Hosting::Works);

    let borrowed = tmp.0.join("borrowed");
    fs::create_dir_all(&borrowed).unwrap();
    std::os::unix::fs::symlink(repo.join(".git"), borrowed.join(".git")).unwrap();
    assert_eq!(worktree_hosting(&borrowed), Hosting::GitLink);
}
