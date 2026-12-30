use akort_daemon_authz::authz::ActorKind;

use super::Actor;

/// Commands that launch new agent work, refused from every actor while the daemon drains for an update.
pub(super) const DRAIN_REFUSED_LAUNCHES: &[&str] = &[
    "SpawnRequest",
    "RunReadyRequest",
    "ResumeAgentRequest",
    "RestartAgentRequest",
    "ResumeTreeRequest",
    "OpenWaveRequest",
    "DispatchBranchRequest",
    "RunRemoteCommandRequest",
    "HandoffMissionRequest",
    "RunScheduledTaskNowRequest",
];

/// While draining: agents finish their in-flight turns but launch nothing; other actors may only cancel the update.
pub(crate) fn admitted_while_draining(method: &str, actor: &Actor) -> bool {
    if method == "CancelUpdateRequest" {
        return true;
    }
    matches!(actor.kind, ActorKind::Agent { .. }) && !DRAIN_REFUSED_LAUNCHES.contains(&method)
}

pub(crate) const DRAINING_FOR_UPDATE: &str =
    "akortd is draining for an update and admits no new work; retry after it restarts";
