//! What a contained CLI launch that did not come up proves, for every adapter that launches one.

use std::io::ErrorKind::{NotFound, PermissionDenied};
use std::path::Path;

use akort_daemon_containment::containment::{
    ContainmentError, ContainmentPolicy, WorkerSandboxSpec, hidden_program,
    probe_containment_available,
};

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
    let refused = match hidden_program(policy, sandbox, program) {
        Ok(None) => return Ok(()),
        Ok(Some(program)) => PoolError::NeverRan(NotRun::Hidden { adapter, program }),
        Err(error) => contained_launch_error(adapter, error),
    };
    // Without a sandbox the launch path decides.
    match probe_containment_available(policy) {
        Ok(_) => Err(refused),
        Err(_) => Ok(()),
    }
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
