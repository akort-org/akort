use akort_proto::v1;

use crate::error::{Rejection, invalid, unsupported};
use crate::plan_engine::{
    ADOPT_GIT_TIMEOUT, AdoptEvidence, AdoptSandboxDir, MAX_ADOPT_GIT_STDOUT_BYTES,
    ProcessGroupGuard, adopt_git_argv, agent_adopt_stamp, build_sealed_git_dir, pin_sealed_head,
    refuse_uncommitted, reject_gitlinks_in_listing, reject_submodules_root,
    resolve_validated_git_dirs,
};

/// What git printed, up to [`MAX_ADOPT_GIT_STDOUT_BYTES`]; `is_cut` says that it had more.
struct GitStdout {
    bytes: Vec<u8>,
    is_cut: bool,
}

impl GitStdout {
    async fn read(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<Self, Rejection> {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        pipe.take((MAX_ADOPT_GIT_STDOUT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| unsupported())?;
        let is_cut = bytes.len() > MAX_ADOPT_GIT_STDOUT_BYTES;
        bytes.truncate(MAX_ADOPT_GIT_STDOUT_BYTES);
        Ok(Self { bytes, is_cut })
    }

    fn whole(self) -> Result<Vec<u8>, Rejection> {
        if self.is_cut {
            return Err(invalid());
        }
        Ok(self.bytes)
    }
}

/// Runs a read-only git command against the sealed scratch `GIT_DIR` inside Akort containment
/// (`GitSandbox` cgroup+bwrap when a delegated cgroup is active, otherwise `containment::launch_contained` bwrap sandbox)
/// with trusted `mesh::git::CONFIG_OVERRIDES`, zero repo config access, bounded stdout, and process-group/cgroup kill on timeout.
async fn run_contained_adopt_git(
    daemon: &crate::daemon::AkortDaemon,
    worktree: &std::path::Path,
    common_dir: &std::path::Path,
    sandbox_dir: &AdoptSandboxDir,
    args: &[&str],
) -> Result<GitStdout, Rejection> {
    use crate::containment::{
        ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
    };
    use std::process::Stdio;

    let policy = ContainmentPolicy::new()
        .with_allow_uncontained_local_workers(daemon.allow_uncontained_local_workers());
    let scratch = sandbox_dir.scratch();
    let ro_dir = sandbox_dir.ro_dir();
    let sealed_dir = sandbox_dir.sealed_git_dir();
    let objects_dir = common_dir.join("objects");
    let refs_dir = common_dir.join("refs");

    let io = SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    };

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
        let mut process = git
            .with_limits(limits)
            .spawn(&full_args, io)
            .await
            .map_err(|_| unsupported())?;
        let pipe = process.child().stdout.take().ok_or_else(unsupported)?;
        let stdout = GitStdout::read(pipe).await?;
        if stdout.is_cut {
            process.kill();
        }
        let status = process.wait().await.map_err(|_| unsupported())?;
        if status != 0 && !stdout.is_cut {
            return Err(unsupported());
        }
        return Ok(stdout);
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
        let stdout = GitStdout::read(stdout_pipe).await?;
        if stdout.is_cut {
            guard.contained.kill_process_group();
            let _ = guard.contained.child.wait().await;
            guard.exited = true;
            return Ok(stdout);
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

/// The sealed `GIT_DIR` of one read, with the folder it belongs to.
struct SealedGit<'a> {
    daemon: &'a crate::daemon::AkortDaemon,
    worktree: &'a std::path::Path,
    common_dir: &'a std::path::Path,
    sandbox_dir: &'a AdoptSandboxDir,
}

impl SealedGit<'_> {
    async fn run(&self, args: &[&str]) -> Result<GitStdout, Rejection> {
        run_contained_adopt_git(
            self.daemon,
            self.worktree,
            self.common_dir,
            self.sandbox_dir,
            args,
        )
        .await
    }
}

/// Reads once, off the writer, the commit that `agent_id`'s folder stands at, through contained, sealed, deadline-bounded git.
/// A folder with uncommitted or untracked files is refused with their names.
/// Only the commit is fixed: what the folder holds besides it is judged by verify, even if it changed during this read.
pub async fn collect_adopt_evidence(
    daemon: &crate::daemon::AkortDaemon,
    agent_id: &str,
    node_id: Option<&str>,
) -> Result<AdoptEvidence, Rejection> {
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
    let sandbox_dir = AdoptSandboxDir::new().map_err(|_| unsupported())?;
    build_sealed_git_dir(
        &sandbox_dir.sealed_git_dir(),
        &dirs.git_dir,
        &dirs.common_dir,
    )?;

    let git = SealedGit {
        daemon,
        worktree: &worktree,
        common_dir: &dirs.common_dir,
        sandbox_dir: &sandbox_dir,
    };
    let head = git.run(&["rev-parse", "--verify", "HEAD"]).await?.whole()?;
    let head_sha = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim()
        .to_owned();
    pin_sealed_head(&sandbox_dir.sealed_git_dir(), &head_sha)?;

    let staged = git.run(&["ls-files", "--stage", "-z"]).await?.whole()?;
    reject_gitlinks_in_listing(&staged)?;
    let head_tree = git
        .run(&["ls-tree", "-r", "-z", &head_sha])
        .await?
        .whole()?;
    reject_gitlinks_in_listing(&head_tree)?;
    let status = git
        .run(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--ignore-submodules=dirty",
        ])
        .await?;
    refuse_uncommitted(&status.bytes, status.is_cut)?;

