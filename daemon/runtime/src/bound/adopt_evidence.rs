use akort_proto::v1;

use crate::error::{invalid, revision_conflict, unsupported};
use crate::plan_engine::{
    ADOPT_GIT_TIMEOUT, AdoptEvidence, AdoptSandboxDir, AdoptWorkspaceFenceGuard,
    MAX_ADOPT_GIT_STDOUT_BYTES, ProcessGroupGuard, acquire_adopt_workspace_fence_with_git,
    adopt_fence_fingerprint, adopt_git_argv, agent_adopt_stamp, build_sealed_git_dir,
    parse_adopt_status, reject_gitlinks_in_listing, reject_submodules_root,
    resolve_validated_git_dirs, worktree_tree_fingerprint,
};

/// Runs a read-only git command against the sealed scratch `GIT_DIR` inside Akort containment
/// (`GitSandbox` cgroup+bwrap when a delegated cgroup is active, otherwise `containment::launch_contained` bwrap sandbox)
/// with trusted `mesh::git::CONFIG_OVERRIDES`, zero repo config access, bounded stdout, and process-group/cgroup kill on timeout.
async fn run_contained_adopt_git(
    daemon: &crate::daemon::AkortDaemon,
    worktree: &std::path::Path,
    common_dir: &std::path::Path,
    sandbox_dir: &AdoptSandboxDir,
    args: &[&str],
) -> Result<Vec<u8>, crate::error::Rejection> {
    use crate::containment::{
        ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
    };
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let policy = ContainmentPolicy::new()
        .with_allow_uncontained_local_workers(daemon.allow_uncontained_local_workers());
    let scratch = sandbox_dir.scratch();
    let ro_dir = sandbox_dir.ro_dir();
    let sealed_dir = sandbox_dir.sealed_git_dir();
    let objects_dir = common_dir.join("objects");
    let refs_dir = common_dir.join("refs");

    // Require full cgroup + bwrap containment via `mesh::git::GitSandbox` whenever a delegated cgroup is active.
    if crate::mesh::lane_process::CgroupRoot::get().is_ok() {
        let launcher = crate::mesh::lane_process::LaneLauncher::new(daemon.mesh())
            .map_err(|_| unsupported())?;
        let sandbox = crate::mesh::git::GitSandbox::new(
            policy,
            daemon.state_dir(),
            launcher,
            daemon.mesh().clock().clone(),
        )
        .map_err(|_| unsupported())?;
        let mut git =
            crate::mesh::git::ContainedGit::user_read(&sandbox, &sealed_dir, &scratch, &ro_dir)
                .with_work_tree(worktree);
        for ro_sub in [&objects_dir, &refs_dir] {
            if !ro_sub.starts_with(worktree) {
                git = git.with_ro(ro_sub);
            }
        }
        let limits = crate::mesh::git::GitLimits {
            command_timeout: ADOPT_GIT_TIMEOUT,
            ..crate::mesh::git::GitLimits::default()
        };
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
        let output = git
            .with_limits(limits)
            .run(&full_args)
            .await
            .map_err(|_| unsupported())?;
        if !output.success() {
            return Err(unsupported());
        }
        if output.stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
            return Err(invalid());
        }
        return Ok(output.stdout);
    }

    let socket_dir =
        ensure_agent_socket_dir(daemon.state_dir(), "akort-adopt").map_err(|_| unsupported())?;
    let mut spec = WorkerSandboxSpec::new("akort-adopt", &scratch, &socket_dir)
        .with_env_allowlist(["PATH", "LANG", "LC_ALL", "TZ"])
        .with_extra_env("HOME", ro_dir.join("home").to_string_lossy().into_owned())
        .with_extra_env(
            "XDG_CONFIG_HOME",
            ro_dir.join("xdg").to_string_lossy().into_owned(),
        )
        .with_extra_env("GIT_CONFIG_NOSYSTEM", "1")
        .with_extra_env("GIT_CONFIG_GLOBAL", "/dev/null")
        .with_extra_env("GIT_ATTR_NOSYSTEM", "1")
        .with_extra_env("GIT_NO_REPLACE_OBJECTS", "1")
        .with_extra_env("GIT_NO_LAZY_FETCH", "1")
        .with_extra_env("GIT_TERMINAL_PROMPT", "0")
        .with_extra_env("GIT_OPTIONAL_LOCKS", "0")
        .with_extra_env("GIT_DIR", sealed_dir.to_string_lossy().into_owned())
        .with_extra_env("GIT_WORK_TREE", worktree.to_string_lossy().into_owned())
        .with_allowed_ro_path(&ro_dir)
        .with_allowed_ro_path(worktree);
    for ro_sub in [&objects_dir, &refs_dir] {
        if !ro_sub.starts_with(worktree) {
            spec = spec.with_allowed_ro_path(ro_sub);
        }
    }
    if let Some(parent) = worktree.parent() {
        spec = spec.with_extra_env(
            "GIT_CEILING_DIRECTORIES",
            parent.to_string_lossy().into_owned(),
        );
    }

    let argv = adopt_git_argv(args);
    let io = SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    };
    let contained =
        launch_contained(&policy, &spec, "git", &argv, io).map_err(|_| unsupported())?;
    let mut guard = ProcessGroupGuard {
        contained,
        exited: false,
    };
    let stdout_pipe = guard
        .contained
        .child
        .stdout
        .take()
        .ok_or_else(unsupported)?;

    let read_and_wait = async {
        let mut stdout = Vec::new();
        let mut limited = stdout_pipe.take((MAX_ADOPT_GIT_STDOUT_BYTES + 1) as u64);
        limited
            .read_to_end(&mut stdout)
            .await
            .map_err(|_| unsupported())?;
        if stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
            guard.contained.kill_process_group();
            let _ = guard.contained.child.wait().await;
            guard.exited = true;
            return Err(invalid());
        }
        let status = guard
            .contained
            .child
            .wait()
            .await
            .map_err(|_| unsupported())?;
        guard.exited = true;
        if !status.success() {
            return Err(unsupported());
        }
        Ok(stdout)
    };
    match tokio::time::timeout(ADOPT_GIT_TIMEOUT, read_and_wait).await {
        Ok(result) => result,
        Err(_) => {
            guard.contained.kill_process_group();
            let _ = guard.contained.child.wait().await;
            guard.exited = true;
            Err(unsupported())
        }
    }
}

