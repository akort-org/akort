// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::ephemeral::{
    is_agent_scratch_norm_with_temp, is_agent_scratch_path_builtin,
    is_agent_scratch_spelling_with_temp, resolve_workspace_path_inner,
    resolve_workspace_path_with_temp,
};
use super::tests::*;
use super::*;

static CLAUDE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempClaudeDir(PathBuf);

impl TempClaudeDir {
    fn new() -> Self {
        let base = std::env::temp_dir();
        let uid =
            u64::from(std::process::id()) * 1000 + CLAUDE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("claude-{uid}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for TempClaudeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn is_agent_scratch_path_matches_confirmed_layouts_and_rejects_lookalikes() {
    for ok in [
        "/home/dev/.t3/scratch",
        "/home/dev/.t3/scratch/",
        "/home/dev/.t3/scratch/2026-12-28-foo-db7d8f6e",
        "/home/dev/.t3/scratch/2026-12-28-foo-db7d8f6e/nested/sub",
        r"C:\Users\dev\.t3\scratch",
        r"C:\Users\dev\.t3\scratch\2026-12-28-foo-db7d8f6e",
        r"C:\Users\dev\.T3\SCRATCH\2026-12-28-foo",
        r"\\?\C:\Users\dev\.t3\Scratch\2026-12-28-foo\sub",
        "C:/Users/dev/.t3/scratch/2026-12-28-foo",
        "/tmp/claude-1000/-home-dev-proj/sess-1/scratchpad",
        "/tmp/claude-1000/-home-dev-proj/sess-1/scratchpad/nested/file",
        "/private/tmp/claude-501/proj/sess-2/scratchpad",
        "/var/tmp/claude-1000/proj/sess-2/scratchpad",
        "/private/var/tmp/claude-501/proj/sess-2/scratchpad",
        "/var/folders/ab/cd/T/claude-501/proj/sess-3/scratchpad",
        "/private/var/folders/ab/cd/T/claude-501/proj/sess-3/scratchpad",
        r"C:\Users\dev\AppData\Local\Temp\claude-0\proj\sess-4\scratchpad\sub",
        r"C:\Users\dev\APPDATA\LOCAL\TEMP\CLAUDE-0\proj\sess-4\SCRATCHPAD\sub",
    ] {
        assert!(is_agent_scratch_path_builtin(ok), "expected scratch: {ok}");
    }

    for no in [
        "/home/dev/projects/scratch",
        "/home/dev/projects/scratch/nested",
        "/home/dev/projects/x/claude-1/a/b/scratchpad",
        "/projects/x/.t3/other",
        "/home/dev/.t3/scratch-extra/foo",
        "/home/dev/.t3",
        "/home/dev/.t3/worktrees/akort/t3-abc",
        "/home/dev/.T3/SCRATCH/foo",
        "/home/dev/projects/scratchpad",
        "/tmp/CLAUDE-1000/proj/sess/scratchpad",
        "/tmp/claude-1000/proj/sess/SCRATCHPAD",
        "/tmp/claude-abc/proj/sess/scratchpad",
        "/tmp/claude-/proj/sess/scratchpad",
        "/tmp/claude-1000/proj/sess/other",
        "/tmp/nested/claude-1000/proj/sess/scratchpad",
        "/var/folders/ab/T/claude-501/proj/sess/scratchpad",
        "/claude-1000/proj/sess/scratchpad",
        "rel/.t3/scratch/foo",
        r"C:\Users\dev\projects\scratch",
        r"C:\Users\dev\projects\claude-1\a\b\scratchpad",
    ] {
        assert!(
            !is_agent_scratch_path_builtin(no),
            "expected non-scratch: {no}"
        );
    }

    assert!(is_agent_scratch_norm_with_temp(
        "/run/user/1000/tmp/claude-1000/proj/sess/scratchpad",
        &["/run/user/1000/tmp"]
    ));
    assert!(!is_agent_scratch_norm_with_temp(
        "/home/dev/projects/x/claude-1/a/b/scratchpad",
        &["/run/user/1000/tmp"]
    ));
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
    let lookalike_claude_repo = home.join("projects/x/claude-1/a/b/scratchpad");
    let wt_in_scratch = scratch_root.join("wt-from-real");
    let wt_outside_scratch = tmp.0.join("wt-from-scratch");
    let claude_tmp = TempClaudeDir::new();
    let claude_scratch = claude_tmp.0.join("-home-dev-proj/sess-1/scratchpad");

    fs::create_dir_all(&plain_scratch_sub).unwrap();
    fs::create_dir_all(git_scratch.join(".git")).unwrap();
    fs::create_dir_all(&git_scratch_sub).unwrap();
    fs::create_dir_all(real_repo.join(".git")).unwrap();
    fs::create_dir_all(named_scratch_repo.join(".git")).unwrap();
    fs::create_dir_all(lookalike_claude_repo.join(".git")).unwrap();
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

    for real in [&named_scratch_repo, &lookalike_claude_repo] {
        assert_eq!(
            resolve_workspace_path(&pstr(real), &[]),
            ResolvedWorkspace::Canonical(canonical_or_norm(real)),
            "expected real workspace for {}",
            real.display()
        );
    }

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
        pstr(&lookalike_claude_repo).as_str(),
    ]);
    assert!(
        roots.iter().all(|r| !is_agent_scratch_workspace(r)),
        "known roots leaked scratch: {roots:?}"
    );
    assert_eq!(
        roots,
        vec![
            pstr(&real_repo),
            pstr(&named_scratch_repo),
            pstr(&lookalike_claude_repo),
        ]
    );
}

