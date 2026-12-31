use super::mounts::collect_sandbox_env;
#[cfg(target_os = "linux")]
use super::mounts::worker_mounts;
use super::*;

/// Runs with a cleared environment before bubblewrap forks anything: joins the scope through the inherited
/// `cgroup.procs` fd, acknowledges with `J` on the status pipe, then execs bubblewrap; no `J`, no credited join.
#[cfg(target_os = "linux")]
fn scope_join_launcher() -> String {
    format!(
        "printf 0 >&{SCOPE_JOIN_CHILD_FD} || exit 96; exec {SCOPE_JOIN_CHILD_FD}>&-; printf J >&{STATUS_CHILD_FD} || exit 96; exec \"$@\""
    )
}

/// The launcher's `cgroup.procs` copy, refusing a [`ScopeJoin`] an earlier launch already used.
#[cfg(target_os = "linux")]
fn scope_join_fd(join: &ScopeJoin) -> Result<OwnedHandle, ContainmentError> {
    if join.outcome().is_some() {
        return Err(ContainmentError::InvalidSpec(
            "a scope join is single-use".into(),
        ));
    }
    Ok(join.procs.try_clone()?)
}

/// The status bytes of one launch: `J` from the scope-join launcher (when set), then `R` from the trampoline.
pub(super) struct LaunchStatus(std::sync::mpsc::Receiver<std::io::Result<Option<u8>>>);

impl LaunchStatus {
    #[cfg(target_os = "linux")]
    pub(super) fn watch(status: impl std::io::Read + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut status = status;
            loop {
                let mut byte = [0u8; 1];
                let read = status.read(&mut byte).map(|n| (n == 1).then_some(byte[0]));
                let done = !matches!(read, Ok(Some(_)));
                if tx.send(read).is_err() || done {
                    break;
                }
            }
        });
        Self(rx)
    }

    /// EOF before `J` proves a refusal; silence is ambiguous.
    #[cfg(target_os = "linux")]
    pub(super) fn await_join(
        &self,
        join: &ScopeJoin,
        timeout: std::time::Duration,
    ) -> Result<(), ContainmentError> {
        let unconfirmed = |reason: String| {
            join.settle(JoinOutcome::Unconfirmed);
            ContainmentError::LaunchRefused { reason }
        };
        match self.0.recv_timeout(timeout) {
            Ok(Ok(Some(b'J'))) => {
                join.settle(JoinOutcome::Joined);
                Ok(())
            }
            Ok(Ok(None)) => {
                join.settle(JoinOutcome::Refused);
                Err(ContainmentError::JoinRefused {
                    reason: "launcher exited before joining the lease scope".into(),
                })
            }
            Ok(Ok(Some(byte))) => Err(unconfirmed(format!("unexpected join byte {byte:#04x}"))),
            Ok(Err(error)) => Err(unconfirmed(format!("join pipe failed: {error}"))),
            Err(_) => Err(unconfirmed(format!(
                "scope join unacknowledged within {}ms",
                timeout.as_millis()
            ))),
        }
    }

    pub(super) fn await_ready(&self, timeout: std::time::Duration) -> Result<(), ContainmentError> {
        let refused = |reason: String| ContainmentError::LaunchRefused { reason };
        match self.0.recv_timeout(timeout) {
            Ok(Ok(Some(b'R'))) => Ok(()),
            Ok(Ok(None)) => Err(refused("worker exited before signalling readiness".into())),
            Ok(Ok(Some(byte))) => Err(refused(format!("unexpected readiness byte {byte:#04x}"))),
            Ok(Err(error)) => Err(refused(format!("readiness pipe failed: {error}"))),
            Err(_) => Err(refused(format!(
                "worker not ready within {}ms",
                timeout.as_millis()
            ))),
        }
    }
}

/// SIGKILLs a launch that never released its program and reaps it; the child leads its process group.
pub(super) fn kill_and_reap(mut child: Child) {
    let Some(pid) = child.id() else { return };
    #[cfg(unix)]
    kill_process_group(pid);
    let _ = child.start_kill();
    await_killed_exit(pid);
    let _ = child.try_wait();
}

