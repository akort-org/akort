//! What a contained CLI launch that did not come up proves, for every adapter that launches one.

use std::io::ErrorKind::{NotFound, PermissionDenied};
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, WorkerSandboxSpec, is_os_ro_mounted,
    probe_containment_available,
};
use akort_daemon_containment::exec_path::canonical_executable_file;

use crate::pool::{PoolError, redact_bearers};

const MAX_COMPLAINT_CHARS: usize = 200;

/// Containment releases a program only once its launch succeeded, so no failure here ever ran one: a refusal no retry
/// can fix (no containment, missing or unexecutable file), or a launch that died on its way.
pub fn contained_launch_error(adapter: &str, error: ContainmentError) -> PoolError {
    let permanent = match &error {
        ContainmentError::ContainmentUnavailable { .. } => true,
        ContainmentError::Io(io) => matches!(io.kind(), NotFound | PermissionDenied),
        _ => false,
    };
    let message = format!("{adapter}: {error}");
    match (permanent, error) {
        (true, _) => PoolError::LaunchRefused(message),
        (false, ContainmentError::LaunchRefused { .. }) => PoolError::NeverRan(format!(
            "{message}. The sandbox did not start: check akort-mcp-bridge and bubblewrap, then send again."
        )),
        (false, _) => PoolError::NeverRan(message),
    }
}

/// Refuses a contained launch of `program` when no file it names is visible inside `sandbox`.
pub fn refuse_hidden_program(
    adapter: &str,
    policy: &ContainmentPolicy,
    sandbox: &WorkerSandboxSpec,
    program: &Path,
) -> Result<(), PoolError> {
    let installed = installed_as(program, sandbox);
    let Some(hidden) = installed.first() else {
        return Ok(());
    };
    if installed.iter().any(|path| visible(policy, sandbox, path))
        || probe_containment_available(policy).is_err()
    {
        return Ok(());
    }
    Err(PoolError::LaunchRefused(format!(
        "{adapter} is installed at {}, which the sandbox cannot see (No such file or directory). Install it under /usr, then send again.",
        hidden.display()
    )))
}

/// The executables `program` can mean: itself, or every match of a bare name on the sandbox's `PATH`.
fn installed_as(program: &Path, sandbox: &WorkerSandboxSpec) -> Vec<PathBuf> {
    let candidates: Vec<PathBuf> = if program.is_absolute() {
        vec![program.to_path_buf()]
    } else if program.components().count() == 1 {
        let path = sandbox
            .extra_env
            .get("PATH")
            .map(Into::into)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .collect()
    } else {
        Vec::new()
    };
    candidates
        .into_iter()
        .filter(|path| canonical_executable_file(path).is_ok())
        .collect()
}

/// Both the name the sandbox execs and the file behind it must be mounted.
fn visible(policy: &ContainmentPolicy, sandbox: &WorkerSandboxSpec, path: &Path) -> bool {
    let mounts: Vec<&PathBuf> = [
        &policy.extra_ro_paths,
        &sandbox.allowed_ro_paths,
        &sandbox.allowed_rw_paths,
        &sandbox.rw_paths,
        &sandbox.ro_state_files,
    ]
    .into_iter()
    .flatten()
    .chain([&sandbox.worktree_path])
    .chain(&sandbox.egress_forwarder)
    .collect();
    let mounted = |path: &Path| {
        is_os_ro_mounted(path)
            || mounts.iter().any(|mount| {
                path.starts_with(mount)
                    || std::fs::canonicalize(mount).is_ok_and(|mount| path.starts_with(mount))
            })
    };
    canonical_executable_file(path).is_ok_and(|file| mounted(path) && mounted(&file))
}

/// What bubblewrap or the launcher's shell, which runs as `--`, wrote in `line`; the CLI's own words may be private.
pub fn launcher_complaint(line: &str) -> Option<String> {
    let line = line.trim();
    let complaint = match line.strip_prefix("--: ") {
        Some(shell) => shell.strip_prefix("line 1: ").unwrap_or(shell),
        None => line.starts_with("bwrap: ").then_some(line)?,
    };
    Some(
        redact_bearers(complaint)
            .chars()
            .take(MAX_COMPLAINT_CHARS)
            .collect(),
    )
}

#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_launch_tests.rs"]
mod tests;
