//! What a contained CLI launch that did not come up proves, for every adapter that launches one.

use std::io::ErrorKind::{NotFound, PermissionDenied};
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, WorkerSandboxSpec, is_os_ro_mounted,
    probe_containment_available,
};
use akort_daemon_containment::exec_path::canonical_executable_file;

use crate::pool::{NotRun, PoolError};

/// Containment releases a program only once its launch succeeded, so no failure here ever ran one: a refusal no retry
/// can fix (no containment, missing or unexecutable file), or a launch that died on its way.
pub fn contained_launch_error(adapter: &'static str, error: ContainmentError) -> PoolError {
    let permanent = match &error {
        ContainmentError::ContainmentUnavailable { .. } => true,
        ContainmentError::Io(io) => matches!(io.kind(), NotFound | PermissionDenied),
        _ => false,
    };
    if permanent {
        return PoolError::LaunchRefused(format!("{adapter}: {error}"));
    }
    let sandbox = matches!(error, ContainmentError::LaunchRefused { .. });
    let error = error.to_string();
    PoolError::NeverRan(match sandbox {
        true => NotRun::Sandbox { adapter, error },
        false => NotRun::Containment { adapter, error },
    })
}

/// Refuses a contained launch of `program` when no file it names is visible inside `sandbox`.
pub fn refuse_hidden_program(
    adapter: &'static str,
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
    Err(PoolError::NeverRan(NotRun::Hidden {
        adapter,
        program: hidden.clone(),
    }))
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

/// Whether `line` is the launcher's shell, which runs as `--`, failing; only with exit code 126 or 127 was it its `exec`.
pub fn is_launcher_complaint(line: &str) -> bool {
    line.starts_with("--: ")
}

/// Whether a shell that could not exec its program exits with `code`.
pub fn is_exec_failure(code: i32) -> bool {
    matches!(code, 126 | 127)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_launch_tests.rs"]
mod tests;