/// Blocks until our unreaped, SIGKILLed child exits; WNOWAIT leaves the reap to tokio so no pid reuse can race it.
#[cfg(target_os = "linux")]
fn await_killed_exit(pid: u32) {
    let pidfd = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .and_then(|pid| {
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
        });
    if let Some(pidfd) = &pidfd {
        let _ = rustix::process::waitid(
            rustix::process::WaitId::PidFd(std::os::fd::AsFd::as_fd(pidfd)),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        );
    }
}

/// Elsewhere only the uncontained fallback launches, and tokio reaps a killed child once it is dropped.
#[cfg(not(target_os = "linux"))]
fn await_killed_exit(_pid: u32) {}

#[cfg(target_os = "linux")]
fn spawn_bwrap_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<(Child, LaunchStatus, Ack), ContainmentError> {
    let mounts = worker_mounts(spec, paths)?;
    let seccomp_file = create_seccomp_memfd(policy)?;
    let token_fd = launch_token_fd(spec)?;
    let (status, status_child) = std::os::unix::net::UnixStream::pair()?;
    let ack = Ack(status.try_clone()?);
    let forwarder_pipe = paths
        .forwarder_bridge
        .as_ref()
        .map(|_| std::io::pipe())
        .transpose()?;

    let mut args: Vec<OsString> = vec![
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-net".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--clearenv".into(),
    ];
    if policy.disable_userns {
        args.push("--disable-userns".into());
    }
    append_mounts(&mut args, &mounts);
    args.push("--chdir".into());
    args.push(paths.worktree.as_os_str().to_owned());

    for (key, value) in env {
        args.push("--setenv".into());
        args.push(key.into());
        args.push(value.into());
    }
    let map = |fd: OwnedHandle, child_fd: i32| FdMapping {
        parent_fd: fd,
        child_fd,
    };
    let mut mappings = vec![map(status_child.into(), STATUS_CHILD_FD)];
    if let Some(file) = seccomp_file {
        args.push("--seccomp".into());
        args.push(SECCOMP_CHILD_FD.to_string().into());
        mappings.push(map(file.into(), SECCOMP_CHILD_FD));
    }
    let has_token = token_fd.is_some();
    if let Some(fd) = token_fd {
        mappings.push(map(fd, TOKEN_CHILD_FD));
    }
    if let Some(fd) = inherited_fd(spec)? {
        mappings.push(map(fd, INHERITED_CHILD_FD));
    }
    if let Some((read, write)) = forwarder_pipe {
        mappings.push(map(read.into(), FORWARDER_READY_READ_CHILD_FD));
        mappings.push(map(write.into(), FORWARDER_READY_WRITE_CHILD_FD));
    }

    let trampoline = build_fd_close_trampoline(&TrampolinePlan {
        inherited: !spec.inherited_fds.is_empty(),
        max_rss_bytes: spec.max_rss_bytes,
        token: has_token,
        forwarder: paths
            .forwarder_bridge
            .as_deref()
            .zip(paths.egress_sock_path.as_deref()),
    });
    args.push("--".into());
    args.push("/bin/sh".into());
    args.push("-c".into());
    args.push(trampoline.into());
    args.push("--".into());
    args.push(program.to_owned());
    args.extend(program_args.iter().cloned());

    let mut cmd = match &spec.scope_join {
        Some(join) => {
            mappings.push(map(scope_join_fd(join)?, SCOPE_JOIN_CHILD_FD));
            let mut launcher = prefixed_command(&spec.supervisor, &[], OsStr::new("/bin/sh"));
            launcher
                .arg("-c")
                .arg(scope_join_launcher())
                .arg("--")
                .args(&spec.launcher_prefix)
                .arg(&policy.bwrap_binary);
            launcher
        }
        None => prefixed_command(
            &spec.supervisor,
            &spec.launcher_prefix,
            policy.bwrap_binary.as_os_str(),
        ),
    };
    cmd.env_clear()
        .args(&args)
        .process_group(0)
        .stdin(io.stdin)
        .stdout(io.stdout)
        .stderr(io.stderr);
    cmd.fd_mappings(mappings)
        .map_err(|_| ContainmentError::InvalidSpec("colliding child fd mappings".into()))?;
    let child = cmd.spawn();
    // The command owns the daemon-side copies; they must close now or the status pipe never reports EOF.
    drop(cmd);
    let child = child?;

    let status = LaunchStatus::watch(status);
    if let Some(join) = &spec.scope_join
        && let Err(error) = status.await_join(join, policy.scope_join_timeout)
    {
        kill_and_reap(child);
        return Err(error);
    }
    Ok((child, status, ack))
}

