//! The steps around the memory group prefix: they give `systemd-run` a stderr we read, and the program its own.

use super::*;
use crate::resources::LaunchPrefix;

/// Keeps the program's own stderr meanwhile; the slot is free because a placed launch never joins a lease scope.
const OWN_STDERR_CHILD_FD: i32 = SCOPE_JOIN_CHILD_FD;

/// Who lets the program run once the launch is in its memory group.
#[derive(Clone, Copy)]
pub(super) enum Release {
    /// The sandbox's trampoline, as in every contained launch.
    Trampoline,
    /// The last step before the supervisor, since an uncontained launch has no trampoline.
    OwnStep,
}

/// A status socket whose child end goes to [`STATUS_CHILD_FD`].
pub(super) struct StatusPair {
    pub(super) child: OwnedHandle,
    pub(super) handshake: Handshake,
}

pub(super) fn status_pair() -> std::io::Result<StatusPair> {
    let (ours, child) = std::os::unix::net::UnixStream::pair()?;
    let ack = Ack(ours.try_clone()?);
    let status = LaunchStatus::watch(ours).placing(true);
    Ok(StatusPair {
        child: child.into(),
        handshake: Handshake { status, ack },
    })
}

/// What goes in front of the sandbox or program, supervisor included, and `systemd-run`'s variables. Every step execs.
pub(super) fn outer_argv(
    prefix: Option<LaunchPrefix>,
    release: Release,
    spec: &WorkerSandboxSpec,
) -> (Vec<OsString>, Vec<(OsString, OsString)>) {
    let Some(prefix) = prefix else {
        return (spec.supervisor.clone(), Vec::new());
    };
    let mut argv = shell_step(divert_stderr());
    argv.extend(prefix.argv);
    argv.extend(shell_step(report_placed(release)));
    argv.extend(spec.supervisor.iter().cloned());
    (argv, prefix.env)
}

/// Named `--` like the other launch steps, so a failing `exec` is recognised as ours.
fn shell_step(script: String) -> Vec<OsString> {
    vec!["/bin/sh".into(), "-c".into(), script.into(), "--".into()]
}

fn divert_stderr() -> String {
    format!("exec {OWN_STDERR_CHILD_FD}>&2 2>&{STATUS_CHILD_FD}; exec \"$@\"")
}

fn report_placed(release: Release) -> String {
    let restore = format!("exec 2>&{OWN_STDERR_CHILD_FD} {OWN_STDERR_CHILD_FD}>&-;");
    match release {
        Release::Trampoline => {
            format!("{restore} printf '\\{PLACED:03o}' >&{STATUS_CHILD_FD} || exit 96; exec \"$@\"")
        }
        Release::OwnStep => format!(
            "{restore} printf '\\{PLACED:03o}R' >&{STATUS_CHILD_FD} || exit 96; IFS= read -r akort_ack <&{STATUS_CHILD_FD} && [ \"$akort_ack\" = A ] || exit 95; exec {STATUS_CHILD_FD}>&-; exec \"$@\""
        ),
    }
}
