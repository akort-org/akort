use akort_proto::v1;
use serde_json::{Map, Value};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::{
    build_meta, default_target, opt_ref, opt_str, opt_u64, reject_unknown_keys, req_str,
};

pub(super) async fn dispatch_lane_complete(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    match opt_str(args, "action")? {
        Some("mark_code_ready") => {
            return super::pipelining::mark_code_ready(daemon, actor, args, request_id).await;
        }
        Some("reconcile_upstream") => {
            return super::pipelining::reconcile_upstream(daemon, actor, args, request_id).await;
        }
        _ => {}
    }
    reject_unknown_keys(
        args,
        &[
            "action",
            "node_id",
            "expected_revision",
            "head_sha",
            "attestation_ref",
            "stage_receipt",
            "red_before_green",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let node_id = opt_str(args, "node_id")?;
    let expected_revision = match opt_u64(args, "expected_revision")? {
        Some(rev) => rev,
        None if action == "mark_done" => match node_id {
            Some(nid) => daemon
                .read(|state| state.get::<v1::PlanNode>(nid).map(|n| n.revision))
                .unwrap_or(0),
            None => 0,
        },
        None => 0,
    };
    let target = default_target(daemon, actor, None, node_id, None, None, None);
    let meta = build_meta(request_id, actor, target, expected_revision);
    let evidence = match args.get("red_before_green").filter(|raw| !raw.is_null()) {
        Some(_) if action != "mark_done" => {
            return Err(McpError::InvalidArgument(
                "red_before_green is accepted only by mark_done".into(),
            ));
        }
        Some(raw) => {
            node_id.ok_or_else(|| McpError::InvalidArgument("node_id is required".into()))?;
            Some(super::witness::parse_red_before_green(raw)?)
        }
        None => None,
    };
    let receipt = match action {
        "mark_done" => {
            daemon
                .submit(
                    actor,
                    v1::MarkDoneRequest {
                        meta,
                        attestation: evidence.map(super::witness::attestation_for),
                    },
                )
                .await?
        }
        "land_lane" => {
            let head_sha = req_str(args, "head_sha")?.to_owned();
            let attestation_ref = opt_ref(args, "attestation_ref")?;
            daemon
                .submit(
                    actor,
                    v1::LandLaneRequest {
                        meta,
                        head_sha,
                        attestation_ref,
                    },
                )
                .await?
        }
        "retry_landing" => {
            let stage_receipt = opt_ref(args, "stage_receipt")?
                .ok_or_else(|| McpError::InvalidArgument("stage_receipt is required".into()))?;
            daemon
                .submit(
                    actor,
                    v1::RetryLandingRequest {
                        meta,
                        stage_receipt: Some(stage_receipt),
                    },
                )
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown lane_complete action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}
