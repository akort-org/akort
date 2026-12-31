//! Why an agent may not be restarted while it waits for an answer.

use akort_proto::v1::IssueCode;

use crate::error::{Rejection, issue};
use crate::mission::start_gate::open_question;
use crate::storage::Tx;

/// Refuses a restart while a question of the agent is open; its answer would reach a turn that never asked.
pub(crate) fn refuse_open_request(tx: &Tx, agent_id: &str) -> Result<(), Rejection> {
    let Some(request_id) = open_question(tx, agent_id) else {
        return Ok(());
    };
    Err(issue(IssueCode::GateBlocked).with_reason(&format!(
        "The agent waits for an answer to request {request_id}. It can restart after that."
    )))
}
