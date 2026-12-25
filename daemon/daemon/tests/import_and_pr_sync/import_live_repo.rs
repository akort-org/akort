// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

const OLD_ENTRY_CAP: usize = 20_000;
const OLD_DEPTH_CAP: usize = 32;

/// A repo that breaks every limit of a recursive scan: entry count, depth, external links and unreadable dirs.
fn make_unwalkable_repo(root: &Path, outside: &Path) -> String {
    let path = make_repo(root);
    let modules = root.join("node_modules");
    std::fs::create_dir(&modules).expect("node_modules");
    for n in 0..=OLD_ENTRY_CAP {
        std::fs::File::create(modules.join(n.to_string())).expect("module file");
    }
    let deep = (0..OLD_DEPTH_CAP + 8).fold(root.join("deep"), |dir, _| dir.join("d"));
    std::fs::create_dir_all(deep).expect("deep tree");
    #[cfg(unix)]
    {
        std::fs::create_dir_all(root.join(".venv/bin")).expect("venv");
        std::os::unix::fs::symlink(outside, root.join(".venv/bin/python")).expect("external link");
        std::fs::create_dir(root.join("locked")).expect("locked dir");
        set_mode(&root.join("locked"), 0o000);
    }
    #[cfg(not(unix))]
    let _ = outside;
    path
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

#[tokio::test]
async fn a_huge_live_tree_imports_without_being_walked() {
    let (_dir, daemon) = seeded("import-live");
    let outside = TestDir::new("import-live-outside");
    let parent = TestDir::new("import-live-src");
    for kind in ["repo", "dir"] {
        let root = parent.path().join(kind);
        let path = make_unwalkable_repo(&root, outside.path());

        let id = import_id(&preview_as(&daemon, &owner(), kind, &path).await);
        std::fs::write(root.join("before-stage"), "x").expect("live write");
        assert_accepted(&stage(&daemon, &id).await);
        std::fs::write(root.join("before-commit"), "x").expect("live write");
        std::fs::write(root.join(".git/index"), "x").expect("live git write");
        assert_accepted(&commit(&daemon, &id).await);
        assert_eq!(projects_at(&daemon, &path).len(), 1, "{kind}");

        #[cfg(unix)]
        set_mode(&root.join("locked"), 0o700);
    }
    shutdown(daemon);
}

#[tokio::test]
async fn commit_refuses_a_repo_whose_git_entry_was_replaced_since_stage() {
    let (_dir, daemon) = seeded("import-git-swap");
    let parent = TestDir::new("import-git-swap-src");
    let root = parent.path().join("repo");
    let path = make_repo(&root);
    let id = import_id(&preview(&daemon, &path).await);
    assert_accepted(&stage(&daemon, &id).await);
    std::fs::rename(root.join(".git"), root.join("old-git")).expect("move .git away");
    std::fs::create_dir(root.join(".git")).expect("replacement .git");
    assert_rejected(&commit(&daemon, &id).await, IssueCode::RevisionConflict);
    assert!(projects_at(&daemon, &path).is_empty());
    shutdown(daemon);
}