#[cfg(unix)]
#[test]
fn resolve_workspace_path_handles_both_symlink_directions_and_missing_leaf() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("scratch-symlink");
    let home = tmp.0.join("home");
    let scratch_root = home.join(".t3/scratch");
    let scratch_repo = scratch_root.join("2026-12-28-git");
    let real_repo = home.join("projects/real-repo");
    fs::create_dir_all(scratch_repo.join(".git")).unwrap();
    fs::create_dir_all(real_repo.join(".git")).unwrap();

    // (a) Non-scratch alias pointing into scratch, plus a missing leaf beneath it.
    let work_dir = tmp.0.join("work");
    fs::create_dir_all(&work_dir).unwrap();
    let alias_to_scratch = work_dir.join("alias");
    symlink(&scratch_root, &alias_to_scratch).unwrap();
    let aliased_repo = alias_to_scratch.join("2026-12-28-git");
    let aliased_missing = alias_to_scratch.join("missing-leaf/deep");

    // (b) Scratch-spelled symlink pointing to a real non-scratch repo.
    let scratch_link_to_real = scratch_root.join("link-to-real");
    symlink(&real_repo, &scratch_link_to_real).unwrap();

    for path in [&aliased_repo, &aliased_missing, &scratch_link_to_real] {
        assert_eq!(
            resolve_workspace_path(&pstr(path), &[]),
            ResolvedWorkspace::AgentScratch,
            "expected AgentScratch for symlinked path {}",
            path.display()
        );
        assert!(
            is_agent_scratch_workspace(&pstr(path)),
            "expected is_agent_scratch_workspace for {}",
            path.display()
        );
    }

    assert!(!is_agent_scratch_spelling(&pstr(&aliased_repo)));
    assert!(is_agent_scratch_spelling(&pstr(&scratch_link_to_real)));

    // Injected custom temp root (e.g. TMPDIR=/srv/agent-temp) with scratchpad symlink -> real repo.
    let custom_temp = tmp.0.join("agent-temp");
    let pad_parent = custom_temp.join("claude-1000/project/session");
    fs::create_dir_all(&pad_parent).unwrap();
    let pad_link = pad_parent.join("scratchpad");
    symlink(&real_repo, &pad_link).unwrap();
    let custom_temp_s = pstr(&custom_temp);
    let pad_link_s = pstr(&pad_link);
    assert!(!is_agent_scratch_path_builtin(&pad_link_s));
    assert!(is_agent_scratch_spelling_with_temp(
        &pad_link_s,
        &[custom_temp_s.as_str()]
    ));
    assert_eq!(
        resolve_workspace_path_with_temp(&pad_link_s, &[], &[], &[custom_temp_s.as_str()]),
        ResolvedWorkspace::AgentScratch
    );

    let roots = collect_known_workspace_roots([
        pstr(&aliased_repo).as_str(),
        pstr(&aliased_missing).as_str(),
        pstr(&scratch_link_to_real).as_str(),
        pstr(&real_repo).as_str(),
    ]);
    assert_eq!(roots, vec![pstr(&real_repo)]);
}