fn spawn_uncontained(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<Child, ContainmentError> {
    #[cfg(unix)]
    let inherited = inherited_fd(spec)?;
    #[cfg(not(unix))]
    let _ = inherited_fd(spec)?;
    let mut cmd = prefixed_command(&spec.supervisor, &spec.launcher_prefix, program);
    cmd.env_clear()
        .envs(env)
        .current_dir(&paths.worktree)
        .args(program_args);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdin(io.stdin).stdout(io.stdout).stderr(io.stderr);
    if let Some(token) = uncontained_token(spec)? {
        cmd.env(ENV_AGENT_TOKEN, token.as_str());
    }
    #[cfg(unix)]
    if let Some(fd) = inherited {
        cmd.fd_mappings(vec![FdMapping {
            parent_fd: fd,
            child_fd: INHERITED_CHILD_FD,
        }])
        .map_err(|_| ContainmentError::InvalidSpec("colliding child fd mappings".into()))?;
    }
    Ok(cmd.spawn()?)
}

/// A per-launch duplicate of the inherited fd; command-fds dup2s it into [`INHERITED_CHILD_FD`] in the child.
#[cfg(unix)]
fn inherited_fd(spec: &WorkerSandboxSpec) -> Result<Option<OwnedHandle>, ContainmentError> {
    Ok(spec
        .inherited_fds
        .first()
        .map(|fd| fd.try_clone())
        .transpose()?)
}

#[cfg(not(unix))]
fn inherited_fd(spec: &WorkerSandboxSpec) -> Result<Option<OwnedHandle>, ContainmentError> {
    if spec.inherited_fds.is_empty() {
        Ok(None)
    } else {
        Err(ContainmentError::ContainmentUnavailable {
            reason: "inherited file descriptors are unsupported on this platform".into(),
        })
    }
}

/// Marks every fd this process inherited from its parent CLOEXEC, once, before the first launch.
/// Sound because std and tokio open everything CLOEXEC: only fds our own parent leaked lack the flag.
#[cfg(target_os = "linux")]
fn mark_inherited_fds_cloexec() {
    static SWEPT: OnceLock<()> = OnceLock::new();
    SWEPT.get_or_init(|| {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return;
        };
        for fd in entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .filter(|fd| *fd > 2)
        {
            if let Ok(flags) = fcntl(fd, FcntlArg::F_GETFD) {
                let flags = FdFlag::from_bits_truncate(flags);
                if !flags.contains(FdFlag::FD_CLOEXEC) {
                    let _ = fcntl(fd, FcntlArg::F_SETFD(flags | FdFlag::FD_CLOEXEC));
                }
            }
        }
    });
}

fn prefixed_command(outer: &[OsString], inner: &[OsString], program: &OsStr) -> Command {
    let mut argv = outer
        .iter()
        .chain(inner.iter())
        .map(OsString::as_os_str)
        .chain(std::iter::once(program));
    let first = argv.next().expect("program is always present");
    let mut cmd = Command::new(first);
    cmd.args(argv);
    cmd
}

/// [`spawn_contained`], then [`PendingLaunch::ready`].
pub fn launch_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<ContainedChild, ContainmentError> {
    spawn_contained(policy, spec, program, args, io)?.ready()
}

/// Spawns `program` contained; with [`WorkerSandboxSpec::scope_join`] the launcher joins the lease scope before
/// bubblewrap forks and the join records its [`JoinOutcome`] (any failure before the launcher could join is
/// `Refused`). A scope join is only honoured contained and never beside a launcher prefix (its own cgroup).
pub fn spawn_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: impl AsRef<OsStr>,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    spawn_for_platform(
        WorkerPlatform::current(),
        policy,
        spec,
        program.as_ref(),
        args,
        io,
    )
}

pub(super) fn spawn_for_platform(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &OsStr,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    let launched = spawn_for_platform_inner(platform, policy, spec, program, args, io);
    if let (Err(_), Some(join)) = (&launched, &spec.scope_join) {
        join.settle(JoinOutcome::Refused);
    }
    launched
}

