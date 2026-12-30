// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        // Windows canonicalizes to a verbatim path, which git and the workspace keys do not use.
        let base = PathBuf::from(akort_proto::strip_windows_verbatim_drive(&pstr(&base)));
        let p = base.join(format!(
            "akort-wt-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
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

/// The path as text, with the host's separators only: fixtures join parts such as `a/b`.
pub(super) fn pstr(p: &Path) -> String {
    let native: PathBuf = p.components().collect();
    native.to_str().unwrap().to_owned()
}

pub(super) fn resolve_live_linked_worktree(path: &Path) -> Option<String> {
    match inspect_git_checkout(path) {
        Ok(GitCheckoutKind::LinkedWorktree { main_repo_root }) => main_repo_root,
        _ => None,
    }
}

pub(super) fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "protocol.file.allow=always",
        ])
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

pub(super) fn init_repo_with_commit(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["commit", "--allow-empty", "-m", "init"]);
}

pub(super) fn write_gitfile(dir: &Path, body: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(".git"), body).unwrap();
}

/// Writes a `.git` file that points at `admin` below a repository that does not exist.
pub(super) fn write_dangling_gitfile(tmp: &TempDir, dir: &Path, admin: &str) {
    let missing = pstr(&tmp.0.join("missing-root"));
    write_gitfile(dir, &format!("gitdir: {missing}/{admin}\n"));
}

pub(super) fn mk_synthetic_worktree(main: &Path, wt: &Path, name: &str, rel: bool) {
    let wt_git = main.join(".git/worktrees").join(name);
    fs::create_dir_all(&wt_git).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    let target = if rel {
        format!(
            "../{}/.git/worktrees/{name}",
            main.file_name().unwrap().to_str().unwrap()
        )
    } else {
        pstr(&wt_git)
    };
    write_gitfile(wt, &format!("gitdir: {target}\n"));
    fs::write(
        wt_git.join("gitdir"),
        format!("{}\n", pstr(&wt.join(".git"))),
    )
    .unwrap();
}

