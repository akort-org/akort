use std::collections::BTreeSet;

use super::command::{
    ADOPT_GIT_TIMEOUT, AdoptEvidence, MAX_ADOPT_DIRTY_PATHS, MAX_ADOPT_GIT_STDOUT_BYTES,
};
use super::fence::{
    AdoptWorkspaceFenceGuard, MAX_GIT_INDEX_BYTES, MAX_GIT_META_BYTES, MAX_GIT_PACKED_REFS_BYTES,
};
use super::fingerprint::{adopt_fence_fingerprint, worktree_tree_fingerprint};
use super::git_dirs::{
    SEALED_GIT_CONFIG, read_optional_regular_under_dir, read_regular_file_bounded,
    read_regular_file_bounded_with_mtime, reject_gitlinks_in_listing, reject_submodules_root,
    require_real_dir, resolve_validated_git_dirs, validate_symref_rel_path,
};
use crate::error::{invalid, revision_conflict, unsupported};

/// Reads HEAD and every dirty path of `worktree` through contained git (timeout, capped output, no fsmonitor); never inside a tx.
pub async fn read_adopt_evidence(
    sandbox: &crate::mesh::git::GitSandbox,
    worktree: &std::path::Path,
    scratch: &std::path::Path,
    ro_dir: &std::path::Path,
) -> Result<AdoptEvidence, crate::error::Rejection> {
    let worktree = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
    let dirs = resolve_validated_git_dirs(&worktree, None)?;
    reject_submodules_root(&worktree)?;
    let fence_before = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    let wt_for_tree_before = worktree.clone();
    let tree_before =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_before))
            .await
            .map_err(|_| unsupported())??;
    let sealed_dir = ro_dir.join("sealed.git");
    build_sealed_git_dir(&sealed_dir, &dirs.git_dir, &dirs.common_dir)?;
    let mut git = crate::mesh::git::ContainedGit::user_read(sandbox, &sealed_dir, scratch, ro_dir)
        .with_work_tree(&worktree);
    for ro_sub in [
        dirs.common_dir.join("objects"),
        dirs.common_dir.join("refs"),
    ] {
        if !ro_sub.starts_with(&worktree) {
            git = git.with_ro(&ro_sub);
        }
    }
    let limits = crate::mesh::git::GitLimits {
        command_timeout: ADOPT_GIT_TIMEOUT,
        ..crate::mesh::git::GitLimits::default()
    };
    let git = git.with_limits(limits);
    let run = |args: &'static [&'static str]| {
        let git = &git;
        async move {
            let mut full_args = vec![
                "--no-replace-objects",
                "-c",
                "core.quotePath=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "status.submoduleSummary=false",
                "-c",
                "extensions.worktreeConfig=false",
            ];
            full_args.extend_from_slice(args);
            match git.run(&full_args).await {
                Ok(output) if output.success() => {
                    if output.stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
                        Err(invalid())
                    } else {
                        Ok(output.stdout)
                    }
                }
                _ => Err(unsupported()),
            }
        }
    };
    let head = run(&["rev-parse", "--verify", "HEAD"]).await?;
    let staged = run(&["ls-files", "--stage", "-z"]).await?;
    reject_gitlinks_in_listing(&staged)?;
    let head_tree = run(&["ls-tree", "-r", "-z", "HEAD"]).await?;
    reject_gitlinks_in_listing(&head_tree)?;
    let status = run(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ])
    .await?;
    let head = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim();
    let dirty_paths = parse_adopt_status(&status)?;
    let wt_for_tree_after = worktree.clone();
    let tree_after =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_after))
            .await
            .map_err(|_| unsupported())??;
    let fence_after = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    if fence_before != fence_after || tree_before != tree_after {
        return Err(revision_conflict(0));
    }
    Ok(AdoptEvidence {
        head_sha: head.to_owned(),
        dirty_paths,
        workspace_id: None,
        workspace_path: Some(worktree),
        git_dir: Some(dirs.git_dir),
        snapshot_fingerprint: Some(fence_after),
        tree_fingerprint: Some(tree_after),
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    })
}

/// Off-lock verification of `AdoptEvidence` under a live [`AdoptWorkspaceFenceGuard`] before entering
/// the SQLite writer tx: verifies `tree_fingerprint` first, then `snapshot_fingerprint`, and confirms the fence is held.
pub async fn verify_adopt_evidence_off_lock(
    evidence: &AdoptEvidence,
    fence: &AdoptWorkspaceFenceGuard,
) -> Result<(), crate::error::Rejection> {
    use crate::mesh::bundle::EditFence;
    let rev = evidence.observed_node_revision.unwrap_or(0);
    fence.still_held().map_err(|_| revision_conflict(rev))?;
    let Some(expected_tree) = evidence.tree_fingerprint.clone() else {
        return Ok(());
    };
    let (Some(worktree), Some(git_dir)) =
        (evidence.workspace_path.clone(), evidence.git_dir.clone())
    else {
        return Err(revision_conflict(rev));
    };
    let wt_for_tree = worktree.clone();
    let current_tree = tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree))
        .await
        .map_err(|_| revision_conflict(rev))?
        .map_err(|_| revision_conflict(rev))?;
    if current_tree != expected_tree {
        return Err(revision_conflict(rev));
    }
    if let Some(expected_fp) = evidence.snapshot_fingerprint.as_deref() {
        let live =
            resolve_validated_git_dirs(&worktree, None).map_err(|_| revision_conflict(rev))?;
        if live.git_dir != git_dir {
            return Err(revision_conflict(rev));
        }
        let current_fp = adopt_fence_fingerprint(&worktree, &live.git_dir, &live.common_dir)
            .map_err(|_| revision_conflict(rev))?;
        if current_fp != expected_fp {
            return Err(revision_conflict(rev));
        }
    }
    fence.still_held().map_err(|_| revision_conflict(rev))?;
    Ok(())
}