pub fn evaluate_worker_containment_policy(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> Result<ContainmentDecision, ContainmentError> {
    if platform == WorkerPlatform::Linux {
        return Ok(ContainmentDecision::RequireOsContainment);
    }
    let allow_local_trust =
        policy.allow_uncontained_local_workers || spec.allow_uncontained_local_workers;
    if !allow_local_trust {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!(
                "OS worker containment is unsupported on {}; explicitly enable allow_uncontained_local_workers for local-trust execution",
                platform.label()
            ),
        });
    }
    if spec.scope_join.is_some() {
        return Err(ContainmentError::JoinRefused {
            reason: format!(
                "lease scope joins require Linux cgroup v2 and bubblewrap, unsupported on {}",
                platform.label()
            ),
        });
    }
    if spec.agent_token_fd.is_some() {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: format!(
                "sealed token fds require Linux memfd, unsupported on {}; pass agent_bearer_token for local-trust launches",
                platform.label()
            ),
        });
    }
    if platform == WorkerPlatform::Windows && !spec.inherited_fds.is_empty() {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: "inherited file descriptors are unsupported on Windows".into(),
        });
    }
    if platform == WorkerPlatform::Windows
        && (spec.mcp_sock_path.is_some()
            || matches!(spec.network_mode, NetworkMode::EgressProxy { .. }))
    {
        return Err(ContainmentError::ContainmentUnavailable {
            reason: "Unix agent sockets are unsupported on Windows".into(),
        });
    }
    Ok(ContainmentDecision::LocalTrustUncontained { platform })
}

fn spawn_for_platform_inner(
    platform: WorkerPlatform,
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &OsStr,
    args: &[impl AsRef<OsStr>],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    if spec.scope_join.is_some() && !spec.launcher_prefix.is_empty() {
        return Err(ContainmentError::JoinRefused {
            reason: "a launcher prefix joins its own cgroup, which would leave the lease scope"
                .into(),
        });
    }
    let decision = evaluate_worker_containment_policy(platform, policy, spec)?;
    let paths = validate_spec(policy, spec)?;
    let env = collect_sandbox_env(spec, &paths);
    let program_args: Vec<OsString> = args.iter().map(|a| a.as_ref().to_owned()).collect();
    match decision {
        ContainmentDecision::LocalTrustUncontained { platform } => {
            tracing::warn!(
                audit = true,
                agent_id = %spec.agent_id,
                platform = platform.label(),
                "launching uncontained local-trust worker because allow_uncontained_local_workers is explicitly enabled"
            );
            let child = spawn_uncontained(spec, &paths, &env, program, &program_args, io)?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::UncontainedOverride,
            }
            .into())
        }
        ContainmentDecision::RequireOsContainment => {
            spawn_os_contained(policy, spec, &paths, &env, program, &program_args, io)
        }
    }
}

fn spawn_os_contained(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
    env: &BTreeMap<String, String>,
    program: &OsStr,
    program_args: &[OsString],
    io: SpawnIo,
) -> Result<PendingLaunch, ContainmentError> {
    #[cfg(target_os = "linux")]
    mark_inherited_fds_cloexec();

    match probe_containment_available(policy) {
        Ok(_probe) => {
            #[cfg(target_os = "linux")]
            {
                let (child, status, ack) =
                    spawn_bwrap_contained(policy, spec, paths, env, program, program_args, io)?;
                Ok(PendingLaunch {
                    launched: Some(ContainedChild {
                        child,
                        mode: ContainmentMode::Contained,
                    }),
                    handshake: Some(Handshake { status, ack }),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                unreachable!("Linux OS containment requires a Linux host")
            }
        }
        Err(unavailable) => {
            let allow_uncontained =
                policy.allow_uncontained_local_workers || spec.allow_uncontained_local_workers;
            if !allow_uncontained {
                return Err(unavailable);
            }
            if spec.scope_join.is_some() {
                return Err(ContainmentError::JoinRefused {
                    reason: format!("a lease scope join needs bubblewrap: {unavailable}"),
                });
            }
            tracing::warn!(
                audit = true,
                agent_id = %spec.agent_id,
                reason = %unavailable,
                "launching uncontained local worker because allow_uncontained_local_workers is explicitly enabled"
            );
            let child = spawn_uncontained(spec, paths, env, program, program_args, io)?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::UncontainedOverride,
            }
            .into())
        }
    }
}
