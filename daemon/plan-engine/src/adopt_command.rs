use akort_proto::v1;

use crate::daemon::Actor;
use crate::design::gate::command_node_and_mission;
use crate::error::{Rejection, revision_conflict};
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub struct AdmittedAdopt {
    #[doc(hidden)]
    pub actor: Actor,
    #[doc(hidden)]
    pub evidence: Option<Result<crate::plan_engine::AdoptEvidence, Rejection>>,
}

#[doc(hidden)]
pub fn adopt_agent_command(
    tx: &mut Tx,
    request: &v1::AdoptAgentRequest,
    admitted: AdmittedAdopt,
) -> Decision {
    let (node_id, meta) = command_node_and_mission(tx, &request.meta)?;
    let adopt_req = crate::plan_engine::AdoptRequest {
        agent_id: &request.agent_id,
        node_id: &node_id,
        mission_id: &meta.mission_id,
    };
    if let Some(adoption) = crate::plan_engine::replay_adoption(tx, &admitted.actor, &adopt_req)? {
        let rev = tx
            .get::<v1::PlanNode>(&adoption.node_id)
            .map_or(0, |n| n.revision);
        return Ok(Accepted::completed(
            rev,
            Some(tx.make_ref("plan_adoptions", &adoption.node_id, rev)),
        ));
    }
    let current_rev = tx.get::<v1::PlanNode>(&node_id).map_or(0, |n| n.revision);
    let evidence = admitted
        .evidence
        .ok_or_else(|| revision_conflict(current_rev))??;
    let adoption = crate::plan_engine::adopt_agent(tx, &admitted.actor, &adopt_req, &evidence)?;
    let rev = tx
        .get::<v1::PlanNode>(&adoption.node_id)
        .map_or(0, |n| n.revision);
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("plan_adoptions", &adoption.node_id, rev)),
    ))
}
