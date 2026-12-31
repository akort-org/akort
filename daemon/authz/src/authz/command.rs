use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use tonic::Status;

use super::actions::CommandAction;
use super::fences::verify_agent_state_fences;
use super::read::BRIDGE_LIMITED;
use super::roles::{CanonicalRole, agent_allowlist, capability_allowed, effective_role_class};
use super::scope::non_empty;
use crate::identity::ActorKind;
use crate::state::DaemonState;

mod lease_verify;
mod mission;
mod plan;
mod project;
mod review_pr;
mod tree;

/// Exact incoming command identity for replay-aware pre-replay authorization checks.
#[derive(Debug, Clone, Copy)]
pub struct ReplayContext<'a> {
    pub method: &'a str,
    pub client_request_id: &'a str,
    pub request_bytes: &'a [u8],
}

/// Authorizes without a `ReplayContext`, so replay-only exceptions (post-unlink PR retry) are denied.
pub fn authorize_command_with_sql(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
) -> Result<(), Status> {
    authorize_command_with_replay(sql, state, actor, action, target, None)
}

pub fn authorize_command_with_replay(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> Result<(), Status> {
    match &actor.kind {
        ActorKind::Owner => Ok(()),
        ActorKind::Device => match action {
            CommandAction::OwnerOnly(method) => Err(Status::permission_denied(format!(
                "paired device is not authorized for owner-only command {method}"
            ))),
            CommandAction::DeclareResource => Err(Status::permission_denied(
                "paired device is not authorized for owner-only command DeclareResourceRequest",
            )),
            CommandAction::ReviewDelta => Err(Status::permission_denied(
                "review_delta requires root or owner",
            )),
            // review_submit's binding and round-budget exemption is the Owner's alone; decide relies on this deny.
            CommandAction::ReviewSubmit { .. } => Err(Status::permission_denied(
                "review_submit requires a bound reviewer or the owner",
            )),
            CommandAction::UpdateScope { criteria } => crate::waiver::deny_waiver(
                sql,
                target,
                criteria,
                "paired device may not waive scope criteria",
            ),
            CommandAction::UpdateStage { waive: true, .. } => Err(Status::permission_denied(
                "paired device may not waive stage checks",
            )),
            _ => Ok(()),
        },
        ActorKind::Agent {
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
            ..
        } => {
            // Without a ledger only canonical keys resolve; custom keys fail closed.
            let resolved = sql.map_or_else(
                || CanonicalRole::parse(role_key),
                |conn| effective_role_class(conn, role_key),
            );
            let role = verify_agent_state_fences(
                state,
                agent_id,
                role_key,
                resolved,
                mission_id,
                *owner_epoch,
                *pin_generation,
            )?;
            if non_empty(target.mission_id.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission mutation denied"));
            }
            if target.owner_epoch != 0 && target.owner_epoch != *owner_epoch {
                return Err(Status::permission_denied(
                    "target owner_epoch does not match agent token",
                ));
            }
            authorize_agent_command(&AgentCall {
                sql,
                state,
                role,
                agent_id,
                mission_id,
                actor_principal: &actor.principal,
                actor_device: &actor.device,
                action,
                target,
                replay,
            })
        }
        ActorKind::Bridge { .. } => match action {
            CommandAction::BrowserBinding(_) => Ok(()),
            _ => Err(Status::permission_denied(BRIDGE_LIMITED)),
        },
    }
}

/// One agent command after the caller's token, pin and target fences passed.
#[derive(Clone, Copy)]
pub(super) struct AgentCall<'a> {
    pub(super) sql: Option<&'a rusqlite::Connection>,
    pub(super) state: &'a DaemonState,
    pub(super) role: CanonicalRole,
    pub(super) agent_id: &'a str,
    pub(super) mission_id: &'a str,
    pub(super) actor_principal: &'a str,
    pub(super) actor_device: &'a str,
    pub(super) action: &'a CommandAction,
    pub(super) target: &'a v1::Target,
    pub(super) replay: Option<ReplayContext<'a>>,
}

pub(super) const MISROUTED: &str = "command is not authorized by its command family";

/// Denies an action whose family has no arm for it.
fn misrouted() -> Status {
    tracing::error!("{MISROUTED}");
    Status::permission_denied(MISROUTED)
}

/// Picks the family for each action; no wildcard, so a new action fails to compile until it is routed.
pub(super) fn authorize_agent_command(call: &AgentCall<'_>) -> Result<(), Status> {
    let allow = agent_allowlist(call.sql, call.state, call.agent_id);
    let has = |cap| capability_allowed(call.role, allow.as_deref(), cap);
    match call.action {
        CommandAction::StageBatch
        | CommandAction::UpdateStage { .. }
        | CommandAction::UpdateTodo { .. }
        | CommandAction::AskParent { .. }
        | CommandAction::AnswerRequest { .. }
        | CommandAction::Escalate => mission::authorize(call, &has),
        CommandAction::Spawn { .. }
        | CommandAction::OpenWave { .. }
        | CommandAction::SealWave { .. }
        | CommandAction::AgentControl { .. }
        | CommandAction::StopSubtree { .. }
        | CommandAction::StopAll { .. }
        | CommandAction::RootTreeControl
        | CommandAction::SetWatcher { .. }
        | CommandAction::NotifyWatcherParent { .. } => tree::authorize(call, &has),
        CommandAction::PlanEdit { .. }
        | CommandAction::RunReady { .. }
        | CommandAction::ReviewDelta
        | CommandAction::AttachDesign
        | CommandAction::PlanCompact { .. }
        | CommandAction::GrantFiles
        | CommandAction::ReleaseFiles { .. }
        | CommandAction::PublishContract { .. }
        | CommandAction::UpdateScope { .. } => plan::authorize(call, &has),
        CommandAction::LeaseAcquire { .. }
        | CommandAction::LeaseRelease { .. }
        | CommandAction::LeaseCancelWait { .. }
        | CommandAction::PlanVerifyLane => lease_verify::authorize(call, &has),
        CommandAction::ReviewSubmit { .. }
        | CommandAction::TriageFinding { .. }
        | CommandAction::UpdateFinding { .. }
        | CommandAction::LaneComplete
        | CommandAction::RetryLanding { .. }
        | CommandAction::PrMutate { .. } => review_pr::authorize(call, &has),
        CommandAction::DocsWrite
        | CommandAction::UpsertScheduledTask { .. }
        | CommandAction::DeleteScheduledTask { .. }
        | CommandAction::RunScheduledTaskNow { .. }
        | CommandAction::SetPermissions
        | CommandAction::DeclareResource
        | CommandAction::OwnerOnly(_)
        | CommandAction::OwnerOrDeviceOnly(_)
        | CommandAction::BrowserBinding(_) => project::authorize(call),
    }
}
