// SPDX-License-Identifier: AGPL-3.0-only

use super::ephemeral::resolve_workspace_path_inner;
use super::tests::*;
use super::*;
use std::fs;

#[test]
fn real_git_normal_worktree_and_deep_subdirs() {
    let tmp = TempDir::new("real-normal");
    let main = tmp.0.join("repo");
    let wt = tmp.0.join("wt-feat");
    init_repo_with_commit(&main);
    git(&main, &["worktree", "add", "-b", "feat", &pstr(&wt)]);

    let want = canonical_or_norm(&main);
    assert_eq!(inspect_git_checkout(&main), Ok(GitCheckoutKind::Standalone));
    assert!(is_standalone_git_repo_dir(&main));
    assert!(!is_linked_git_worktree_dir(&main));
    assert_eq!(resolve_live_linked_worktree(&main), None);

    assert_eq!(
        inspect_git_checkout(&wt),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(want.clone()),
        })
    );
    assert!(is_linked_git_worktree_dir(&wt));
    assert!(!is_standalone_git_repo_dir(&wt));
    assert_eq!(
        resolve_live_linked_worktree(&wt).as_deref(),
        Some(want.as_str())
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&wt), &[]),
        ResolvedWorkspace::Canonical(want.clone())
    );

    let deep18 = (0..18).fold(wt.clone(), |p, i| p.join(format!("d{i}")));
    fs::create_dir_all(&deep18).unwrap();
    assert_eq!(
        resolve_live_linked_worktree(&deep18).as_deref(),
        Some(want.as_str())
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&deep18), &[]),
        ResolvedWorkspace::Canonical(want.clone())
    );
    assert!(!is_linked_git_worktree_dir(&deep18));

    let deep64 = (0..MAX_ANCESTOR_LEVELS).fold(wt.clone(), |p, _| p.join("a"));
    let deep65 = deep64.join("a");
    fs::create_dir_all(&deep65).unwrap();
    assert_eq!(
        resolve_live_linked_worktree(&deep64).as_deref(),
        Some(want.as_str())
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&deep64), &[]),
        ResolvedWorkspace::Canonical(want)
    );
    assert_eq!(
        inspect_git_checkout(&deep65),
        Err(WorktreeIoError::DepthLimitExceeded)
    );
    assert_eq!(resolve_live_linked_worktree(&deep65), None);
    assert_eq!(
        resolve_workspace_path(&pstr(&deep65), &[]),
        ResolvedWorkspace::InspectionError(WorktreeIoError::DepthLimitExceeded)
    );
}

#[test]
fn real_git_bare_and_separate_git_dir_layouts() {
    let tmp = TempDir::new("real-bare-sep");
    let seed = tmp.0.join("seed");
    let bare = tmp.0.join("bare.git");
    let bare_wt = tmp.0.join("bare-wt");
    init_repo_with_commit(&seed);
    git(&tmp.0, &["clone", "--bare", &pstr(&seed), &pstr(&bare)]);
    git(
        &bare,
        &["worktree", "add", "-b", "wt-branch", &pstr(&bare_wt)],
    );

    assert_eq!(
        inspect_git_checkout(&bare_wt),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: None,
        })
    );
    assert!(is_linked_git_worktree_dir(&bare_wt));
    assert!(!is_standalone_git_repo_dir(&bare_wt));
    assert_eq!(resolve_live_linked_worktree(&bare_wt), None);
    assert_eq!(
        resolve_workspace_path(&pstr(&bare_wt), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );

    let sep_git = tmp.0.join("external-gitdir");
    let sep_main = tmp.0.join("sep-main");
    let sep_wt = tmp.0.join("sep-wt");
    fs::create_dir_all(&sep_main).unwrap();
    git(
        &sep_main,
        &["init", "-b", "main", "--separate-git-dir", &pstr(&sep_git)],
    );
    git(&sep_main, &["commit", "--allow-empty", "-m", "init"]);
    git(
        &sep_main,
        &["worktree", "add", "-b", "feat", &pstr(&sep_wt)],
    );

    assert_eq!(
        inspect_git_checkout(&sep_main),
        Ok(GitCheckoutKind::Standalone)
    );
    assert!(is_standalone_git_repo_dir(&sep_main));
    assert!(!is_linked_git_worktree_dir(&sep_main));
    assert_eq!(
        resolve_workspace_path(&pstr(&sep_main), &[]),
        ResolvedWorkspace::Canonical(canonical_or_norm(&sep_main))
    );

    assert_eq!(
        inspect_git_checkout(&sep_wt),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: None,
        })
    );
    assert!(is_linked_git_worktree_dir(&sep_wt));
    assert_eq!(
        resolve_workspace_path(&pstr(&sep_wt), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );
}

