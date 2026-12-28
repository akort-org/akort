// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use sha2::{Digest, Sha256};

use super::ephemeral::resolve_workspace_path_inner;
use super::tests::*;
use super::*;

#[test]
fn workspace_basename_and_deterministic_project_keys() {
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

    let hash8 = |s: &str| {
        let d = Sha256::digest(s.as_bytes());
        format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
    };

    let (k1, t1) = deterministic_cwd_project_key("/home/dev/My App_1");
    assert_eq!(k1, format!("my-app_1-{}", hash8("/home/dev/My App_1")));
    assert_eq!(t1, "My App_1");

    let (k_root, t_root) = deterministic_cwd_project_key("/");
    assert_eq!(k_root, format!("workspace-{}", hash8("/")));
    assert_eq!(t_root, "/");

    let (k_sym, t_sym) = deterministic_cwd_project_key("/home/dev/!!!");
    assert_eq!(k_sym, format!("workspace-{}", hash8("/home/dev/!!!")));
    assert_eq!(t_sym, "!!!");

    assert_eq!(legacy_posix_cwd_project_key("/home/dev/horizonmc"), None);
    assert_eq!(legacy_posix_cwd_project_key("/"), None);

    let win = r"C:\Users\dev\horizonmc";
    let (wk, wt) = deterministic_cwd_project_key(win);
    assert_eq!(wk, format!("horizonmc-{}", hash8(win)));
    assert_eq!(wt, "horizonmc");

    #[cfg(unix)]
    assert_eq!(
        legacy_posix_cwd_project_key(win),
        Some(format!("c--users-dev-horizonmc-{}", hash8(win)))
    );
    #[cfg(windows)]
    assert_eq!(legacy_posix_cwd_project_key(win), None);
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
    for no in [
        "/p/ak/.claude/worktrees",
        "/h/.worktrees",
        "/h/.t3/worktrees/",
        "/p/akort",
        "rel/.worktrees/wt1",
    ] {
        assert!(
            !is_ephemeral_worktree_path(no),
            "expected non-ephemeral: {no}"
        );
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

    let (env_h, repo_c, sib_c) = (
        vec![pstr(&home)],
        canonical_or_norm(&repo_p),
        canonical_or_norm(&sibling_repo),
    );
    let res = |raw: &str, known: &[String]| resolve_workspace_path_inner(raw, known, &env_h);
    let (h, rp, pd) = (pstr(&home), pstr(&repo_p), pstr(&plain_dir));
    let dup = vec!["/a/same-repo".to_owned(), "/b/same-repo".to_owned()];
    let two_distinct = vec!["/p/repo-a".to_owned(), "/p/repo-b".to_owned()];

    for (raw, known, want) in [
        (
            format!("{h}/.claude/worktrees/wt1"),
            &[][..],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{pd}/.claude/worktrees/wt1"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{rp}/.claude/worktrees/wt1/sub"),
            &[],
            ResolvedWorkspace::Canonical(repo_c.clone()),
        ),
        (
            format!("{rp}/.worktrees/feat"),
            &[],
            ResolvedWorkspace::Canonical(repo_c.clone()),
        ),
        (
            format!("{pd}/.worktrees/feat"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.worktrees/direct-repo/wt1"),
            &[],
            ResolvedWorkspace::Canonical(sib_c),
        ),
        (
            format!("{h}/.worktrees/plain-sib/wt1"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.worktrees/demo-x/wt1"),
            &[],
            ResolvedWorkspace::Canonical(repo_c.clone()),
        ),
        (
            format!("{h}/.worktrees/orphan"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.t3/worktrees/demo-x/t3-abc"),
            &[],
            ResolvedWorkspace::Canonical(repo_c.clone()),
        ),
        (
            format!("{h}/.t3/worktrees/demo-x/not-t3"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.t3/worktrees/demo-x/t3-"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.t3/worktrees/demo-x"),
            &[],
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            format!("{h}/.codex/worktrees/deadbeef/demo-x/src"),
            &[],
            ResolvedWorkspace::Canonical(repo_c.clone()),
        ),
        (
            "/h/.t3/worktrees/same-repo/t3-1".into(),
            &dup,
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            "/h/.codex/worktrees/same-repo/demo-x".into(),
            &dup,
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            "/h/.codex/worktrees/repo-a/repo-b".into(),
            &two_distinct,
            ResolvedWorkspace::UnresolvedEphemeral,
        ),
        (
            "/h/.codex/worktrees/repo-a/repo-a".into(),
            &two_distinct,
            ResolvedWorkspace::Canonical("/p/repo-a".into()),
        ),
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
        assert_eq!(
            res(&t3_std, &[pstr(&alias), repo_c.clone()]),
            ResolvedWorkspace::Canonical(pstr(&alias))
        );
        let live_wt = tmp.0.join("live-wt-pref");
        mk_synthetic_worktree(&repo_p, &live_wt, "pref", false);
        assert_eq!(
            resolve_workspace_path(&pstr(&live_wt), &[pstr(&alias)]),
            ResolvedWorkspace::Canonical(pstr(&alias))
        );
    }
    assert_eq!(
        resolve_workspace_path("/plain/repo/", &[]),
        ResolvedWorkspace::Canonical("/plain/repo".into())
    );
    assert_eq!(
        resolve_workspace_path("  rel/path  ", &[]),
        ResolvedWorkspace::Canonical("rel/path".into())
    );
}
