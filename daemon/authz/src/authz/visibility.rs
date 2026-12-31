use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use prost::Message;
use rusqlite::{OptionalExtension, params};

use super::command::ReplayContext;
use super::roles::{
    BuiltInTool, CanonicalRole, capability_allowed, effective_role_class, role_allowlist,
};
use super::schedule::holder_authorized_for_agent;
use super::scope::{
    canonical_agent_mission, canonical_node_mission, canonical_thread_agent, is_direct_child,
    is_direct_scope_role, non_empty,
};
use super::transcript_scope::{self, ImportMemo, artifact_readable_by_mission};
use crate::error::DaemonError;
use crate::identity::ActorKind;
use crate::state::{DaemonState, ref_id};
use crate::transcript::{Transcripts, is_imported_thread};

pub fn agent_mission(actor: &Actor) -> Option<&str> {
    match &actor.kind {
        ActorKind::Agent { mission_id, .. } => Some(mission_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    }
}

/// Row filters: `Ok(mission)` scopes an agent, `Err(true)` admits owner/device, `Err(false)` hides everything from a bridge.
fn row_mission(actor: &Actor) -> Result<&str, bool> {
    match &actor.kind {
        ActorKind::Agent { mission_id, .. } => Ok(mission_id.as_str()),
        ActorKind::Owner | ActorKind::Device => Err(true),
        ActorKind::Bridge { .. } => Err(false),
    }
}

/// A read caller plus the effective capability set (`effective_role_class` ∩ `role_allowlist`) resolved once per read.
pub struct Viewer<'a> {
    pub actor: &'a Actor,
    pub(super) role: Option<CanonicalRole>,
    pub(super) allow: Option<Vec<String>>,
    /// Decides import scopes and artifact links; without it both deny.
    pub(super) transcripts: Option<Transcripts<'a>>,
    pub(super) imports: ImportMemo,
}

impl<'a> Viewer<'a> {
    pub fn new(
        actor: &'a Actor,
        role: Option<CanonicalRole>,
        allow: Option<Vec<String>>,
        transcripts: Option<Transcripts<'a>>,
    ) -> Self {
        Self {
            actor,
            role,
            allow,
            transcripts,
            imports: ImportMemo::default(),
        }
    }

    /// The viewer for `actor` on one snapshot, an agent's effective role class and allowlist read from `sql`.
    pub fn resolve(sql: &'a rusqlite::Connection, actor: &'a Actor) -> Self {
        let (role, allow) = match &actor.kind {
            ActorKind::Agent { role_key, .. } => (
                effective_role_class(sql, role_key),
                role_allowlist(sql, role_key),
            ),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => (None, None),
        };
        Self::new(actor, role, allow, Some(Transcripts::new(sql)))
    }

    /// Canonical role key, no `UpdateRole` narrowing.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn canonical(actor: &'a Actor) -> Self {
        let role = match &actor.kind {
            ActorKind::Agent { role_key, .. } => CanonicalRole::parse(role_key),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
        };
        Self::new(actor, role, None, None)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn reading(self, transcripts: Transcripts<'a>) -> Self {
        Self {
            transcripts: Some(transcripts),
            ..self
        }
    }

    /// The snapshot's transcript, for a read that already authorized its rows.
    #[doc(hidden)]
    pub fn transcripts(&self) -> Result<Transcripts<'a>, DaemonError> {
        self.transcripts
            .ok_or_else(|| DaemonError::Unsupported("this viewer reads no transcript".into()))
    }

    /// Effective capability check for an agent viewer; owner/device have no role and predicates admit them first.
    pub fn has(&self, cap: BuiltInTool) -> bool {
        self.role
            .is_some_and(|role| capability_allowed(role, self.allow.as_deref(), cap))
    }
}