#[test]
fn relative_gitdir_bounds_dangling_children_and_depth_limit() {
    let tmp = TempDir::new("synth");
    let main = tmp.0.join("repo");
    fs::create_dir_all(main.join(".git")).unwrap();
    let wt_rel = tmp.0.join("wt-rel");
    mk_synthetic_worktree(&main, &wt_rel, "rel", true);
    assert_eq!(
        resolve_live_linked_worktree(&wt_rel),
        Some(canonical_or_norm(&main))
    );
    assert!(is_linked_git_worktree_dir(&wt_rel));

    let wt_no_back = tmp.0.join("wt-no-back");
    mk_synthetic_worktree(&main, &wt_no_back, "noback", false);
    fs::remove_file(main.join(".git/worktrees/noback/gitdir")).unwrap();
    assert_eq!(
        inspect_git_checkout(&wt_no_back),
        Ok(GitCheckoutKind::Standalone)
    );
    assert!(!is_linked_git_worktree_dir(&wt_no_back));

    let wt_wrong_back = tmp.0.join("wt-wrong-back");
    let other_dir = tmp.0.join("other-dir");
    fs::create_dir_all(&other_dir).unwrap();
    mk_synthetic_worktree(&main, &wt_wrong_back, "wrongback", false);
    fs::write(
        main.join(".git/worktrees/wrongback/gitdir"),
        format!("{}\n", pstr(&other_dir.join(".git"))),
    )
    .unwrap();
    assert_eq!(
        inspect_git_checkout(&wt_wrong_back),
        Ok(GitCheckoutKind::Standalone)
    );

    let dangling = tmp.0.join("wt-dangling");
    write_dangling_gitfile(&tmp, &dangling, ".git/worktrees/w1");
    assert_eq!(
        inspect_git_checkout_direct(&dangling),
        Ok(GitCheckoutKind::DanglingLinkedWorktree)
    );
    assert!(is_linked_git_worktree_dir(&dangling));
    assert_eq!(resolve_live_linked_worktree(&dangling), None);
    assert_eq!(
        resolve_workspace_path(&pstr(&dangling), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );

    let dangling_sub = dangling.join("subdir");
    fs::create_dir_all(&dangling_sub).unwrap();
    assert_eq!(
        inspect_git_checkout(&dangling_sub),
        Ok(GitCheckoutKind::DanglingLinkedWorktree)
    );
    assert_eq!(
        inspect_git_checkout_direct(&dangling_sub),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&dangling_sub), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );
    let dangling_missing_child = dangling.join("missing/nested");
    assert_eq!(
        inspect_git_checkout(&dangling_missing_child),
        Ok(GitCheckoutKind::DanglingLinkedWorktree)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&dangling_missing_child), &[]),
        ResolvedWorkspace::LinkedWithoutParent
    );

    let dangling_mod = tmp.0.join("mod-dangling");
    write_dangling_gitfile(&tmp, &dangling_mod, ".git/modules/worktrees/separated");
    assert_eq!(
        inspect_git_checkout_direct(&dangling_mod),
        Ok(GitCheckoutKind::Standalone)
    );
    assert!(!is_linked_git_worktree_dir(&dangling_mod));
    let dangling_mod_sub = dangling_mod.join("subdir");
    fs::create_dir_all(&dangling_mod_sub).unwrap();
    assert_eq!(
        inspect_git_checkout(&dangling_mod_sub),
        Ok(GitCheckoutKind::None)
    );

    for bad in ["rel/wt", "/a/../b", "/a/./b", "/a\0b"] {
        assert_eq!(
            inspect_git_checkout(Path::new(bad)),
            Err(WorktreeIoError::InvalidMetadata)
        );
        assert_eq!(resolve_live_linked_worktree(Path::new(bad)), None);
        assert!(!is_linked_git_worktree_dir(Path::new(bad)));
    }
    let (big, esc) = (tmp.0.join("wt-big"), tmp.0.join("wt-esc"));
    write_gitfile(
        &big,
        &format!("gitdir: {}\n{}", pstr(&main), "x".repeat(9000)),
    );
    write_gitfile(
        &esc,
        "gitdir: ../../../../../../../../../../../../../../../tmp\n",
    );
    for bad_dir in [&big, &esc] {
        assert_eq!(
            inspect_git_checkout(bad_dir),
            Err(WorktreeIoError::InvalidMetadata)
        );
        assert_eq!(resolve_live_linked_worktree(bad_dir), None);
        assert!(!is_linked_git_worktree_dir(bad_dir));
    }

    let plain_deep = tmp.0.join("plain/a/b/c");
    fs::create_dir_all(&plain_deep).unwrap();
    assert_eq!(
        inspect_git_checkout_inner(&plain_deep, 2),
        Err(WorktreeIoError::DepthLimitExceeded)
    );
    assert_eq!(
        inspect_git_checkout_inner(&plain_deep.join("m1/m2/m3"), 2),
        Err(WorktreeIoError::DepthLimitExceeded)
    );
    assert_eq!(
        inspect_git_checkout_direct(&plain_deep),
        Ok(GitCheckoutKind::None)
    );
    assert_eq!(
        inspect_git_checkout_direct(&plain_deep.join("missing")),
        Ok(GitCheckoutKind::None)
    );

    let over_limit_missing = (0..=MAX_ANCESTOR_LEVELS).fold(wt_rel.clone(), |p, _| p.join("m"));
    assert_eq!(
        inspect_git_checkout(&over_limit_missing),
        Err(WorktreeIoError::DepthLimitExceeded)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&over_limit_missing), &[]),
        ResolvedWorkspace::InspectionError(WorktreeIoError::DepthLimitExceeded)
    );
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
    assert_eq!(
        inspect_git_checkout(&wt_sym_input),
        Err(WorktreeIoError::UnsafeSymlink)
    );
    assert_eq!(resolve_live_linked_worktree(&wt_sym_input), None);

    let wt_sym_dotgit = tmp.0.join("wt-sym-dotgit");
    fs::create_dir_all(&wt_sym_dotgit).unwrap();
    symlink(wt_real.join(".git"), wt_sym_dotgit.join(".git")).unwrap();
    assert_eq!(
        inspect_git_checkout(&wt_sym_dotgit),
        Err(WorktreeIoError::UnsafeSymlink)
    );
    assert_eq!(
        resolve_workspace_path(&pstr(&wt_sym_dotgit), &[]),
        ResolvedWorkspace::InspectionError(WorktreeIoError::UnsafeSymlink)
    );
    assert!(!is_linked_git_worktree_dir(&wt_sym_dotgit));

    // Symlink inside a valid parent repo must STOP upward walk rather than falling through to parent.
    let nested_bad = main.join("nested-bad");
    fs::create_dir_all(&nested_bad).unwrap();
    symlink(wt_real.join(".git"), nested_bad.join(".git")).unwrap();
    assert_eq!(
        inspect_git_checkout(&nested_bad),
        Err(WorktreeIoError::UnsafeSymlink)
    );

    // Intermediate symlink followed by `..` in `gitdir:` must be rejected without lexical collapse.
    let wt_sym_dotdot = tmp.0.join("wt-sym-dotdot");
    fs::create_dir_all(&wt_sym_dotdot).unwrap();
    let decoy = tmp.0.join("decoy");
    fs::create_dir_all(&decoy).unwrap();
    symlink(&decoy, wt_sym_dotdot.join("sym")).unwrap();
    write_gitfile(&wt_sym_dotdot, "gitdir: sym/../main/.git/worktrees/real\n");
    assert_eq!(
        inspect_git_checkout(&wt_sym_dotdot),
        Err(WorktreeIoError::UnsafeSymlink)
    );

    // Symlinked `commondir` must be rejected.
    let (wt_sym_cd, cd_real) = (tmp.0.join("wt-sym-cd"), tmp.0.join("cd-file"));
    mk_synthetic_worktree(&main, &wt_sym_cd, "sym-cd", false);
    fs::remove_file(main.join(".git/worktrees/sym-cd/commondir")).unwrap();
    fs::write(&cd_real, "../..\n").unwrap();
    symlink(&cd_real, main.join(".git/worktrees/sym-cd/commondir")).unwrap();
    assert_eq!(
        inspect_git_checkout(&wt_sym_cd),
        Err(WorktreeIoError::UnsafeSymlink)
    );

    // FIFO at `.git` must fail immediately without blocking (nonblocking open + fstat check).
    let wt_fifo = tmp.0.join("wt-fifo");
    fs::create_dir_all(&wt_fifo).unwrap();
    let status = Command::new("mkfifo")
        .arg(wt_fifo.join(".git"))
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo failed");
    assert_eq!(
        inspect_git_checkout(&wt_fifo),
        Err(WorktreeIoError::NotRegularFile)
    );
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
    assert_eq!(
        inspect_git_checkout(&wt_fifo_cd),
        Err(WorktreeIoError::NotRegularFile)
    );
}
