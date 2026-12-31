use akort_daemon_authz::authz::{self, ReadScope};
use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde_json::{Map, Value, json};

use super::action_table::actor_agent_id;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::{
    build_meta, default_target, opt_ref, opt_str, opt_u32, opt_u64, reject_unknown_keys, req_str,
};
use crate::state::ref_id;

pub(super) async fn dispatch_lease_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "resource_key",
            "holder_id",
            "slots",
            "phase",
            "plan_node_id",
            "lease_id",
            "fence",
            "waiter_id",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    match action {
        "list" => {
            let resource_key = opt_str(args, "resource_key")?.map(str::to_owned);
            let res_filter = resource_key.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Leases { resource_key },
                    move |state, viewer| {
                        let leases: Vec<Value> = state
                            .tables
                            .leases
                            .values()
                            .filter(|l| {
                                res_filter.as_deref().is_none_or(|k| l.resource_key == k)
                                    && authz::agent_can_see_lease_holder(
                                        state,
                                        viewer,
                                        &l.holder_id,
                                    )
                            })
                            .map(|l| {
                                json!({
                                    "lease_id": ref_id(&l.r#ref),
                                    "resource_key": l.resource_key,
                                    "holder_id": l.holder_id,
                                    "slots": l.slots,
                                    "fence": l.fence,
                                    "revoking": l.state == Some(v1::LeaseState::Revoking as i32),
                                })
                            })
                            .collect();
                        let waiters: Vec<Value> = state
                            .tables
                            .waiters
                            .values()
                            .filter(|w| {
                                res_filter.as_deref().is_none_or(|k| w.resource_key == k)
                                    && authz::agent_can_see_lease_holder(
                                        state,
                                        viewer,
                                        &w.holder_id,
                                    )
                            })
                            .map(|w| {
                                json!({
                                    "waiter_id": ref_id(&w.r#ref),
                                    "resource_key": w.resource_key,
                                    "holder_id": w.holder_id,
                                    "slots": w.slots,
                                    "position": w.position,
                                })
                            })
                            .collect();
                        json!({ "leases": leases, "waiters": waiters })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "acquire" => {
            let resource_key = req_str(args, "resource_key")?.to_owned();
            let holder_id = opt_str(args, "holder_id")?
                .or(actor_agent_id(actor))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("holder_id is required".into()))?
                .to_owned();
            let slots = opt_u32(args, "slots")?.unwrap_or(1);
            let phase = match opt_str(args, "phase")? {
                None => None,
                Some("build") => Some(v1::LeasePhase::Build as i32),
                Some("verify") => Some(v1::LeasePhase::Verify as i32),
                Some("gate") => Some(v1::LeasePhase::Gate as i32),
                Some(other) => {
                    return Err(McpError::InvalidArgument(format!(
                        "phase must be build, verify or gate, not {other}"
                    )));
                }
            };
            let plan_node_id = opt_str(args, "plan_node_id")?
                .unwrap_or_default()
                .to_owned();
            let target = default_target(daemon, actor, None, None, None, None, Some(&holder_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::AcquireLeaseRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        resource_key,
                        holder_id,
                        slots,
                        phase,
                        plan_node_id,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "release" => {
            let lease_id = req_str(args, "lease_id")?.to_owned();
            let fence = opt_u64(args, "fence")?.unwrap_or(0);
            let target = default_target(daemon, actor, None, None, None, None, Some(&lease_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ReleaseLeaseRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        lease_id,
                        fence,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "cancel_wait" => {
            let waiter_id = req_str(args, "waiter_id")?.to_owned();
            let target = default_target(daemon, actor, None, None, None, None, Some(&waiter_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::CancelWaitRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        waiter_id,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown lease_manage action {other:?}"
        ))),
    }
}

pub(super) async fn dispatch_lane_verify(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "node_id",
            "baseline_ref",
            "head_sha",
            "client_request_id",
        ],
    )?;
    let node_id = req_str(args, "node_id")?;
    let action = opt_str(args, "action")?.unwrap_or("verify");
    match action {
        "get_attestation" => {
            let nid = node_id.to_owned();
            let payload = daemon
                .read_authorized(
                    actor,
                    ReadScope::Plan {
                        mission_id: None,
                        node_id: Some(nid.clone()),
                    },
                    move |state| {
                        let node = state.get::<v1::PlanNode>(&nid);
                        let att = state
                            .internal
                            .nodes
                            .get(&nid)
                            .and_then(|meta| meta.attestation.as_ref());
                        json!({
                            "node_id": nid,
                            "evidence_revision": node.map(|n| n.evidence_revision).unwrap_or(0),
                            "attestation": att,
                        })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "verify" => {
            let explicit_baseline = opt_ref(args, "baseline_ref")?;
            let explicit_head = opt_str(args, "head_sha")?.map(str::to_owned);
            let (default_baseline_sha, default_head_sha, unselectable) =
                if explicit_baseline.is_none() || explicit_head.is_none() {
                    daemon.read(|state| {
                        let valid_sha = |s: &str| akort_proto::validate_git_sha("sha", s).is_ok();
                        let adopted = plan_engine::current_adoption(state, node_id)
                            .and_then(|record| record.adopted_at_sha.as_deref())
                            .filter(|s| valid_sha(s));
                        let att_head = state
                            .internal
                            .nodes
                            .get(node_id)
                            .and_then(|meta| meta.attestation.as_ref())
                            .map(|att| att.head_sha.as_str())
                            .filter(|s| valid_sha(s));
                        let reviewed = state
                            .get::<v1::PlanNode>(node_id)
                            .and_then(|node| node.reviewed_sha.as_deref())
                            .filter(|s| valid_sha(s));
                        // `plan_verify_lane` refuses a corrupt PR order itself.
                        let bound = plan_engine::review_gates::bound_pr(state, node_id);
                        let pr_head = bound
                            .unwrap_or_default()
                            .map(|pr| pr.head_sha.as_str())
                            .filter(|s| valid_sha(s));
                        // `plan_verify_lane` picks the baseline of a lane with speculative obligations.
                        let obliged =
                            plan_engine::pipelining::gate::has_obligations(state, node_id);
                        let (base, unselectable) = if obliged {
                            let picked = super::pipelining::verify_baseline(state, node_id);
                            (None, picked.is_none())
                        } else {
                            let base = adopted.or(att_head).or(reviewed).or(pr_head);
                            (base.map(str::to_owned), base.is_none())
                        };
                        let head = pr_head
                            .or(att_head)
                            .or(reviewed)
                            .or(adopted)
                            .map(str::to_owned);
                        (base, head, unselectable)
                    })
                } else {
                    (None, None, false)
                };
            let baseline_missing = explicit_baseline.is_none() && unselectable;
            let baseline_ref = explicit_baseline.or_else(|| {
                default_baseline_sha.map(|id| v1::Ref {
                    kind: "refs".into(),
                    id,
                    revision: 0,
                    ..Default::default()
                })
            });
            let head_missing = explicit_head.is_none() && default_head_sha.is_none();
            let head_sha = explicit_head.or(default_head_sha).unwrap_or_default();
            let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
            let receipt = daemon
                .submit(
                    actor,
                    v1::PlanVerifyLaneRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        baseline_ref,
                        head_sha,
                    },
                )
                .await?;
            // Checked after the submit, which authorizes the caller before anything about the lane is told.
            let invalid = receipt
                .issue
                .as_ref()
                .is_some_and(|issue| issue.code == Some(v1::IssueCode::InvalidArgument as i32));
            if invalid && (baseline_missing || head_missing) {
                return Err(unselected_commits(node_id, baseline_missing, head_missing));
            }
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown lane_verify action {other:?}"
        ))),
    }
}

/// Why an accepted `run_ready` left nodes alone, by blocker kind: the cause, and what each node is told.
fn not_launched_reason(kind: &str) -> Option<(&'static str, &'static str)> {
    match kind {
        plan_engine::DESIGN_VERIFICATION_BUDGET => Some((
            "design verification budget reached",
            "design verification budget reached; run these nodes again",
        )),
        plan_engine::RUN_READY_OWNER_UNAVAILABLE => Some((
            "the owners of some nodes cannot take work now",
            "the owner of this node cannot take the work now; the node stays ready, so run it again once the owner is resumed",
        )),
        _ => None,
    }
}

/// Lists the nodes an accepted `run_ready` left alone, with the reason.
pub(super) fn attach_not_launched(receipt: &v1::Receipt, payload: &mut Value) {
    let Some(issue) = receipt.issue.as_ref() else {
        return;
    };
    let Some(blockers) = issue.blockers.as_ref() else {
        return;
    };
    let Some((cause, reason)) = not_launched_reason(&blockers.kind) else {
        return;
    };
    let node_ids = match plan_engine::decode_node_ids(&blockers.id) {
        Ok(node_ids) => node_ids,
        Err(error) => {
            tracing::warn!(
                code = "not_launched_unreadable",
                kind = %blockers.kind,
                nodes = %blockers.id,
                %error,
                "the nodes that run_ready left alone cannot be read"
            );
            payload["not_launched_error"] = json!(format!(
                "{cause}, but the node list {:?} is unreadable: {error}",
                blockers.id
            ));
            return;
        }
    };
    let not_launched: Vec<Value> = node_ids
        .into_iter()
        .map(|node_id| {
            json!({
                "node_id": node_id,
                "reason": reason,
            })
        })
        .collect();
    payload["not_launched"] = json!(not_launched);
}

/// Names what `lane_verify` could not pick a default for.
fn unselected_commits(node_id: &str, baseline: bool, head: bool) -> McpError {
    let mut pass = Vec::new();
    if baseline {
        pass.push(
            "baseline_ref={\"kind\":\"refs\",\"id\":\"<full sha of the commit the lane's own changes start from>\"}",
        );
    }
    if head {
        pass.push("head_sha=<full sha of the lane's branch tip>");
    }
    McpError::InvalidArgument(format!(
        "no commit can be selected for the omitted arguments of lane {node_id}: pass {}",
        pass.join(" and ")
    ))
}
