// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let p = base.join(format!("akort-wt-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pstr(p: &Path) -> String {
    p.to_str().unwrap().to_owned()
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "protocol.file.allow=always"])
        .args(args)
        .output()
        .expect("git binary must be available");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo_with_commit(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["commit", "--allow-empty", "-m", "init"]);
}

fn write_gitfile(dir: &Path, body: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(".git"), body).unwrap();
}

fn mk_synthetic_worktree(main: &Path, wt: &Path, name: &str, rel: bool) {
    let wt_git = main.join(".git/worktrees").join(name);
    fs::create_dir_all(&wt_git).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    let target = if rel {
        format!("../{}/.git/worktrees/{name}", main.file_name().unwrap().to_str().unwrap())
    } else {
        pstr(&wt_git)
    };
    write_gitfile(wt, &format!("gitdir: {target}\n"));
    fs::write(wt_git.join("gitdir"), format!("{}\n", pstr(&wt.join(".git")))).unwrap();
}

#[test]
fn real_git_normal_worktree_and_subdirs() {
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
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: Some(want.clone()) })
    );
    assert!(is_linked_git_worktree_dir(&wt));
    assert!(!is_standalone_git_repo_dir(&wt));
    assert_eq!(resolve_live_linked_worktree(&wt).as_deref(), Some(want.as_str()));
    assert_eq!(resolve_workspace_path(&pstr(&wt), &[]), ResolvedWorkspace::Canonical(want.clone()));

    let deep16 = (0..16).fold(wt.clone(), |p, i| p.join(format!("d{i}")));
    let deep17 = deep16.join("d16");
    fs::create_dir_all(&deep17).unwrap();
    assert_eq!(resolve_live_linked_worktree(&deep16).as_deref(), Some(want.as_str()));
    assert!(!is_linked_git_worktree_dir(&deep16));
    assert_eq!(resolve_live_linked_worktree(&deep17), None);
}

#[test]
fn real_git_bare_and_separate_git_dir_layouts() {
    let tmp = TempDir::new("real-bare-sep");
    let seed = tmp.0.join("seed");
    let bare = tmp.0.join("bare.git");
    let bare_wt = tmp.0.join("bare-wt");
    init_repo_with_commit(&seed);
    git(&tmp.0, &["clone", "--bare", &pstr(&seed), &pstr(&bare)]);
    git(&bare, &["worktree", "add", "-b", "wt-branch", &pstr(&bare_wt)]);

    assert_eq!(
        inspect_git_checkout(&bare_wt),
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: None })
    );
    assert!(is_linked_git_worktree_dir(&bare_wt));
    assert!(!is_standalone_git_repo_dir(&bare_wt));
    assert_eq!(resolve_live_linked_worktree(&bare_wt), None);
    assert_eq!(resolve_workspace_path(&pstr(&bare_wt), &[]), ResolvedWorkspace::LinkedWithoutParent);

    let sep_git = tmp.0.join("external-gitdir");
    let sep_main = tmp.0.join("sep-main");
    let sep_wt = tmp.0.join("sep-wt");
    fs::create_dir_all(&sep_main).unwrap();
    git(&sep_main, &["init", "-b", "main", "--separate-git-dir", &pstr(&sep_git)]);
    git(&sep_main, &["commit", "--allow-empty", "-m", "init"]);
    git(&sep_main, &["worktree", "add", "-b", "feat", &pstr(&sep_wt)]);

    assert_eq!(inspect_git_checkout(&sep_main), Ok(GitCheckoutKind::Standalone));
    assert!(is_standalone_git_repo_dir(&sep_main));
    assert!(!is_linked_git_worktree_dir(&sep_main));
    assert_eq!(
        resolve_workspace_path(&pstr(&sep_main), &[]),
        ResolvedWorkspace::Canonical(canonical_or_norm(&sep_main))
    );

    assert_eq!(
        inspect_git_checkout(&sep_wt),
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: None })
    );
    assert!(is_linked_git_worktree_dir(&sep_wt));
    assert_eq!(resolve_workspace_path(&pstr(&sep_wt), &[]), ResolvedWorkspace::LinkedWithoutParent);
}