#[test]
fn real_git_submodule_named_worktrees_separated_is_standalone() {
    let tmp = TempDir::new("real-submod");
    let upstream = tmp.0.join("sub-upstream");
    let host = tmp.0.join("host");
    init_repo_with_commit(&upstream);
    init_repo_with_commit(&host);
    git(
        &host,
        &["submodule", "add", &pstr(&upstream), "worktrees/separated"],
    );

    let submod = host.join("worktrees/separated");
    assert_eq!(
        inspect_git_checkout(&submod),
        Ok(GitCheckoutKind::Standalone)
    );
    assert!(is_standalone_git_repo_dir(&submod));
    assert!(!is_linked_git_worktree_dir(&submod));
    assert_eq!(resolve_live_linked_worktree(&submod), None);
    assert_eq!(
        resolve_workspace_path(&pstr(&submod), &[]),
        ResolvedWorkspace::Canonical(canonical_or_norm(&submod))
    );
}

#[test]
fn independent_repo_inside_dot_worktrees_is_not_folded() {
    let tmp = TempDir::new("indep-repo");
    let outer = tmp.0.join("outer");
    let inner = outer.join(".worktrees/independent");
    init_repo_with_commit(&outer);
    init_repo_with_commit(&inner);

    let outer_c = canonical_or_norm(&outer);
    let inner_c = canonical_or_norm(&inner);
    assert_eq!(
        inspect_git_checkout(&inner),
        Ok(GitCheckoutKind::Standalone)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&inner), std::slice::from_ref(&outer_c)),
        ResolvedWorkspace::Canonical(inner_c)
    );

    let existing_sub = inner.join("existing-sub");
    fs::create_dir_all(&existing_sub).unwrap();
    let deleted_sub = inner.join("deleted-sub");
    for sub in [&existing_sub, &deleted_sub] {
        assert_eq!(inspect_git_checkout(sub), Ok(GitCheckoutKind::Standalone));
        assert_eq!(
            resolve_workspace_path(&pstr(sub), std::slice::from_ref(&outer_c)),
            ResolvedWorkspace::Canonical(canonical_or_norm(sub))
        );
    }

    let deleted_wt = outer.join(".worktrees/deleted-wt");
    assert_eq!(inspect_git_checkout(&deleted_wt), Ok(GitCheckoutKind::None));
    assert_eq!(
        resolve_workspace_path(&pstr(&deleted_wt), std::slice::from_ref(&outer_c)),
        ResolvedWorkspace::Canonical(outer_c.clone())
    );

    // Also verify deleted `.claude/worktrees` child when `.claude` exists but `worktrees` does not.
    fs::create_dir_all(outer.join(".claude")).unwrap();
    let deleted_claude_wt = outer.join(".claude/worktrees/deleted-wt");
    assert_eq!(
        inspect_git_checkout(&deleted_claude_wt),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&deleted_claude_wt), std::slice::from_ref(&outer_c)),
        ResolvedWorkspace::Canonical(outer_c)
    );
}

#[test]
fn deleted_child_in_live_worktree_and_ephemeral_boundaries() {
    let tmp = TempDir::new("deleted-child");
    let main = tmp.0.join("repo");
    let wt = tmp.0.join("wt-live");
    init_repo_with_commit(&main);
    git(&main, &["worktree", "add", "-b", "feat", &pstr(&wt)]);
    let want = canonical_or_norm(&main);

    let deleted_sub = wt.join("deleted/nested");
    assert_eq!(
        inspect_git_checkout(&deleted_sub),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(want.clone()),
        })
    );
    assert_eq!(
        inspect_git_checkout_direct(&deleted_sub),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&deleted_sub), &[]),
        ResolvedWorkspace::Canonical(want.clone())
    );

    let deleted_claude = main.join(".claude/worktrees/deleted-wt");
    assert_eq!(
        inspect_git_checkout(&deleted_claude),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&deleted_claude), &[]),
        ResolvedWorkspace::Canonical(want.clone())
    );

    let existing_nonrepo = main.join(".worktrees/nonrepo");
    fs::create_dir_all(&existing_nonrepo).unwrap();
    assert_eq!(
        inspect_git_checkout(&existing_nonrepo),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&existing_nonrepo), &[]),
        ResolvedWorkspace::Canonical(want.clone())
    );

    let indep_src = main.join(".worktrees/independent/src");
    init_repo_with_commit(indep_src.parent().unwrap());
    fs::create_dir_all(&indep_src).unwrap();
    assert_eq!(
        inspect_git_checkout(&indep_src),
        Ok(GitCheckoutKind::Standalone)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&indep_src), &[want]),
        ResolvedWorkspace::Canonical(canonical_or_norm(&indep_src))
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let decoy = tmp.0.join("decoy");
        fs::create_dir_all(&decoy).unwrap();
        symlink(&decoy, wt.join("sym-dir")).unwrap();
        let through_sym = wt.join("sym-dir/deleted-sub");
        assert_eq!(
            inspect_git_checkout(&through_sym),
            Err(WorktreeIoError::UnsafeSymlink)
        );
        assert_eq!(
            resolve_workspace_path(&pstr(&through_sym), &[]),
            ResolvedWorkspace::InspectionError(WorktreeIoError::UnsafeSymlink)
        );
    }
}

