use akort_daemon_authz::authz::{self, ReadScope};
use akort_proto::v1;
use serde_json::{Map, Value, json};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::{check_status_label, merge_queue_label, receipt_to_json};
use crate::mcp::tools::{
    build_meta, default_target, opt_bool, opt_ref, opt_str, reject_unknown_keys, req_str,
};
use crate::state::ref_id;

pub(super) async fn dispatch_pr_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "pr_id",
            "thread_id",
            "head_sha",
            "message_ref",
            "resolved",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    match action {
        "list_prs" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let prs: Vec<Value> = state
                            .tables
                            .prs
                            .values()
                            .filter(|pr| {
                                filter.as_deref().is_none_or(|id| ref_id(&pr.r#ref) == id)
                                    && authz::agent_can_see_pr(state, viewer, pr)
                            })
                            .map(|pr| {
                                json!({
                                    "pr_id": ref_id(&pr.r#ref),
                                    "repo_id": pr.repo_id,
                                    "number": pr.number,
                                    "lane_id": pr.lane_id,
                                    "base": pr.base,
                                    "branch": pr.branch,
                                    "head_sha": pr.head_sha,
                                    "unresolved_count": pr.unresolved_count,
                                    "queue_state": merge_queue_label(pr.queue_state),
                                    "watched": pr.watched,
                                })
                            })
                            .collect();
                        json!({ "prs": prs })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list_checks" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let checks: Vec<Value> = state
                            .tables
                            .pr_checks
                            .values()
                            .filter(|c| {
                                filter.as_deref().is_none_or(|id| c.pr_id == id)
                                    && authz::agent_can_see_pr_id(state, viewer, &c.pr_id)
                            })
                            .map(|c| {
                                json!({
                                    "check_id": ref_id(&c.r#ref),
                                    "pr_id": c.pr_id,
                                    "name": c.name,
                                    "status": check_status_label(c.status),
                                    "head_sha": c.head_sha,
                                })
                            })
                            .collect();
                        json!({ "checks": checks })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list_threads" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let threads: Vec<Value> = state
                            .tables
                            .review_threads
                            .values()
                            .filter(|t| {
                                filter.as_deref().is_none_or(|id| t.pr_id == id)
                                    && authz::agent_can_see_pr_id(state, viewer, &t.pr_id)
                            })
                            .map(|t| {
                                json!({
                                    "thread_id": ref_id(&t.r#ref),
                                    "pr_id": t.pr_id,
                                    "resolved": t.resolved,
                                    "comment_count": t.comment_count,
                                })
                            })
                            .collect();
                        json!({ "threads": threads })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "reply" => {
            let thread_id = req_str(args, "thread_id")?.to_owned();
            let head_sha = req_str(args, "head_sha")?.to_owned();
            let message_ref = opt_ref(args, "message_ref")?
                .ok_or_else(|| McpError::InvalidArgument("message_ref is required".into()))?;
            let target = default_target(daemon, actor, None, None, None, None, Some(&thread_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ReplyRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        thread_id,
                        head_sha,
                        message_ref: Some(message_ref),
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "resolve_thread" => {
            let thread_id = req_str(args, "thread_id")?.to_owned();
            let resolved = opt_bool(args, "resolved")?.unwrap_or(true);
            let target = default_target(daemon, actor, None, None, None, None, Some(&thread_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ResolveThreadRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        thread_id,
                        resolved,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown pr_manage action {other:?}"
        ))),
    }
}