/// Resolves `agent_id`'s workspace off the writer lock, acquires an exclusive per-worktree [`AdoptWorkspaceFenceGuard`],
/// and reads contained, sealed, deadline-bounded git evidence while holding that fence.
pub async fn collect_adopt_evidence(
    daemon: &crate::daemon::AkortDaemon,
    agent_id: &str,
    node_id: Option<&str>,
) -> Result<(AdoptEvidence, std::sync::Arc<AdoptWorkspaceFenceGuard>), crate::error::Rejection> {
    use crate::mesh::bundle::EditFence;
    let Some(workspaces) = daemon.workspaces().cloned() else {
        return Err(unsupported());
    };
    let (workspace_id, worktree, project_id, observed_node_revision, observed_agent_stamp) = daemon
        .read(|state| {
            let Some(ws_id) =
                akort_daemon_mission::harness::workspace::agent_workspace_id(state, agent_id)
            else {
                return Err(unsupported());
            };
            let path = workspaces
                .resolve_agent(state, agent_id)
                .map_err(|_| unsupported())?;
            let mission_id = node_id
                .and_then(|id| state.internal.nodes.get(id).map(|m| m.mission_id.as_str()))
                .or_else(|| {
                    state
                        .internal
                        .agents
                        .get(agent_id)
                        .map(|m| m.mission_id.as_str())
                });
            let project_id = mission_id
                .and_then(|mid| state.get::<v1::Mission>(mid))
                .map(|m| m.project_id.clone())
                .filter(|id| !id.is_empty());
            let node_rev = node_id.and_then(|id| state.get::<v1::PlanNode>(id).map(|n| n.revision));
            let agent_stamp = agent_adopt_stamp(state, agent_id);
            Ok((ws_id, path, project_id, node_rev, agent_stamp))
        })?;
    let bound_root = match project_id {
        Some(pid) => daemon
            .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &pid)?))
            .await
            .map_err(|_| unsupported())?,
        None => None,
    };
    let worktree = std::fs::canonicalize(&worktree).map_err(|_| unsupported())?;
    let dirs = resolve_validated_git_dirs(&worktree, bound_root.as_deref())?;
    reject_submodules_root(&worktree)?;
    let fence = acquire_adopt_workspace_fence_with_git(
        &worktree,
        Some(&dirs.git_dir),
        Some(&dirs.common_dir),
    )
    .await?;
    fence
        .still_held()
        .map_err(|_| revision_conflict(observed_node_revision.unwrap_or(0)))?;
    let fence_before = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    let wt_for_tree_before = worktree.clone();
    let tree_before =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_before))
            .await
            .map_err(|_| unsupported())??;

    let sandbox_dir = AdoptSandboxDir::new().map_err(|_| unsupported())?;
    build_sealed_git_dir(
        &sandbox_dir.sealed_git_dir(),
        &dirs.git_dir,
        &dirs.common_dir,
    )?;

    let head = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["rev-parse", "--verify", "HEAD"],
    )
    .await?;
    let head = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim()
        .to_owned();
    if akort_proto::validate_git_sha("head_sha", &head).is_err() {
        return Err(unsupported());
    }

    let staged = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["ls-files", "--stage", "-z"],
    )
    .await?;
    reject_gitlinks_in_listing(&staged)?;

    let head_tree = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["ls-tree", "-r", "-z", "HEAD"],
    )
    .await?;
    reject_gitlinks_in_listing(&head_tree)?;

    let status = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )
    .await?;
    let dirty_paths = parse_adopt_status(&status)?;

    let wt_for_tree_after = worktree.clone();
    let tree_after =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_after))
            .await
            .map_err(|_| unsupported())??;
    let fence_after = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    fence
        .still_held()
        .map_err(|_| revision_conflict(observed_node_revision.unwrap_or(0)))?;
    if fence_before != fence_after || tree_before != tree_after {
        return Err(revision_conflict(observed_node_revision.unwrap_or(0)));
    }
    let evidence = AdoptEvidence {
        head_sha: head,
        dirty_paths,
        workspace_id: Some(workspace_id),
        workspace_path: Some(worktree),
        git_dir: Some(dirs.git_dir),
        snapshot_fingerprint: Some(fence_after),
        tree_fingerprint: Some(tree_after),
        observed_node_revision,
        observed_agent_stamp,
        fence_required: true,
    };
    Ok((evidence, fence))
}
