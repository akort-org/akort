// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use super::ephemeral::resolve_workspace_path_inner;
use super::tests::*;
use super::*;

#[test]
fn is_agent_scratch_path_matches_confirmed_layouts_and_rejects_lookalikes() {
    for ok in [
        "/home/dev/.t3/scratch",
        "/home/dev/.t3/scratch/",
        "/home/dev/.t3/scratch/2026-12-28-foo-db7d8f6e",
        "/home/dev/.t3/scratch/2026-12-28-foo-db7d8f6e/nested/sub",
        r"C:\Users\dev\.t3\scratch",
        r"C:\Users\dev\.t3\scratch\2026-12-28-foo-db7d8f6e",
        r"\\?\C:\Users\dev\.t3\scratch\2026-12-28-foo\sub",
        "C:/Users/dev/.t3/scratch/2026-12-28-foo",
        "/tmp/claude-1000/-home-dev-proj/sess-1/scratchpad",
        "/tmp/claude-1000/-home-dev-proj/sess-1/scratchpad/nested/file",
        "/private/tmp/claude-501/proj/sess-2/scratchpad",
        "/var/folders/ab/cd/T/claude-501/proj/sess-3/scratchpad",
        r"C:\Users\dev\AppData\Local\Temp\claude-0\proj\sess-4\scratchpad\sub",
    ] {
        assert!(is_agent_scratch_path(ok), "expected scratch: {ok}");
    }

    for no in [
        "/home/dev/projects/scratch",
        "/home/dev/projects/scratch/nested",
        "/projects/x/.t3/other",
        "/home/dev/.t3/scratch-extra/foo",
        "/home/dev/.t3",
        "/home/dev/.t3/worktrees/akort/t3-abc",
        "/home/dev/projects/scratchpad",
        "/tmp/claude-abc/proj/sess/scratchpad",
        "/tmp/claude-/proj/sess/scratchpad",
        "/tmp/claude-1000/proj/sess/other",
        "/claude-1000/proj/sess/scratchpad",
        "rel/.t3/scratch/foo",
        r"C:\Users\dev\projects\scratch",
    ] {
        assert!(!is_agent_scratch_path(no), "expected non-scratch: {no}");
    }
}

#[test]
fn resolve_workspace_path_treats_scratch_dirs_as_agent_scratch() {
    let tmp = TempDir::new("scratch");
    let home = tmp.0.join("home");
    let scratch_root = home.join(".t3/scratch");
    let plain_scratch = scratch_root.join("2026-12-28-plain");
    let missing_scratch = scratch_root.join("2026-12-28-missing");
    let git_scratch = scratch_root.join("2026-12-28-git");
    let git_scratch_sub = git_scratch.join("packages/app");
    let plain_scratch_sub = plain_scratch.join("nested/dir");
    let real_repo = home.join("projects/real-repo");
    let named_scratch_repo = home.join("projects/scratch");
    let wt_in_scratch = scratch_root.join("wt-from-real");
    let wt_outside_scratch = tmp.0.join("wt-from-scratch");
    let claude_scratch = tmp
        .0
        .join("tmp/claude-1000/-home-dev-proj/sess-1/scratchpad");

    fs::create_dir_all(&plain_scratch_sub).unwrap();
    fs::create_dir_all(git_scratch.join(".git")).unwrap();
    fs::create_dir_all(&git_scratch_sub).unwrap();
    fs::create_dir_all(real_repo.join(".git")).unwrap();
    fs::create_dir_all(named_scratch_repo.join(".git")).unwrap();
    fs::create_dir_all(claude_scratch.join(".git")).unwrap();
    mk_synthetic_worktree(&real_repo, &wt_in_scratch, "in-scratch", false);
    mk_synthetic_worktree(&git_scratch, &wt_outside_scratch, "from-scratch", false);

    for path in [
        &scratch_root,
        &plain_scratch,
        &missing_scratch,
        &git_scratch,
        &git_scratch_sub,
        &plain_scratch_sub,
        &wt_in_scratch,
        &wt_outside_scratch,
        &claude_scratch,
    ] {
        assert_eq!(
            resolve_workspace_path(&pstr(path), &[]),
            ResolvedWorkspace::AgentScratch,
            "expected AgentScratch for {}",
            path.display()
        );
    }

    assert_eq!(
        resolve_workspace_path(&pstr(&named_scratch_repo), &[]),
        ResolvedWorkspace::Canonical(canonical_or_norm(&named_scratch_repo))
    );

    let scratch_known = vec![pstr(&git_scratch)];
    let ephem_matching_scratch =
        format!("{}/.t3/worktrees/2026-12-28-git/t3-deadbeef", pstr(&home));
    assert_eq!(
        resolve_workspace_path_inner(&ephem_matching_scratch, &scratch_known, &[pstr(&home)]),
        ResolvedWorkspace::AgentScratch
    );

    let roots = collect_known_workspace_roots([
        pstr(&scratch_root).as_str(),
        pstr(&plain_scratch).as_str(),
        pstr(&missing_scratch).as_str(),
        pstr(&git_scratch).as_str(),
        pstr(&wt_in_scratch).as_str(),
        pstr(&wt_outside_scratch).as_str(),
        pstr(&claude_scratch).as_str(),
        pstr(&real_repo).as_str(),
        pstr(&named_scratch_repo).as_str(),
    ]);
    assert!(
        roots.iter().all(|r| !is_agent_scratch_path(r)),
        "known roots leaked scratch: {roots:?}"
    );
    assert_eq!(roots, vec![pstr(&real_repo), pstr(&named_scratch_repo)]);
}
