//! Closing an owner request, and what its agent may start once nothing blocks it any more.

use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::{bump, delivery, mission_of_agent, refresh_mission, set_agent_state, waves};
use crate::clock::ts;
use crate::error::Rejection;
use crate::scheduler::{self, ParkedRoute};
use crate::state::agent_state;
use crate::storage::Tx;

/// What the agent's next turn is told about the request that closed; `key` makes it idempotent.
pub struct Notice {
    pub key: String,
    pub text: String,
}

/// Records `answer` on an open request and, when it was its agent's last blocker, starts what that blocker held back.
/// No other code writes a resolution, so no way of closing a blocker strands an approved route.
pub fn close_request(
    tx: &mut Tx,
    mut request: v1::OwnerRequest,
    answer: v1::RequestAnswer,
    notice: Notice,
) -> Result<Option<v1::Ref>, Rejection> {
    request.resolution = Some(v1::RequestResolution {
        actor_id: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        resolved_at: Some(ts(tx.now)),
        answer: Some(answer),
    });
    bump(&mut request.r#ref);
    let closed = request.r#ref.clone();
    let source = request.source_id.clone();
    tx.put(request.clone());
    if !has_open_blocker(tx, &source) {
        release(tx, &source, &request, notice)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &source) {
        refresh_mission(tx, &mission_id);
    }
    Ok(closed)
}

fn has_open_blocker(tx: &Tx, agent_id: &str) -> bool {
    tx.rows::<v1::OwnerRequest>()
        .values()
        .any(|open| open.source_id == agent_id && open.blocking && open.resolution.is_none())
}

/// Continues an agent whose last blocker, `closed`, is gone: its parked route first, else its queue and inbox.
fn release(
    tx: &mut Tx,
    agent_id: &str,
    closed: &v1::OwnerRequest,
    notice: Notice,
) -> Result<(), Rejection> {
    use v1::owner_request::Body;
    let model_card = matches!(closed.body, Some(Body::ModelApproval(_)));
    match scheduler::reconcile_parked_route(tx, agent_id)? {
        ParkedRoute::Held => return Ok(()),
        // The decided route is the news; an answer to anything else still has to reach the agent.
        ParkedRoute::Settled if model_card => return Ok(()),
        ParkedRoute::Settled => {
            return waves::enqueue_system_wake(tx, agent_id, &notice.key, notice.text, None);
        }
        ParkedRoute::Absent => {}
    }
    let blocked = match tx.get::<v1::Agent>(agent_id).and_then(agent_state) {
        Some(AgentState::NeedsYou) => true,
        // `ask_parent` parks the asker in Waiting until its parent answers.
        Some(AgentState::Waiting) => model_card || matches!(closed.body, Some(Body::Escalation(_))),
        _ => false,
    };
    if !blocked {
        return Ok(());
    }
    set_agent_state(tx, agent_id, AgentState::Running)?;
    // The inbox holds the continuation through a pause; resume schedules it.
    waves::enqueue_system_wake(tx, agent_id, &notice.key, notice.text, None)?;
    // Queued work suppresses the wake and an idle agent has no turn end to promote it, so it starts here.
    delivery::promote_next_queued_send(tx, agent_id, true)?;
    tx.wake_outbox();
    Ok(())
}
