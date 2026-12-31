//! Plan, file-grant, contract and scope commands.

use std::collections::BTreeSet;

use akort_proto::v1;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::resolve::{
    authorize_agent_artifact_ref, read_sealed_for_authz, require_live_node_in_mission,
};
use crate::authz::roles::{BuiltInTool, CanonicalRole};
use crate::authz::scope::{
    agent_may_attach, canonical_agent_mission, is_same_or_descendant, node_in_subtree, non_empty,
};
use crate::selection::{MAX_COMPACT_SELECTION, decode_run_selection_bytes};
use crate::staging::STAGED_BATCH_KIND;

pub(super) fn authorize(
    call: &AgentCall<'_>,
    has: &dyn Fn(BuiltInTool) -> bool,
) -> Result<(), Status> {
    let AgentCall {
        sql,
        state,
        role,
        agent_id,
        mission_id,
        actor_principal,
        action,
        target,
        ..
    } = *call;
    match action {
        CommandAction::PlanEdit { patch_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "plan_edit requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead plan_edit restricted to own subtree",
                ));
            }
            if let Some(patch) = patch_ref
                && patch.kind == "owner"
                && !patch.id.is_empty()
            {
                if canonical_agent_mission(state, &patch.id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "plan_edit owner patch outside caller mission",
                    ));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, &patch.id)
                {
                    return Err(Status::permission_denied(
                        "lead plan_edit owner patch restricted to own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::RunReady { selection_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            if non_empty(target.mission_id.as_ref()) != Some(mission_id)
                || state.get::<v1::Mission>(mission_id).is_none()
            {
                return Err(Status::permission_denied(
                    "run_ready requires caller mission target",
                ));
            }
            match selection_ref {
                None => {
                    if role != CanonicalRole::Root {
                        return Err(Status::permission_denied(
                            "non-root run_ready requires an explicit selection_ref within own subtree",
                        ));
                    }
                    Ok(())
                }
                Some(sel) => {
                    let selected_ids: BTreeSet<String> = if sel.kind == STAGED_BATCH_KIND {
                        let sql = sql.ok_or_else(|| {
                            Status::permission_denied(
                                "staged run_ready authorization requires ledger transaction",
                            )
                        })?;
                        let bytes = read_sealed_for_authz(
                            sql,
                            state,
                            actor_principal,
                            sel,
                            v1::StagePurpose::RunSelection,
                            target,
                        )?;
                        let rows = decode_run_selection_bytes(&bytes).map_err(|_| {
                            Status::permission_denied("invalid staged run_ready selection")
                        })?;
                        rows.into_iter().map(|row| row.node_id).collect()
                    } else if !sel.id.is_empty() {
                        if !sel.environment_id.is_empty()
                            && sel.environment_id != target.environment_id
                        {
                            return Err(Status::permission_denied(
                                "run_ready selection_ref environment mismatch",
                            ));
                        }
                        BTreeSet::from([sel.id.clone()])
                    } else {
                        return Err(Status::permission_denied("empty run_ready selection_ref"));
                    };
                    if selected_ids.is_empty() {
                        return Err(Status::permission_denied("empty run_ready selection"));
                    }
                    for nid in &selected_ids {
                        require_live_node_in_mission(state, mission_id, nid)?;
                        if role != CanonicalRole::Root && !node_in_subtree(state, agent_id, nid) {
                            return Err(Status::permission_denied(
                                "lead run_ready restricted to own subtree",
                            ));
                        }
                    }
                    Ok(())
                }
            }
        }
        CommandAction::ReviewDelta => {
            if role != CanonicalRole::Root || !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied(
                    "review_delta requires root or owner",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "review_delta requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)
        }
        CommandAction::AttachDesign => {
            if !has(BuiltInTool::AttachDesign) {
                return Err(Status::permission_denied(
                    "attach_design capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "attach_design requires target node_id",
                ));
            };
            // One message for every refusal, so it never tells whether another mission has the step.
            if !state
                .get::<v1::PlanNode>(nid)
                .is_some_and(|node| agent_may_attach(state, agent_id, mission_id, node))
            {
                return Err(Status::permission_denied(
                    "attach_design is limited to live steps the caller owns or coordinates",
                ));
            }
            Ok(())
        }
        CommandAction::PlanCompact {
            selection,
            selection_ref,
        } => {
            if !has(BuiltInTool::PlanCompact) {
                return Err(Status::permission_denied(
                    "plan_compact requires root or owner",
                ));
            }
            let preconditions = match (selection.is_empty(), selection_ref.as_ref()) {
                (false, None) if selection.len() <= MAX_COMPACT_SELECTION => selection.clone(),
                (true, Some(sel_ref)) => {
                    let sql = sql.ok_or_else(|| {
                        Status::permission_denied(
                            "staged plan_compact authorization requires ledger transaction",
                        )
                    })?;
                    let bytes = read_sealed_for_authz(
                        sql,
                        state,
                        actor_principal,
                        sel_ref,
                        v1::StagePurpose::PlanCompactSelection,
                        target,
                    )?;
                    let mut slice = bytes.as_slice();
                    let mut rows = Vec::new();
                    while !slice.is_empty() {
                        rows.push(
                            v1::NodeRevisionPrecondition::decode_length_delimited(&mut slice)
                                .map_err(|_| {
                                    Status::permission_denied("invalid staged compact selection")
                                })?,
                        );
                    }
                    rows
                }
                _ => {
                    return Err(Status::permission_denied(
                        "plan_compact requires inline selection or staged selection_ref",
                    ));
                }
            };
            if preconditions.is_empty() {
                return Err(Status::permission_denied("empty plan_compact selection"));
            }
            for item in &preconditions {
                if item.node_id.is_empty() {
                    return Err(Status::permission_denied(
                        "plan_compact selection contains empty node_id",
                    ));
                }
                if state.get::<v1::PlanNode>(&item.node_id).is_some() {
                    require_live_node_in_mission(state, mission_id, &item.node_id)?;
                    if role != CanonicalRole::Root
                        && !node_in_subtree(state, agent_id, &item.node_id)
                    {
                        return Err(Status::permission_denied(
                            "plan_compact restricted to own subtree",
                        ));
                    }
                } else {
                    // Own-mission archived nodes remain authorized so idempotent retries can replay.
                    let archived_in_mission = sql
                        .and_then(|conn| {
                            conn.query_row(
                                "SELECT 1 FROM archived_plan_nodes WHERE mission_id = ?1 AND node_id = ?2 LIMIT 1",
                                params![mission_id, item.node_id],
                                |_| Ok(()),
                            )
                            .optional()
                            .ok()
                        })
                        .flatten()
                        .is_some();
                    if role != CanonicalRole::Root || !archived_in_mission {
                        return Err(Status::permission_denied(
                            "plan_compact selection contains node outside caller mission",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::GrantFiles => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "file_grant requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead file_grant restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::ReleaseFiles { grant_id } => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(gid) = non_empty(grant_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "release_files requires grant_ref",
                ));
            };
            for lock in state.tables.file_locks.values() {
                if lock.grant_ref.as_ref().is_some_and(|g| g.id == gid) {
                    if non_empty(target.node_id.as_ref())
                        .is_some_and(|nid| nid != lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "release_files target node_id mismatch",
                        ));
                    }
                    require_live_node_in_mission(state, mission_id, &lock.holder_lane_id)?;
                    if role.is_subtree_coordinator()
                        && !node_in_subtree(state, agent_id, &lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "lead release_files restricted to own subtree",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::PublishContract { signature_ref } => {
            if !has(BuiltInTool::ContractPublish) {
                return Err(Status::permission_denied(
                    "contract_publish capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "contract_publish requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !node_in_subtree(state, agent_id, nid) {
                        return Err(Status::permission_denied(
                            "lead contract_publish restricted to own subtree",
                        ));
                    }
                }
                CanonicalRole::HighReasoningImplementer => {
                    let Some(node) = state.get::<v1::PlanNode>(nid) else {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer requires an existing assigned seam node",
                        ));
                    };
                    if node.owner != agent_id || node.kind != Some(v1::PlanNodeKind::Seam as i32) {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer may only publish contracts on its own assigned seam node",
                        ));
                    }
                }
                _ => {
                    return Err(Status::permission_denied(
                        "contract_publish capability required",
                    ));
                }
            }
            if let Some(signature) = signature_ref.as_ref() {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    signature,
                )?;
            }
            Ok(())
        }
        CommandAction::UpdateScope { .. } if !has(BuiltInTool::PlanEdit) => {
            Err(Status::permission_denied("plan_edit capability required"))
        }
        CommandAction::UpdateScope { criteria } => match role {
            CanonicalRole::Root => Ok(()),
            CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                crate::waiver::deny_waiver(
                    sql,
                    target,
                    criteria,
                    "only owner or root may waive scope criteria",
                )?;
                let Some(lead) = non_empty(target.entity_id.as_ref()) else {
                    return Err(Status::permission_denied(
                        "update_scope requires target agent",
                    ));
                };
                if canonical_agent_mission(state, lead) != Some(mission_id)
                    || !is_same_or_descendant(state, agent_id, lead)
                {
                    return Err(Status::permission_denied(
                        "lead update_scope restricted to own subtree",
                    ));
                }
                Ok(())
            }
            _ => Err(Status::permission_denied(
                "scope_manage is read-only for this role",
            )),
        },
        _ => Err(misrouted()),
    }
}