    Ok(AdoptEvidence {
        head_sha,
        workspace_id: Some(workspace_id),
        workspace_path: Some(worktree),
        git_dir: Some(dirs.git_dir),
        observed_node_revision,
        observed_agent_stamp,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::daemon::test_support::{TempDir, open_seeded};
    use crate::mesh::lane_process::{CgroupRoot, set_test_shim};

    const LIMIT: usize = 4_194_304;

    fn git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    /// Prints one file of exactly the limit and one of a byte more through the runner that this process selects.
    async fn cuts_after_the_limit() {
        let (state, dir) = (TempDir::new("adopt-cut-state"), TempDir::new("adopt-cut"));
        let daemon = open_seeded(&state);
        let root = std::fs::canonicalize(&dir.0).expect("canonical");
        let repo = root.join("repo");
        std::fs::create_dir(&repo).expect("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        // Counted lines: no two parts are alike, so a lost or moved byte shows.
        let mut printed = Vec::new();
        for line in 0u32.. {
            if printed.len() > LIMIT {
                break;
            }
            printed.extend(format!("{line}\n").into_bytes());
        }
        printed.truncate(LIMIT + 1);
        let blob = |bytes: &[u8]| {
            let file = root.join("blob");
            std::fs::write(&file, bytes).expect("write");
            let file = file.to_str().expect("utf8");
            git(&repo, &["hash-object", "-w", "--no-filters", file])
        };
        let (exact, over) = (blob(&printed[..LIMIT]), blob(&printed));

        let sandbox_dir = AdoptSandboxDir::new().expect("sandbox dir");
        let git_dir = repo.join(".git");
        build_sealed_git_dir(&sandbox_dir.sealed_git_dir(), &git_dir, &git_dir).expect("sealed");
        let git = SealedGit {
            daemon: &daemon,
            worktree: &repo,
            common_dir: &git_dir,
            sandbox_dir: &sandbox_dir,
        };
        let whole = git.run(&["cat-file", "blob", &exact]).await.expect("exact");
        assert!(!whole.is_cut);
        assert!(whole.bytes == printed[..LIMIT], "every byte arrives");
        let cut = git.run(&["cat-file", "blob", &over]).await.expect("over");
        assert!(cut.is_cut);
        assert!(cut.bytes == printed[..LIMIT], "the kept start is unchanged");
        assert!(cut.whole().is_err());
        daemon.shutdown();
    }

    #[tokio::test]
    async fn git_output_over_the_limit_is_cut_and_keeps_its_start() {
        cuts_after_the_limit().await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn git_output_over_the_limit_is_cut_the_same_in_a_memory_group() {
        // As `lane_process::test_launcher` does it: libtest prints to /dev/null, the shim to the parked stdout.
        const PARK_STDOUT: &str = r#"for fd in 9 8 7 6 5 4 3; do if [ ! -e /proc/self/fd/$fd ]; then eval "exec $fd>&1"; export AKORT_TEST_STDOUT_FD=$fd; break; fi; done; exec >/dev/null; exec "$@""#;
        CgroupRoot::ensure().expect("delegated cgroup v2");
        let exe = std::env::current_exe().expect("test exe");
        let shim = [
            "/bin/sh".as_ref(),
            "-c".as_ref(),
            PARK_STDOUT.as_ref(),
            "sh".as_ref(),
            exe.as_os_str(),
            "--exact".as_ref(),
            crate::SHIM_ENTRY.as_ref(),
            "--nocapture".as_ref(),
            "--test-threads=1".as_ref(),
            "--".as_ref(),
            "__lane-shim".as_ref(),
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        set_test_shim(shim);
        assert!(CgroupRoot::get().is_ok(), "selects the memory group runner");
        cuts_after_the_limit().await;
    }
}
