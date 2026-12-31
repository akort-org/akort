use akort_proto::v1;
use serde_json::{Map, Value};

use super::action_table::actor_agent_id;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::parse::{parse_finding_state, parse_triage_disposition};
use crate::mcp::tools::{
    build_meta, default_target, opt_ref, opt_str, reject_unknown_keys, req_str, req_u64,
};

pub(super) async fn dispatch_finding_triage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "finding_id",
            "expected_revision",
            "disposition",
            "node_id",
            "assignee",
            "reason",
            "revisit_when",
            "prerequisite",
            "client_request_id",
        ],
    )?;
    let finding_id = req_str(args, "finding_id")?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let disposition = parse_triage_disposition(req_str(args, "disposition")?)?;
    let node_id = opt_str(args, "node_id")?;
    let assignee = match opt_str(args, "assignee")? {
        Some(v) => Some(v.to_owned()),
        None if disposition == v1::TriageDisposition::FixNow => {
            actor_agent_id(actor).map(str::to_owned)
        }
        None => None,
    };
    let reason = opt_str(args, "reason")?.map(str::to_owned);
    let revisit_when = opt_str(args, "revisit_when")?.map(str::to_owned);
    let prerequisite = opt_ref(args, "prerequisite")?;
    let target = default_target(daemon, actor, None, node_id, None, None, Some(finding_id));
    let receipt = daemon
        .submit(
            actor,
            v1::TriageFindingRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                disposition: Some(disposition as i32),
                reason,
                revisit_when,
                assignee,
                prerequisite,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_finding_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "finding_id",
            "expected_revision",
            "state",
            "node_id",
            "evidence_ref",
            "client_request_id",
        ],
    )?;
    let finding_id = req_str(args, "finding_id")?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let state = parse_finding_state(req_str(args, "state")?)?;
    let node_id = opt_str(args, "node_id")?;
    let evidence_ref = opt_ref(args, "evidence_ref")?;
    let target = default_target(daemon, actor, None, node_id, None, None, Some(finding_id));
    let receipt = daemon
        .submit(
            actor,
            v1::UpdateFindingRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                state: Some(state as i32),
                evidence_ref,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}
