use super::*;

pub(super) fn canonical_mount_paths<'a>(
    raw_paths: impl Iterator<Item = &'a PathBuf>,
    label: &str,
) -> Result<Vec<PathBuf>, ContainmentError> {
    let mut paths = Vec::new();
    for raw in raw_paths {
        rejects_host_secret_exposure(raw, label)?;
        let canon = std::fs::canonicalize(raw).map_err(|error| {
            ContainmentError::InvalidSpec(format!(
                "{label} entry {} is invalid: {error}",
                raw.display()
            ))
        })?;
        rejects_host_secret_exposure(&canon, label)?;
        if !paths.contains(&canon) {
            paths.push(canon);
        }
    }
    Ok(paths)
}

pub(super) fn collect_sandbox_env(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in &spec.env_allowlist {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.clone(), value);
        }
    }
    env.entry("PATH".to_owned())
        .or_insert_with(|| "/usr/local/bin:/usr/bin:/bin".to_owned());
    env.entry("HOME".to_owned())
        .or_insert_with(|| "/tmp".to_owned());
    for (key, value) in &spec.extra_env {
        env.insert(key.clone(), value.clone());
    }
    env.insert(ENV_AGENT_ID.to_owned(), spec.agent_id.clone());
    env.insert(
        ENV_WORKTREE.to_owned(),
        paths.worktree.to_string_lossy().into_owned(),
    );
    if let Some(mcp_sock) = &paths.mcp_sock_path {
        env.insert(
            ENV_MCP_SOCK.to_owned(),
            mcp_sock.to_string_lossy().into_owned(),
        );
    }
    if let Some(egress_sock) = &paths.egress_sock_path {
        env.insert(
            ENV_EGRESS_SOCK.to_owned(),
            egress_sock.to_string_lossy().into_owned(),
        );
        env.entry("NO_PROXY".to_owned()).or_default();
    }
    // The bearer never enters this map: bwrap `--setenv` would put it in argv.
    env.remove(ENV_AGENT_TOKEN);
    env
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mount {
    RoBind(PathBuf),
    Bind(PathBuf),
    Symlink { target: PathBuf, link: PathBuf },
}

#[cfg(target_os = "linux")]
fn host_path_or_symlink(path: &str) -> Option<Mount> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        Some(Mount::Symlink {
            target,
            link: path.into(),
        })
    } else {
        Some(Mount::RoBind(path.into()))
    }
}

#[cfg(target_os = "linux")]
const OS_RO_EXEC_ROOTS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/nix/store",
    "/run/current-system/sw",
];

