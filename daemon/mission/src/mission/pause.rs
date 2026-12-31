use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::owner_recovery::drop_owner_recovery;
use super::{person_work, waves};
use crate::error::{issue, not_found};
use crate::ledger::{bump, expect_revision, pause_phase, required, revision, target};
use crate::state::agent_state;
use crate::storage::{Accepted, Decision, Tx};

fn has_unreachable_participant(tx: &Tx, mission_id: &str) -> bool {
    // A remote dispatch or reserved promotion is never proven quiesced by a timer (S8): pause stays pending.
    if akort_daemon_kernel::mesh::interlock::ownership_settled(tx, mission_id, None).is_err() {
        return true;
    }
    tx.internal_ref().agents.iter().any(|(id, meta)| {
        meta.mission_id == mission_id
            && tx.get::<v1::Agent>(id).is_some_and(|agent| {
                !matches!(
                    agent_state(agent),
                    Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
                ) && tx
                    .get::<v1::Environment>(&agent.execution_environment_id)
                    .is_some_and(|env| env.stale_since.is_some())
            })
    })
}

#[doc(hidden)]
pub fn reconcile_pause_pending(tx: &mut Tx) -> Vec<v1::Mission> {
    let pending_ids: Vec<String> = tx
        .rows::<v1::Mission>()
        .iter()
        .filter(|(id, mission)| {
            pause_phase(mission) == v1::PausePhase::PausePending
                && !has_unreachable_participant(tx, id)
        })
        .map(|(id, _)| id.clone())
        .collect();
    let mut paused = Vec::with_capacity(pending_ids.len());
    for mission_id in pending_ids {
        let Some(mut mission) = tx.get::<v1::Mission>(&mission_id).cloned() else {
            continue;
        };
        mission.pause_phase = Some(v1::PausePhase::Paused as i32);
        let rev = bump(&mut mission.r#ref);
        if let Some(owner) = tx.internal().missions.get_mut(&mission_id) {
            let owner_epoch = owner.owner_epoch;
            owner.checkpoint = Some(crate::state::MissionCheckpoint {
                checkpoint_id: format!("ckpt-{mission_id}-{rev}"),
                mission_revision: rev,
                owner_epoch,
            });
        }
        tx.put(mission.clone());
        paused.push(mission);
    }
    paused
}

fn set_pause(tx: &mut Tx, meta_field: &Option<v1::CommandMeta>, pause: bool) -> Decision {
    let mission_id = required(target(meta_field)?.mission_id.as_ref())?;
    let mut mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(meta_field, revision(&mission.r#ref))?;
    let next = match (pause, pause_phase(&mission)) {
        (true, v1::PausePhase::Live | v1::PausePhase::Resuming) => {
            if has_unreachable_participant(tx, &mission_id) {
                v1::PausePhase::PausePending
            } else {
                v1::PausePhase::Paused
            }
        }
        (false, v1::PausePhase::Paused | v1::PausePhase::PausePending) => v1::PausePhase::Live,
        _ => return Err(issue(IssueCode::GateBlocked)),
    };
    mission.pause_phase = Some(next as i32);
    let mut rev = bump(&mut mission.r#ref);
    let mut result = mission.r#ref.clone();
    tx.put(mission);
    if let Some(owner) = tx.internal().missions.get_mut(&mission_id) {
        let owner_epoch = owner.owner_epoch;
        owner.checkpoint =
            (next == v1::PausePhase::Paused).then(|| crate::state::MissionCheckpoint {
                checkpoint_id: format!("ckpt-{mission_id}-{rev}"),
                mission_revision: rev,
                owner_epoch,
            });
    }
    let members: Vec<String> = tx
        .internal_ref()
        .agents
        .iter()
        .filter(|(_, meta)| meta.mission_id == mission_id)
        .map(|(id, _)| id.clone())
        .collect();
    for agent_id in members {
        match pause {
            true => drop_owner_recovery(tx, &agent_id),
            false => waves::on_parent_resumed(tx, &agent_id)?,
        }
    }
    if !pause && let Some(stamped) = person_work::stamp(tx, &mission_id)? {
        rev = stamped;
        if let Some(result) = &mut result {
            result.revision = stamped;
        }
    }
    if next == v1::PausePhase::PausePending {
        Ok(Accepted::intent(rev, result))
    } else {
        Ok(Accepted::completed(rev, result))
    }
}

#[doc(hidden)]
pub fn pause_tree(tx: &mut Tx, request: &v1::PauseTreeRequest) -> Decision {
    set_pause(tx, &request.meta, true)
}

#[doc(hidden)]
pub fn resume_tree(tx: &mut Tx, request: &v1::ResumeTreeRequest) -> Decision {
    set_pause(tx, &request.meta, false)
}