pub fn agent_can_see_agent(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    candidate_agent_id: &str,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => {
            if candidate_agent_id == agent_id {
                return true;
            }
            if canonical_agent_mission(state, candidate_agent_id) != Some(mission_id.as_str()) {
                return false;
            }
            match viewer.role {
                Some(_) if !viewer.has(BuiltInTool::SubtreeRead) => false,
                Some(role) if is_direct_scope_role(role) => {
                    is_direct_child(state, agent_id, candidate_agent_id)
                }
                Some(_) => true,
                None => false,
            }
        }
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_node(state: &DaemonState, viewer: &Viewer<'_>, node_id: &str) -> bool {
    match row_mission(viewer.actor) {
        Err(all) => all,
        Ok(mission_id) => canonical_node_mission(state, node_id) == Some(mission_id),
    }
}

/// True when the incoming `ReplayContext` is a retry of this exact agent's `Completed`
/// `UnlinkPrRequest` for `pr_id`: same receipt key, `owner_epoch`, and canonical `command_digest`.
/// Without a `ReplayContext` the post-unlink retry exception is never granted.
pub(super) fn own_unlink_pr_receipt(
    sql: Option<&rusqlite::Connection>,
    actor_principal: &str,
    actor_device: &str,
    pr_id: &str,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> bool {
    const UNLINK_PR_METHOD: &str = "UnlinkPrRequest";
    let (Some(conn), Some(ctx)) = (sql, replay) else {
        return false;
    };
    if actor_principal.is_empty()
        || actor_device.is_empty()
        || target.environment_id.is_empty()
        || ctx.method != UNLINK_PR_METHOD
        || ctx.client_request_id.is_empty()
    {
        return false;
    }
    type ReceiptCheckRow = (Vec<u8>, Vec<u8>, Vec<u8>, String);
    let Ok(Some(row)) = conn
        .query_row(
            "SELECT request, receipt, command_digest, owner_epoch
             FROM receipts
             WHERE actor = ?1
               AND device_id = ?2
               AND environment_id = ?3
               AND client_request_id = ?4
               AND method = 'UnlinkPrRequest'",
            params![
                actor_principal,
                actor_device,
                target.environment_id,
                ctx.client_request_id
            ],
            |row| -> rusqlite::Result<ReceiptCheckRow> {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            },
        )
        .optional()
    else {
        return false;
    };
    let (request_bytes, receipt_bytes, stored_command_digest, recorded_epoch) = row;
    if recorded_epoch.parse::<u64>().ok() != Some(target.owner_epoch) {
        return false;
    }
    let incoming_digest = crate::storage::command_digest(ctx.method, ctx.request_bytes);
    if stored_command_digest != incoming_digest {
        return false;
    }
    let Ok(receipt) = v1::Receipt::decode(receipt_bytes.as_slice()) else {
        return false;
    };
    if receipt.phase != Some(v1::ReceiptPhase::Completed as i32)
        || !receipt.result.as_ref().is_some_and(|r| r.id == pr_id)
    {
        return false;
    }
    let Ok(recorded_req) = v1::UnlinkPrRequest::decode(request_bytes.as_slice()) else {
        return false;
    };
    let Some(req_target) = recorded_req.meta.and_then(|meta| meta.target) else {
        return false;
    };
    req_target.entity_id.as_deref() == Some(pr_id)
        && non_empty(req_target.node_id.as_ref()) == non_empty(target.node_id.as_ref())
}

pub fn agent_can_see_thread(state: &DaemonState, viewer: &Viewer<'_>, thread_id: &str) -> bool {
    if is_imported_thread(thread_id) {
        return transcript_scope::imported_thread_visible_to(viewer, thread_id);
    }
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent { .. } => canonical_thread_agent(state, thread_id)
            .is_some_and(|owner| agent_can_see_agent(state, viewer, owner)),
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_lease_holder(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    holder_id: &str,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => viewer
            .role
            .filter(|_| viewer.has(BuiltInTool::LeaseManage))
            .is_some_and(|role| {
                holder_authorized_for_agent(state, role, agent_id, mission_id, holder_id)
            }),
        ActorKind::Bridge { .. } => false,
    }
}

pub(super) fn mission_from_identifier<'a>(
    state: &'a DaemonState,
    identifier: &'a str,
) -> Option<&'a str> {
    if identifier.is_empty() {
        return None;
    }
    if let Some(agent_id) = identifier.strip_prefix("agent:") {
        return canonical_agent_mission(state, agent_id);
    }
    if let Some(mission_id) = identifier.strip_prefix("mission:") {
        return state.get::<v1::Mission>(mission_id).map(|_| mission_id);
    }
    canonical_agent_mission(state, identifier)
        .or_else(|| canonical_node_mission(state, identifier))
        .or_else(|| state.get::<v1::Mission>(identifier).map(|_| identifier))
        .or_else(|| {
            canonical_thread_agent(state, identifier)
                .and_then(|owner| canonical_agent_mission(state, owner))
        })
}