pub fn is_os_ro_mounted(canonical_path: &Path, state_dir: &Path) -> bool {
    let _ = state_dir;
    #[cfg(target_os = "linux")]
    {
        OS_RO_EXEC_ROOTS.iter().any(|root| {
            canonical_path.starts_with(root)
                || std::fs::canonicalize(root)
                    .ok()
                    .is_some_and(|canon_root| canonical_path.starts_with(canon_root))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = canonical_path;
        false
    }
}

pub fn resolve_contained_executable(
    command: &str,
    workspace_path: &Path,
    env_path: Option<&str>,
) -> Result<PathBuf, ContainmentError> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(ContainmentError::InvalidSpec(
            "contained executable command must be non-empty".into(),
        ));
    }
    let raw = Path::new(trimmed);
    let is_bare = !raw.is_absolute()
        && !trimmed.contains(std::path::MAIN_SEPARATOR)
        && !trimmed.contains('/')
        && matches!(
            (raw.components().next(), raw.components().nth(1)),
            (Some(std::path::Component::Normal(_)), None)
        );
    if !raw.is_absolute() && !is_bare {
        let workspace_canon = std::fs::canonicalize(workspace_path).map_err(|err| {
            ContainmentError::InvalidSpec(format!(
                "contained workspace path {} invalid: {err}",
                workspace_path.display()
            ))
        })?;
        let candidate = workspace_canon.join(raw);
        let canon = crate::exec_path::canonical_executable_file(&candidate).map_err(|reason| {
            ContainmentError::InvalidSpec(format!("contained executable invalid: {reason}"))
        })?;
        if !canon.starts_with(&workspace_canon) {
            return Err(ContainmentError::InvalidSpec(format!(
                "workspace-relative contained executable {trimmed:?} escapes workspace {}",
                workspace_canon.display()
            )));
        }
        return Ok(canon);
    }
    if raw.is_absolute() {
        return crate::exec_path::canonical_executable_file(raw).map_err(|reason| {
            ContainmentError::InvalidSpec(format!("contained executable invalid: {reason}"))
        });
    }
    let workspace_canon = std::fs::canonicalize(workspace_path).ok();
    let env_dirs: Vec<PathBuf> = env_path
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|d| !d.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let fallback_dirs = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .into_iter()
        .map(PathBuf::from);
    for dir in env_dirs.into_iter().chain(fallback_dirs) {
        if dir.is_absolute() {
            if let Ok(canon) = crate::exec_path::canonical_executable_file(&dir.join(raw)) {
                return Ok(canon);
            }
        } else if let Some(ws_canon) = &workspace_canon {
            let candidate = ws_canon.join(&dir).join(raw);
            if let Ok(canon) = crate::exec_path::canonical_executable_file(&candidate)
                && canon.starts_with(ws_canon)
            {
                return Ok(canon);
            }
        }
    }
    Err(ContainmentError::InvalidSpec(format!(
        "contained executable {trimmed:?} not found on PATH or standard OS directories"
    )))
}

#[cfg(target_os = "linux")]
pub(super) fn os_ro_mounts() -> Vec<Mount> {
    let mut mounts = vec![Mount::RoBind("/usr".into())];
    mounts.extend(
        ["/bin", "/sbin", "/lib", "/lib64"]
            .into_iter()
            .filter_map(host_path_or_symlink),
    );
    mounts.extend(
        ["/nix/store", "/run/current-system/sw"]
            .into_iter()
            .filter(|entry| Path::new(entry).is_dir())
            .map(|entry| Mount::RoBind(entry.into())),
    );
    // Mount only TLS/runtime config from /etc; deliberately omit /etc/resolv.conf.
    mounts.extend(
        [
            "/etc/ca-certificates",
            "/etc/ssl/certs",
            "/etc/ssl/openssl.cnf",
            "/etc/pki",
            "/etc/alternatives",
            "/etc/ld.so.cache",
            "/etc/ld.so.conf",
            "/etc/ld.so.conf.d",
            "/etc/localtime",
        ]
        .into_iter()
        .filter(|entry| Path::new(entry).exists())
        .map(|entry| Mount::RoBind(entry.into())),
    );
    mounts.extend(host_path_or_symlink("/etc/ssl/cert.pem"));
    mounts
}

#[cfg(target_os = "linux")]
pub(super) fn worker_mounts(
    spec: &WorkerSandboxSpec,
    paths: &ValidatedPaths,
) -> Result<Vec<Mount>, ContainmentError> {
    let mut mounts = os_ro_mounts();
    let after_os = mounts.len();
    mounts.extend(paths.allowed_rw_paths.iter().cloned().map(Mount::Bind));
    mounts.extend(paths.ro_paths.iter().cloned().map(Mount::RoBind));
    mounts.extend(paths.ro_state_files.iter().cloned().map(Mount::RoBind));
    mounts.extend(paths.forwarder_bridge.iter().cloned().map(Mount::RoBind));
    mounts.push(Mount::Bind(paths.worktree.clone()));
    mounts.extend(paths.rw_paths.iter().cloned().map(Mount::Bind));
    let socket_grants: Vec<&PathBuf> = match (&paths.mcp_sock_path, &paths.egress_sock_path) {
        // Both sockets granted: RO-bind their shared dir so a daemon restart rebinds new socket inodes cleanly.
        (Some(mcp), Some(egress))
            if mcp.parent() == Some(paths.agent_socket_dir.as_path())
                && egress.parent() == Some(paths.agent_socket_dir.as_path()) =>
        {
            mounts.push(Mount::RoBind(paths.agent_socket_dir.clone()));
            vec![&paths.agent_socket_dir]
        }
        (mcp, egress) => {
            let sockets: Vec<&PathBuf> = [mcp, egress].into_iter().flatten().collect();
            mounts.extend(sockets.iter().map(|socket| Mount::Bind((*socket).clone())));
            sockets
        }
    };
    if let Some(program) = &spec.cli_program {
        let env = collect_sandbox_env(spec, paths);
        let cli = cli_program::cli_mounts(&cli_scope(&mounts, spec, paths, &env), program)?;
        // Below every other bind, so a package folder never hides a worktree inside it.
        mounts.splice(after_os..after_os, cli);
    }
    let state_dir_grants: Vec<&PathBuf> = socket_grants
        .into_iter()
        .chain(paths.rw_paths.iter())
        .chain(paths.ro_state_files.iter())
        .collect();
    validate_mounts(&mounts, &paths.state_dir, &state_dir_grants)?;
    Ok(mounts)
}