#[test]
fn real_git_submodule_named_worktrees_separated_is_standalone() {
    let tmp = TempDir::new("real-submod");
    let upstream = tmp.0.join("sub-upstream");
    let host = tmp.0.join("host");
    init_repo_with_commit(&upstream);
    init_repo_with_commit(&host);
    git(&host, &["submodule", "add", &pstr(&upstream), "worktrees/separated"]);

    let submod = host.join("worktrees/separated");
    assert_eq!(inspect_git_checkout(&submod), Ok(GitCheckoutKind::Standalone));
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
    assert_eq!(inspect_git_checkout(&inner), Ok(GitCheckoutKind::Standalone));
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
    assert_eq!(inspect_git_checkout(&deleted_claude_wt), Ok(GitCheckoutKind::None));
    assert_eq!(
        resolve_workspace_path(&pstr(&deleted_claude_wt), std::slice::from_ref(&outer_c)),
        ResolvedWorkspace::Canonical(outer_c)
    );
}

#[test]
fn relative_gitdir_bounds_dangling_and_missing_backlinks() {
    let tmp = TempDir::new("synth");
    let main = tmp.0.join("repo");
    fs::create_dir_all(main.join(".git")).unwrap();
    let wt_rel = tmp.0.join("wt-rel");
    mk_synthetic_worktree(&main, &wt_rel, "rel", true);
    assert_eq!(resolve_live_linked_worktree(&wt_rel), Some(canonical_or_norm(&main)));
    assert!(is_linked_git_worktree_dir(&wt_rel));

    let wt_no_back = tmp.0.join("wt-no-back");
    mk_synthetic_worktree(&main, &wt_no_back, "noback", false);
    fs::remove_file(main.join(".git/worktrees/noback/gitdir")).unwrap();
    assert_eq!(inspect_git_checkout(&wt_no_back), Ok(GitCheckoutKind::Standalone));
    assert!(!is_linked_git_worktree_dir(&wt_no_back));

    let wt_wrong_back = tmp.0.join("wt-wrong-back");
    let other_dir = tmp.0.join("other-dir");
    fs::create_dir_all(&other_dir).unwrap();
    mk_synthetic_worktree(&main, &wt_wrong_back, "wrongback", false);
    fs::write(main.join(".git/worktrees/wrongback/gitdir"), format!("{}\n", pstr(&other_dir.join(".git")))).unwrap();
    assert_eq!(inspect_git_checkout(&wt_wrong_back), Ok(GitCheckoutKind::Standalone));

    let dangling = tmp.0.join("wt-dangling");
    write_gitfile(&dangling, "gitdir: /nonexistent-akort-root/.git/worktrees/w1\n");
    assert_eq!(inspect_git_checkout_direct(&dangling), Ok(GitCheckoutKind::DanglingLinkedWorktree));
    assert!(is_linked_git_worktree_dir(&dangling));
    assert_eq!(resolve_live_linked_worktree(&dangling), None);
    assert_eq!(resolve_workspace_path(&pstr(&dangling), &[]), ResolvedWorkspace::LinkedWithoutParent);

    let dangling_mod = tmp.0.join("mod-dangling");
    write_gitfile(&dangling_mod, "gitdir: /nonexistent-akort-root/.git/modules/worktrees/separated\n");
    assert_eq!(inspect_git_checkout_direct(&dangling_mod), Ok(GitCheckoutKind::Standalone));
    assert!(!is_linked_git_worktree_dir(&dangling_mod));

    for bad in ["rel/wt", "/a/../b", "/a/./b", "/a\0b"] {
        assert_eq!(inspect_git_checkout(Path::new(bad)), Err(WorktreeIoError::InvalidMetadata));
        assert_eq!(resolve_live_linked_worktree(Path::new(bad)), None);
        assert!(!is_linked_git_worktree_dir(Path::new(bad)));
    }
    let (big, esc) = (tmp.0.join("wt-big"), tmp.0.join("wt-esc"));
    write_gitfile(&big, &format!("gitdir: {}\n{}", pstr(&main), "x".repeat(9000)));
    write_gitfile(&esc, "gitdir: ../../../../../../../../../../../../../../../tmp\n");
    for bad_dir in [&big, &esc] {
        assert_eq!(inspect_git_checkout(bad_dir), Err(WorktreeIoError::InvalidMetadata));
        assert_eq!(resolve_live_linked_worktree(bad_dir), None);
        assert!(!is_linked_git_worktree_dir(bad_dir));
    }
}