#[test]
fn real_git_bare_repo_named_dot_git_and_bare_config_parser() {
    let tmp = TempDir::new("bare-dotgit");
    let seed = tmp.0.join("seed");
    let holder = tmp.0.join("holder");
    let bare_dot_git = holder.join(".git");
    let wt = tmp.0.join("bare-dotgit-wt");
    init_repo_with_commit(&seed);
    fs::create_dir_all(&holder).unwrap();
    git(
        &holder,
        &["init", "--bare", "-b", "main", &pstr(&bare_dot_git)],
    );
    git(&seed, &["push", &pstr(&bare_dot_git), "main"]);
    git(
        &bare_dot_git,
        &["worktree", "add", "-b", "wt-bare", &pstr(&wt)],
    );

    assert_eq!(
        inspect_git_checkout(&wt),
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: None,
        })
    );
    assert_eq!(resolve_live_linked_worktree(&wt), None);
    assert_eq!(
        resolve_workspace_path(&pstr(&wt), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );

    for (cfg, want) in [
        ("[core]\n\tbare = true\n", true),
        ("[CORE]\n\tBARE = YES # comment\n", true),
        ("[core]\n\tbare = \"on\" ; comment\n", true),
        ("[core]\n\tbare = 1\n", true),
        ("[core] bare = true\n", true),
        ("[core]\n\tbare = true\n[core]\n\tbare = false\n", false),
        ("[core]\n\tbare = false\n[core]\n\tbare = true\n", true),
        ("[core]\n\t# bare = true\n\t; bare = true\n", false),
        ("[branch \"main\"]\n\tbare = true\n", false),
        ("[core \"sub\"]\n\tbare = true\n", false),
    ] {
        assert_eq!(is_bare_git_config(cfg), want, "cfg: {cfg:?}");
    }
}

#[test]
fn collect_known_workspace_roots_filters_ephemeral_and_errors() {
    let tmp = TempDir::new("collect-roots");
    let home = tmp.0.join("home");
    let proj_widget = home.join("projects/widget");
    let archive_widget = home.join("archive/widget");
    init_repo_with_commit(&proj_widget);
    fs::create_dir_all(&archive_widget).unwrap();

    let deleted_t3 = format!("{}/.t3/worktrees/widget/t3-abc", pstr(&home));
    let archive_str = pstr(&archive_widget);
    let known = collect_known_workspace_roots([deleted_t3.as_str(), archive_str.as_str()]);
    assert_eq!(known, vec![archive_str.clone()]);
    assert_eq!(
        resolve_workspace_path_inner(&deleted_t3, &known, &[pstr(&home)]),
        ResolvedWorkspace::Canonical(archive_str.clone())
    );

    let wt = tmp.0.join("wt-proj");
    git(&proj_widget, &["worktree", "add", "-b", "w1", &pstr(&wt)]);
    let dangling = tmp.0.join("wt-dangling");
    write_gitfile(
        &dangling,
        "gitdir: /nonexistent-akort-root/.git/worktrees/w1\n",
    );
    let bad = tmp.0.join("wt-bad");
    write_gitfile(&bad, "not-a-gitdir\n");
    let (wt_s, dang_s, bad_s, proj_c) = (
        pstr(&wt),
        pstr(&dangling),
        pstr(&bad),
        canonical_or_norm(&proj_widget),
    );
    let collected = collect_known_workspace_roots([
        deleted_t3.as_str(),
        wt_s.as_str(),
        proj_c.as_str(),
        dang_s.as_str(),
        bad_s.as_str(),
        archive_str.as_str(),
        "rel/ignored",
    ]);
    assert_eq!(collected, vec![proj_c, archive_str]);
}