#[cfg(target_os = "linux")]
pub(super) fn cli_scope<'a>(
    planned: &'a [Mount],
    spec: &WorkerSandboxSpec,
    paths: &'a ValidatedPaths,
    env: &'a BTreeMap<String, String>,
) -> cli_program::Scope<'a> {
    let user_homes = [
        std::env::var_os("HOME").map(PathBuf::from),
        spec.extra_env.get("HOME").map(PathBuf::from),
    ];
    cli_program::Scope {
        planned,
        state_dir: &paths.state_dir,
        user_homes: user_homes
            .into_iter()
            .flatten()
            .filter(|home| home.is_absolute())
            .collect(),
        search_path: OsStr::new(env.get("PATH").map_or("", String::as_str)),
    }
}

/// Where `program` is installed when no file it can mean is visible inside `spec`'s sandbox.
pub fn hidden_program(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
    program: &Path,
) -> Result<Option<PathBuf>, ContainmentError> {
    #[cfg(target_os = "linux")]
    {
        let paths = validate_spec(policy, spec)?;
        let mounts = worker_mounts(spec, &paths)?;
        let env = collect_sandbox_env(spec, &paths);
        let scope = cli_scope(&mounts, spec, &paths, &env);
        Ok(cli_program::hidden(&scope, program))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, spec, program);
        Ok(None)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn validate_mounts(
    mounts: &[Mount],
    state_dir: &Path,
    state_dir_grants: &[&PathBuf],
) -> Result<(), ContainmentError> {
    for mount in mounts {
        let (Mount::RoBind(source) | Mount::Bind(source)) = mount else {
            continue;
        };
        let canon = std::fs::canonicalize(source).map_err(|error| {
            ContainmentError::InvalidSpec(format!(
                "mount source {} is not accessible: {error}",
                source.display()
            ))
        })?;
        if state_dir_grants.iter().any(|granted| **granted == canon) {
            continue;
        }
        reject_state_dir_overlap(&canon, state_dir, "mount source")?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn append_mounts(args: &mut Vec<OsString>, mounts: &[Mount]) {
    for mount in mounts {
        let (flag, source, dest) = match mount {
            Mount::RoBind(path) => ("--ro-bind", path, path),
            Mount::Bind(path) => ("--bind", path, path),
            Mount::Symlink { target, link } => ("--symlink", target, link),
        };
        args.push(flag.into());
        args.push(source.as_os_str().to_owned());
        args.push(dest.as_os_str().to_owned());
    }
}

#[cfg(target_os = "linux")]
pub fn planned_bwrap_mount_args(
    policy: &ContainmentPolicy,
    spec: &WorkerSandboxSpec,
) -> Result<Vec<OsString>, ContainmentError> {
    let paths = validate_spec(policy, spec)?;
    let mounts = worker_mounts(spec, &paths)?;
    let mut args = Vec::new();
    append_mounts(&mut args, &mounts);
    Ok(args)
}