#[cfg(unix)]
#[test]
fn unix_symlink_dotdot_and_fifo_security() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("unix-sec");
    let main = tmp.0.join("main");
    fs::create_dir_all(main.join(".git")).unwrap();

    let wt_real = tmp.0.join("wt-real");
    mk_synthetic_worktree(&main, &wt_real, "real", false);

    let wt_sym_input = tmp.0.join("wt-sym-input");
    symlink(&wt_real, &wt_sym_input).unwrap();
    assert_eq!(inspect_git_checkout(&wt_sym_input), Err(WorktreeIoError::UnsafeSymlink));
    assert_eq!(resolve_live_linked_worktree(&wt_sym_input), None);

    let wt_sym_dotgit = tmp.0.join("wt-sym-dotgit");
    fs::create_dir_all(&wt_sym_dotgit).unwrap();
    symlink(wt_real.join(".git"), wt_sym_dotgit.join(".git")).unwrap();
    assert_eq!(inspect_git_checkout(&wt_sym_dotgit), Err(WorktreeIoError::UnsafeSymlink));
    assert_eq!(
        resolve_workspace_path(&pstr(&wt_sym_dotgit), &[]),
        ResolvedWorkspace::InspectionError(WorktreeIoError::UnsafeSymlink)
    );
    assert!(!is_linked_git_worktree_dir(&wt_sym_dotgit));

    // Symlink inside a valid parent repo must STOP upward walk rather than falling through to parent.
    let nested_bad = main.join("nested-bad");
    fs::create_dir_all(&nested_bad).unwrap();
    symlink(wt_real.join(".git"), nested_bad.join(".git")).unwrap();
    assert_eq!(inspect_git_checkout(&nested_bad), Err(WorktreeIoError::UnsafeSymlink));

    // Intermediate symlink followed by `..` in `gitdir:` must be rejected without lexical collapse.
    let wt_sym_dotdot = tmp.0.join("wt-sym-dotdot");
    fs::create_dir_all(&wt_sym_dotdot).unwrap();
    let decoy = tmp.0.join("decoy");
    fs::create_dir_all(&decoy).unwrap();
    symlink(&decoy, wt_sym_dotdot.join("sym")).unwrap();
    write_gitfile(&wt_sym_dotdot, "gitdir: sym/../main/.git/worktrees/real\n");
    assert_eq!(inspect_git_checkout(&wt_sym_dotdot), Err(WorktreeIoError::UnsafeSymlink));

    // Symlinked `commondir` must be rejected.
    let (wt_sym_cd, cd_real) = (tmp.0.join("wt-sym-cd"), tmp.0.join("cd-file"));
    mk_synthetic_worktree(&main, &wt_sym_cd, "sym-cd", false);
    fs::remove_file(main.join(".git/worktrees/sym-cd/commondir")).unwrap();
    fs::write(&cd_real, "../..\n").unwrap();
    symlink(&cd_real, main.join(".git/worktrees/sym-cd/commondir")).unwrap();
    assert_eq!(inspect_git_checkout(&wt_sym_cd), Err(WorktreeIoError::UnsafeSymlink));

    // FIFO at `.git` must fail immediately without blocking (nonblocking open + fstat check).
    let wt_fifo = tmp.0.join("wt-fifo");
    fs::create_dir_all(&wt_fifo).unwrap();
    let status = Command::new("mkfifo").arg(wt_fifo.join(".git")).status().unwrap();
    assert!(status.success(), "mkfifo failed");
    assert_eq!(inspect_git_checkout(&wt_fifo), Err(WorktreeIoError::NotRegularFile));
    assert_eq!(
        resolve_workspace_path(&pstr(&wt_fifo), &[]),
        ResolvedWorkspace::InspectionError(WorktreeIoError::NotRegularFile)
    );
    assert!(!is_linked_git_worktree_dir(&wt_fifo));
    assert_eq!(resolve_live_linked_worktree(&wt_fifo), None);

    // FIFO at `commondir` must also fail immediately without blocking.
    let wt_fifo_cd = tmp.0.join("wt-fifo-cd");
    mk_synthetic_worktree(&main, &wt_fifo_cd, "fifo-cd", false);
    let cd_path = main.join(".git/worktrees/fifo-cd/commondir");
    fs::remove_file(&cd_path).unwrap();
    let status = Command::new("mkfifo").arg(&cd_path).status().unwrap();
    assert!(status.success(), "mkfifo commondir failed");
    assert_eq!(inspect_git_checkout(&wt_fifo_cd), Err(WorktreeIoError::NotRegularFile));
}