/// Builds a sealed scratch `GIT_DIR` with a static trusted `config` (zero repo config bytes read),
/// bounded non-blocking copies of `HEAD`/`index`/`packed-refs`, empty `info/`, and read-only links to `objects`/`refs`.
#[doc(hidden)]
pub fn build_sealed_git_dir(
    sealed_dir: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    if sealed_dir.exists() {
        std::fs::remove_dir_all(sealed_dir).map_err(|_| unsupported())?;
    }
    std::fs::create_dir_all(sealed_dir.join("info")).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("config"), SEALED_GIT_CONFIG).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/attributes"), b"").map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/exclude"), b"").map_err(|_| unsupported())?;

    let head_bytes = read_regular_file_bounded(&git_dir.join("HEAD"), MAX_GIT_META_BYTES)?;
    if let Ok(head_str) = std::str::from_utf8(&head_bytes)
        && let Some(symref) = head_str.trim().strip_prefix("ref:")
    {
        let rel = validate_symref_rel_path(symref.trim())?;
        let _ = read_optional_regular_under_dir(common_dir, rel, MAX_GIT_META_BYTES)?;
    }
    std::fs::write(sealed_dir.join("HEAD"), &head_bytes).map_err(|_| unsupported())?;

    match std::fs::symlink_metadata(git_dir.join("index")) {
        Ok(meta) if meta.file_type().is_file() => {
            let (index_bytes, mtime) =
                read_regular_file_bounded_with_mtime(&git_dir.join("index"), MAX_GIT_INDEX_BYTES)?;
            let target = sealed_dir.join("index");
            let mut file = std::fs::File::create(&target).map_err(|_| unsupported())?;
            std::io::Write::write_all(&mut file, &index_bytes).map_err(|_| unsupported())?;
            if let Some(modified) = mtime {
                let _ = file.set_modified(modified);
            }
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(meta) if meta.file_type().is_file() => {
            let packed = read_regular_file_bounded(
                &common_dir.join("packed-refs"),
                MAX_GIT_PACKED_REFS_BYTES,
            )?;
            std::fs::write(sealed_dir.join("packed-refs"), &packed).map_err(|_| unsupported())?;
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    let objects = common_dir.join("objects");
    let refs = common_dir.join("refs");
    require_real_dir(&objects)?;
    require_real_dir(&refs)?;
    link_sealed_git_dir(&objects, &sealed_dir.join("objects"))?;
    link_sealed_git_dir(&refs, &sealed_dir.join("refs"))
}

#[cfg(unix)]
fn link_sealed_git_dir(
    target: &std::path::Path,
    link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    std::os::unix::fs::symlink(target, link).map_err(|_| unsupported())
}

#[cfg(not(unix))]
fn link_sealed_git_dir(
    _target: &std::path::Path,
    _link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    Err(unsupported())
}

#[doc(hidden)]
pub struct AdoptSandboxDir(std::path::PathBuf);

impl AdoptSandboxDir {
    #[doc(hidden)]
    pub fn new() -> std::io::Result<Self> {
        let raw = std::env::temp_dir().join(format!("akort-adopt-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(raw.join("scratch"))?;
        std::fs::create_dir_all(raw.join("ro/home"))?;
        std::fs::create_dir_all(raw.join("ro/xdg"))?;
        let canon = std::fs::canonicalize(&raw)?;
        Ok(Self(canon))
    }

    #[doc(hidden)]
    pub fn scratch(&self) -> std::path::PathBuf {
        self.0.join("scratch")
    }

    #[doc(hidden)]
    pub fn ro_dir(&self) -> std::path::PathBuf {
        self.0.join("ro")
    }

    #[doc(hidden)]
    pub fn sealed_git_dir(&self) -> std::path::PathBuf {
        self.0.join("ro/sealed.git")
    }
}

impl Drop for AdoptSandboxDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[doc(hidden)]
pub struct ProcessGroupGuard {
    #[doc(hidden)]
    pub contained: crate::containment::ContainedChild,
    #[doc(hidden)]
    pub exited: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.exited {
            self.contained.kill_process_group();
        }
    }
}

#[doc(hidden)]
pub fn adopt_git_argv(args: &[&str]) -> Vec<std::ffi::OsString> {
    let extra_overrides = [
        "core.quotePath=false",
        "core.autocrlf=false",
        "status.submoduleSummary=false",
        "extensions.worktreeConfig=false",
    ];
    let mut argv = Vec::with_capacity(
        (crate::mesh::git::CONFIG_OVERRIDES.len() + extra_overrides.len()) * 2 + args.len() + 1,
    );
    argv.push("--no-replace-objects".into());
    for setting in crate::mesh::git::CONFIG_OVERRIDES
        .iter()
        .chain(extra_overrides.iter())
    {
        argv.push("-c".into());
        argv.push((*setting).into());
    }
    argv.extend(args.iter().map(std::ffi::OsString::from));
    argv
}

/// Paths from `git status --porcelain=v1 -z`; a rename or copy contributes both its source and destination.
pub fn parse_adopt_status(status: &[u8]) -> Result<Vec<String>, crate::error::Rejection> {
    let utf8 = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| unsupported())
    };
    let mut dirty = BTreeSet::new();
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            return Err(unsupported());
        }
        dirty.insert(utf8(&entry[3..])?);
        if matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C') {
            dirty.insert(utf8(entries.next().ok_or_else(unsupported)?)?);
        }
        if dirty.len() > MAX_ADOPT_DIRTY_PATHS {
            return Err(invalid());
        }
    }
    Ok(dirty.into_iter().collect())
}