pub fn agent_can_see_artifact(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    artifact: &v1::Artifact,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => {
            artifact_readable_by_mission(state, viewer.transcripts, mission_id, agent_id, artifact)
        }
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_stage(state: &DaemonState, viewer: &Viewer<'_>, stage: &v1::Stage) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let Some(owner) = stage.owner.as_ref() else {
        return false;
    };
    match owner.kind.as_str() {
        "missions" => owner.id == mission_id,
        "agents" => agent_can_see_agent(state, viewer, &owner.id),
        "plan_nodes" => agent_can_see_node(state, viewer, &owner.id),
        _ => false,
    }
}

pub fn agent_can_see_stage_check(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    check: &v1::StageCheck,
) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::Stage>(&check.stage_id)
        .is_some_and(|stage| agent_can_see_stage(state, viewer, stage))
}

pub fn agent_can_see_pr(state: &DaemonState, viewer: &Viewer<'_>, pr: &v1::PullRequest) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    !pr.lane_id.is_empty() && canonical_node_mission(state, &pr.lane_id) == Some(mission_id)
}

pub fn agent_can_see_pr_id(state: &DaemonState, viewer: &Viewer<'_>, pr_id: &str) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::PullRequest>(pr_id)
        .is_some_and(|pr| agent_can_see_pr(state, viewer, pr))
}

pub fn agent_can_see_watcher(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    watcher: &v1::Watcher,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => match viewer.role {
            Some(CanonicalRole::Watcher) => watcher.root_id == *agent_id,
            Some(_) if viewer.has(BuiltInTool::WatcherSet) => {
                canonical_agent_mission(state, &watcher.root_id) == Some(mission_id.as_str())
            }
            _ => false,
        },
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_watcher_run(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    run: &v1::WatcherRun,
) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::Watcher>(&run.watcher_id)
        .is_some_and(|watcher| agent_can_see_watcher(state, viewer, watcher))
}

pub fn agent_can_see_edge(state: &DaemonState, viewer: &Viewer<'_>, edge: &v1::Edge) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let other_mission =
        |nid: &str| canonical_node_mission(state, nid).is_some_and(|found| found != mission_id);
    if other_mission(&edge.dependent_id) || other_mission(&edge.prerequisite_id) {
        return false;
    }
    agent_can_see_node(state, viewer, &edge.dependent_id)
        || agent_can_see_node(state, viewer, &edge.prerequisite_id)
}

pub fn agent_can_see_search_hit(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    hit: &v1::SearchHit,
) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let Some(r) = hit.r#ref.as_ref() else {
        return false;
    };
    match r.kind.as_str() {
        "missions" => r.id == mission_id,
        "agents" => agent_can_see_agent(state, viewer, &r.id),
        "plan_nodes" => agent_can_see_node(state, viewer, &r.id),
        "findings" => state
            .get::<v1::Finding>(&r.id)
            .is_some_and(|f| agent_can_see_node(state, viewer, &f.lane_id)),
        "prs" => {
            viewer.has(BuiltInTool::PrManage)
                && state
                    .get::<v1::PullRequest>(&r.id)
                    .is_some_and(|pr| agent_can_see_pr(state, viewer, pr))
        }
        "stages" => state
            .get::<v1::Stage>(&r.id)
            .is_some_and(|st| agent_can_see_stage(state, viewer, st)),
        _ => false,
    }
}

pub fn contract_in_mission(viewer: &Viewer<'_>, contract: &v1::Contract) -> bool {
    match row_mission(viewer.actor) {
        Err(all) => all,
        Ok(mission_id) => contract.mission_id == mission_id,
    }
}

pub fn chunk_readable(state: &DaemonState, viewer: &Viewer<'_>, chunk: &v1::Chunk) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    let id = ref_id(&chunk.r#ref);
    let source_id = id.split('/').next().unwrap_or(id.as_str());
    state
        .get::<v1::Artifact>(source_id)
        .is_some_and(|artifact| agent_can_see_artifact(state, viewer, artifact))
}
