use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::checkout_policy::{self, NewAgent};
use super::{auto_pin, delivery, owner_words, person_work, title};
use crate::error::{Rejection, invalid, not_found};
use crate::harness::workspace::WorkspaceResolver;
use crate::ledger::{bump, enum_field, expect_revision, required, revision, target};
use crate::scheduler;
use crate::state::{MissionMeta, agents};
use crate::storage::{Accepted, Decision, Tx};

/// What was found out about a new mission before its transaction.
#[doc(hidden)]
#[derive(Default)]
pub struct AdmittedMission {
    pub workspaces: Option<Arc<WorkspaceResolver>>,
    /// Why the mission cannot be created, for example isolated in a folder without a repository.
    pub refusal: Option<Rejection>,
}

#[doc(hidden)]
pub fn create_mission_admitted(
    tx: &mut Tx,
    request: &v1::CreateMissionRequest,
    admitted: AdmittedMission,
) -> Decision {
    match admitted.refusal {
        Some(refusal) => Err(refusal),
        None => create_mission_with_workspaces(tx, request, admitted.workspaces.as_deref()),
    }
}

#[doc(hidden)]
pub fn create_mission(tx: &mut Tx, request: &v1::CreateMissionRequest) -> Decision {
    create_mission_with_workspaces(tx, request, None)
}

const INITIAL_OWNER_EPOCH: u64 = 1;
const WORKFLOW_STAGES_PREFIX: &str = "workflow:";
const MAX_WORKFLOW_STAGES: usize = 12;