#[test]
fn workspace_basename_handles_posix_windows_and_roots() {
    for (input, want) in [
        ("/home/dev/akort", Some("akort")),
        ("/home/dev/akort///", Some("akort")),
        (r"C:\Users\dev\akort", Some("akort")),
        (r"C:\Users\dev\akort\", Some("akort")),
        (r"\\?\C:\Users\dev\akort", Some("akort")),
        ("/", None),
        ("///", None),
        (r"C:\", None),
        ("C:/", None),
        ("C:", None),
        (r"\\?\C:\", None),
        ("", None),
        ("/a/b/..", None),
    ] {
        assert_eq!(workspace_basename(input), want, "input: {input:?}");
    }
}

#[test]
fn ephemeral_heuristics_require_credible_repos_t3_prefix_and_unambiguous_codex() {
    for ok in [
        "/p/ak/.claude/worktrees/wt1",
        "/p/ak/.claude/worktrees/wt1/sub",
        "/h/.worktrees/ak/wt1",
        "/h/.t3/worktrees/ak/t3-1",
        "/h/.codex/worktrees/ab12/ak",
        r"C:\Users\dev\.t3\worktrees\ak\wt1",
    ] {
        assert!(is_ephemeral_worktree_path(ok), "expected ephemeral: {ok}");
    }
    for no in ["/p/ak/.claude/worktrees", "/h/.worktrees", "/h/.t3/worktrees/", "/p/akort", "rel/.worktrees/wt1"] {
        assert!(!is_ephemeral_worktree_path(no), "expected non-ephemeral: {no}");
    }

    let tmp = TempDir::new("ephem");
    let home = tmp.0.join("home-sim");
    let repo_p = home.join("projects/demo-x");
    let sibling_repo = home.join("direct-repo");
    let plain_dir = tmp.0.join("plain-ws");
    let plain_sibling = home.join("plain-sib");
    fs::create_dir_all(repo_p.join(".git")).unwrap();
    fs::create_dir_all(sibling_repo.join(".git")).unwrap();
    fs::create_dir_all(&plain_dir).unwrap();
    fs::create_dir_all(&plain_sibling).unwrap();

    let (env_h, repo_c, sib_c) = (vec![pstr(&home)], canonical_or_norm(&repo_p), canonical_or_norm(&sibling_repo));
    let res = |raw: &str, known: &[String]| resolve_workspace_path_inner(raw, known, &env_h);
    let (h, rp, pd) = (pstr(&home), pstr(&repo_p), pstr(&plain_dir));
    let dup = vec!["/a/same-repo".to_owned(), "/b/same-repo".to_owned()];
    let two_distinct = vec!["/p/repo-a".to_owned(), "/p/repo-b".to_owned()];

    for (raw, known, want) in [
        (format!("{h}/.claude/worktrees/wt1"), &[][..], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{pd}/.claude/worktrees/wt1"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{rp}/.claude/worktrees/wt1/sub"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
        (format!("{rp}/.worktrees/feat"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
        (format!("{pd}/.worktrees/feat"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.worktrees/direct-repo/wt1"), &[], ResolvedWorkspace::Canonical(sib_c)),
        (format!("{h}/.worktrees/plain-sib/wt1"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.worktrees/demo-x/wt1"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
        (format!("{h}/.worktrees/orphan"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.t3/worktrees/demo-x/t3-abc"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
        (format!("{h}/.t3/worktrees/demo-x/not-t3"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.t3/worktrees/demo-x/t3-"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.t3/worktrees/demo-x"), &[], ResolvedWorkspace::UnresolvedEphemeral),
        (format!("{h}/.codex/worktrees/deadbeef/demo-x/src"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
        ("/h/.t3/worktrees/same-repo/t3-1".into(), &dup, ResolvedWorkspace::UnresolvedEphemeral),
        ("/h/.codex/worktrees/same-repo/demo-x".into(), &dup, ResolvedWorkspace::UnresolvedEphemeral),
        ("/h/.codex/worktrees/repo-a/repo-b".into(), &two_distinct, ResolvedWorkspace::UnresolvedEphemeral),
        ("/h/.codex/worktrees/repo-a/repo-a".into(), &two_distinct, ResolvedWorkspace::Canonical("/p/repo-a".into())),
        (
            r"C:\Users\dev\.t3\worktrees\akort\t3-abc".into(),
            &[r"C:\code\akort".into()],
            ResolvedWorkspace::Canonical(r"C:\code\akort".into()),
        ),
    ] {
        assert_eq!(res(&raw, known), want, "case {raw}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias = tmp.0.join("alias-dir/demo-x");
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        symlink(&repo_p, &alias).unwrap();
        let t3_std = format!("{h}/.t3/worktrees/demo-x/t3-abc");
        assert_eq!(res(&t3_std, &[pstr(&alias), repo_c.clone()]), ResolvedWorkspace::Canonical(pstr(&alias)));
        let live_wt = tmp.0.join("live-wt-pref");
        mk_synthetic_worktree(&repo_p, &live_wt, "pref", false);
        assert_eq!(
            resolve_workspace_path(&pstr(&live_wt), &[pstr(&alias)]),
            ResolvedWorkspace::Canonical(pstr(&alias))
        );
    }
    assert_eq!(resolve_workspace_path("/plain/repo/", &[]), ResolvedWorkspace::Canonical("/plain/repo".into()));
    assert_eq!(resolve_workspace_path("  rel/path  ", &[]), ResolvedWorkspace::Canonical("rel/path".into()));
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
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: Some(want.clone()) })
    );
    assert_eq!(inspect_git_checkout_direct(&deleted_sub), Ok(GitCheckoutKind::None));
    assert_eq!(resolve_workspace_path(&pstr(&deleted_sub), &[]), ResolvedWorkspace::Canonical(want.clone()));

    let deleted_claude = main.join(".claude/worktrees/deleted-wt");
    assert_eq!(inspect_git_checkout(&deleted_claude), Ok(GitCheckoutKind::None));
    assert_eq!(resolve_workspace_path(&pstr(&deleted_claude), &[]), ResolvedWorkspace::Canonical(want.clone()));

    let existing_nonrepo = main.join(".worktrees/nonrepo");
    fs::create_dir_all(&existing_nonrepo).unwrap();
    assert_eq!(inspect_git_checkout(&existing_nonrepo), Ok(GitCheckoutKind::None));
    assert_eq!(resolve_workspace_path(&pstr(&existing_nonrepo), &[]), ResolvedWorkspace::Canonical(want.clone()));

    let indep_src = main.join(".worktrees/independent/src");
    init_repo_with_commit(indep_src.parent().unwrap());
    fs::create_dir_all(&indep_src).unwrap();
    assert_eq!(inspect_git_checkout(&indep_src), Ok(GitCheckoutKind::Standalone));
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
        assert_eq!(inspect_git_checkout(&through_sym), Err(WorktreeIoError::UnsafeSymlink));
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
    git(&holder, &["init", "--bare", "-b", "main", &pstr(&bare_dot_git)]);
    git(&seed, &["push", &pstr(&bare_dot_git), "main"]);
    git(&bare_dot_git, &["worktree", "add", "-b", "wt-bare", &pstr(&wt)]);

    assert_eq!(inspect_git_checkout(&wt), Ok(GitCheckoutKind::LinkedWorktree { main_repo_root: None }));
    assert_eq!(resolve_live_linked_worktree(&wt), None);
    assert_eq!(resolve_workspace_path(&pstr(&wt), &[]), ResolvedWorkspace::LinkedWithoutParent);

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
    write_gitfile(&dangling, "gitdir: /nonexistent-akort-root/.git/worktrees/w1\n");
    let bad = tmp.0.join("wt-bad");
    write_gitfile(&bad, "not-a-gitdir\n");
    let (wt_s, dang_s, bad_s, proj_c) = (pstr(&wt), pstr(&dangling), pstr(&bad), canonical_or_norm(&proj_widget));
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