fn workflow_stage_title(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = String::with_capacity(part.len());
                    word.push(first.to_ascii_uppercase());
                    word.push_str(chars.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_workflow_slugs(raw: &str) -> Result<Vec<String>, Rejection> {
    let mut slugs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in raw.split(',') {
        let slug = part.trim();
        if slug.is_empty()
            || slug.len() > 64
            || !slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(invalid());
        }
        let norm = slug.to_ascii_lowercase();
        if seen.insert(norm.clone()) {
            slugs.push(norm);
            if slugs.len() > MAX_WORKFLOW_STAGES {
                return Err(invalid());
            }
        }
    }
    if slugs.is_empty() {
        return Err(invalid());
    }
    Ok(slugs)
}

fn materialize_workflow_stages(
    tx: &mut Tx,
    root_id: &str,
    interaction_mode: v1::InteractionMode,
    requested_ref: Option<v1::Ref>,
) -> Result<v1::Ref, Rejection> {
    let Some(slug_list) = requested_ref
        .as_ref()
        .and_then(|r| r.id.strip_prefix(WORKFLOW_STAGES_PREFIX))
    else {
        return Ok(requested_ref
            .filter(|r| !r.id.is_empty())
            .unwrap_or_else(|| tx.make_ref("stages", "guided", 1)));
    };
    let slugs = parse_workflow_slugs(slug_list)?;
    let owner_ref = tx.make_ref("agents", root_id, 1);
    let root_stage_id = tx.next_id("stage");
    let root_stage_ref = tx.make_ref("stages", &root_stage_id, 1);
    let root_name = match interaction_mode {
        v1::InteractionMode::Plan => "Orchestration-first",
        v1::InteractionMode::Default => "Direct",
    };
    tx.put(v1::Stage {
        r#ref: Some(root_stage_ref.clone()),
        parent_stage: None,
        owner: Some(owner_ref.clone()),
        ordinal: 0,
        name: root_name.to_owned(),
        checks: None,
        satisfied: 0,
        required: 0,
    });
    for (idx, slug) in slugs.iter().enumerate() {
        let child_id = tx.next_id("stage");
        tx.put(v1::Stage {
            r#ref: Some(tx.make_ref("stages", &child_id, 1)),
            parent_stage: Some(root_stage_ref.clone()),
            owner: Some(owner_ref.clone()),
            ordinal: (idx + 1) as u64,
            name: workflow_stage_title(slug),
            checks: None,
            satisfied: 0,
            required: 0,
        });
    }
    Ok(root_stage_ref)
}

fn create_mission_with_workspaces(
    tx: &mut Tx,
    request: &v1::CreateMissionRequest,
    workspaces: Option<&WorkspaceResolver>,
) -> Decision {
    let target = target(&request.meta)?;
    let project_id = required(target.project_id.as_ref())?;
    let goal = request.goal.trim();
    let title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if goal.is_empty() && title.is_none() {
        return Err(invalid());
    }
    let runtime_mode: v1::RuntimeMode = enum_field("runtime_mode", request.runtime_mode)?;
    let interaction_mode: v1::InteractionMode =
        enum_field("interaction_mode", request.interaction_mode)?;
    let worktree_policy: v1::WorktreePolicy =
        enum_field("worktree_policy", request.worktree_policy)?;
    let project = tx
        .get::<v1::Project>(&project_id)
        .cloned()
        .ok_or_else(not_found)?;
    akort_proto::validate_target_folders(&request.target_folders).map_err(|_| invalid())?;
    let target_folders: Vec<String> = request
        .target_folders
        .iter()
        .map(|folder| akort_proto::normalize_folder_path(folder))
        .collect();
    if !target_folders.is_empty() {
        let allowed: std::collections::HashSet<String> =
            crate::projects::eligible_project_folders(tx.sql(), workspaces, &project)
                .into_iter()
                .collect();
        if target_folders
            .iter()
            .any(|folder| !allowed.contains(folder))
        {
            return Err(invalid());
        }
    }
    let initial_title = title::resolve_initial_title(
        request.title.as_deref(),
        goal,
        tx.now.timestamp_millis().max(0) as u64,
    )?;
    let mission_id = tx.next_id("mission");
    let root_id = tx.next_id("agent");
    let stages =
        materialize_workflow_stages(tx, &root_id, interaction_mode, request.stages_ref.clone())?;
    let env = tx.env.to_owned();
    let counts = v1::AgentCounts {
        waiting: 1,
        ..Default::default()
    };
    tx.internal().missions.insert(
        mission_id.clone(),
        MissionMeta {
            owner_epoch: INITIAL_OWNER_EPOCH,
            owner_environment_id: env,
            checkpoint: None,
            runtime_mode: Some(runtime_mode as i32),
            interaction_mode: Some(interaction_mode as i32),
            target_folders: target_folders.clone(),
            worktree_policy: Some(worktree_policy as i32),
            ..Default::default()
        },
    );
    let mission = v1::Mission {
        r#ref: Some(tx.make_ref("missions", &mission_id, 1)),
        project_id,
        root_id: root_id.clone(),
        title: initial_title.title,
        stage_ref: Some(stages.clone()),
        pause_phase: Some(v1::PausePhase::Live as i32),
        counts: Some(counts),
        request_count: 0,
        owner_epoch: INITIAL_OWNER_EPOCH,
        title_locked_by_user: initial_title.title_locked_by_user,
        last_title_regeneration_at_ms: initial_title.last_title_regeneration_at_ms,
        target_folders,
        ..Default::default()
    };
    let mut result = mission.r#ref.clone();
    // Insert the mission before its child agent and transcript so event_scope resolves project_id on them.
    tx.put(mission);
    let thread_id = format!("thread-{root_id}");
    let root = v1::Agent {
        r#ref: Some(tx.make_ref("agents", &root_id, 1)),
        parent_id: None,
        thread_id,
        title: "Coordinator".to_owned(),
        role_key: "coordinator".to_owned(),
        state: Some(AgentState::Waiting as i32),
        stage_ref: Some(stages),
        execution_environment_id: tx.env.to_owned(),
        ..Default::default()
    };
    let assigned = checkout_policy::assign(
        tx,
        &NewAgent {
            mission_id: &mission_id,
            parent_id: None,
            role_key: &root.role_key,
            lane_id: None,
            worktree_path: None,
        },
    )?;
    let (checkout, checkout_from) = assigned.stored();
    agents::create(
        tx,
        root,
        agents::NewAgentRun {
            mission_id: mission_id.clone(),
            turn_id: format!("turn-{root_id}-1"),
            settled: true,
            checkout,
            checkout_from,
            ..Default::default()
        },
    );
    assigned.request(tx);
    if !goal.is_empty() {
        delivery::dispatch_goal(tx, &root_id, request, goal)?;
        owner_words::record(tx, &mission_id, None, goal)?;
    } else if let Some(route) = &request.initial_route {
        scheduler::pin_initial_route(tx, &root_id, route)?;
    } else if !auto_pin::pin_best_route(tx, &root_id, None, None)? {
        tracing::warn!(agent_id = %root_id, "mission created without a route pin; its first Send looks again");
    }
    let stamped = person_work::stamp(tx, &mission_id)?;
    if let (Some(rev), Some(result)) = (stamped, &mut result) {
        result.revision = rev;
    }
    Ok(Accepted::completed(stamped.unwrap_or(1), result))
}

#[doc(hidden)]
pub fn archive_mission(tx: &mut Tx, request: &v1::ArchiveMissionRequest) -> Decision {
    let mission_id = required(target(&request.meta)?.mission_id.as_ref())?;
    let mut mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&request.meta, revision(&mission.r#ref))?;
    mission.archived = request.archived;
    let rev = bump(&mut mission.r#ref);
    let result = mission.r#ref.clone();
    tx.put(mission);
    Ok(Accepted::completed(rev, result))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod create_meta_tests {
    use chrono::Utc;

    use super::*;
    use crate::state::{AgentCheckout, AgentMeta, CheckoutOrigin, CheckoutState, DaemonState};
    use crate::storage::run_detached;

    #[test]
    fn each_caller_stores_the_same_meta_as_before() {
        run_detached(&mut DaemonState::default(), "env", Utc::now(), |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", "p1", 1)),
                name: "Project".into(),
                ..Default::default()
            });
            let req = v1::CreateMissionRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(v1::Target {
                        environment_id: "env".into(),
                        project_id: Some("p1".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                title: Some("Title".into()),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
                ..Default::default()
            };
            let mission_id = create_mission(tx, &req)?.result.expect("mission ref").id;
            let root_id = tx
                .get::<v1::Mission>(&mission_id)
                .expect("mission")
                .root_id
                .clone();
            let expected = AgentMeta {
                mission_id,
                turn_id: format!("turn-{root_id}-1"),
                turn_settled: true,
                checkout: Some(AgentCheckout {
                    state: CheckoutState::Provisioning,
                    origin: CheckoutOrigin::ProjectHead,
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert_eq!(tx.internal_ref().agents.get(&root_id), Some(&expected));
            Ok(())
        })
        .expect("ledger")
        .expect("accepted");
    }
}
