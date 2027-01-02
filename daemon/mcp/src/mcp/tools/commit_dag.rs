//! MCP dispatch handler for `akort.plan_manage(action="commit_dag")`.

use serde::de::DeserializeOwned;

use akort_daemon_plan_engine::plan_engine::commit_dag::{
    CommitDagCommitted, CommitDagContractInput, CommitDagEdgeInput, CommitDagInput,
    CommitDagNodeInput, CommitDagOutcome, CommitDagRejected, MAX_COMMIT_DAG_RESPONSE_BYTES,
};
use akort_daemon_plan_engine::plan_engine::shape::MAX_VALIDATE_PATH_BYTES;

use super::*;
use crate::state::CommitDagMetrics;

const ALLOWED_KEYS: &[&str] = &[
    "action",
    "mission_id",
    "repo_id",
    "expected_revision",
    "client_request_id",
    "nodes",
    "edges",
    "contracts",
    "dry_run",
    "quote",
];

fn parse_array<T: DeserializeOwned>(
    args: &Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Vec<T>, McpError> {
    let raw = match args.get(key) {
        None | Some(Value::Null) if !required => return Ok(Vec::new()),
        None | Some(Value::Null) => {
            return Err(McpError::InvalidArgument(format!("{key} is required")));
        }
        Some(value) => value,
    };
    if !raw.is_array() {
        return Err(McpError::InvalidArgument(format!("{key} must be an array")));
    }
    serde_json::from_value(raw.clone())
        .map_err(|err| McpError::InvalidArgument(format!("invalid {key}: {err}")))
}

fn metrics_json(m: &CommitDagMetrics) -> Value {
    json!({
        "node_count": m.node_count,
        "edge_count": m.edge_count,
        "critical_path": m.critical_path,
        "widest_level": m.widest_level,
        "max_ready_antichain": m.max_ready_antichain,
        "antichain_definition": "exact_dilworth_max_ready_antichain",
        "ownership_entries": m.ownership_entries,
        "ownership_bytes": m.ownership_bytes,
    })
}

fn bound_accepted_payload(mut ok: CommitDagCommitted) -> Value {
    let mut committed_truncated = false;
    let mut ready_truncated = false;
    let build = |ok: &CommitDagCommitted, ct: bool, rt: bool| {
        let mut payload = json!({
            "client_request_id": ok.client_request_id,
            "phase": "accepted",
            "mission_id": ok.mission_id,
            "revision": ok.revision,
            "dry_run": ok.dry_run,
            "replayed": ok.replayed,
            "metrics": metrics_json(&ok.metrics),
            "ready_node_ids": ok.ready_node_ids,
            "ready_node_ids_truncated": rt,
            "committed_node_ids": ok.committed_node_ids,
            "committed_node_ids_truncated": ct,
            "edge_count": ok.edge_count,
            "contract_count": ok.contract_count,
        });
        if let Some(reason) = &ok.quote_refused {
            payload["quote_refused"] = json!(reason);
        }
        payload
    };
    let mut payload = build(&ok, committed_truncated, ready_truncated);
    while serde_json::to_string(&payload)
        .is_ok_and(|serialized| serialized.len() > MAX_COMMIT_DAG_RESPONSE_BYTES)
    {
        if !ok.committed_node_ids.is_empty() {
            ok.committed_node_ids.pop();
            committed_truncated = true;
        } else if !ok.ready_node_ids.is_empty() {
            ok.ready_node_ids.pop();
            ready_truncated = true;
        } else {
            break;
        }
        payload = build(&ok, committed_truncated, ready_truncated);
    }
    payload
}

fn bound_rejected_payload(mut rej: CommitDagRejected) -> Value {
    rej.mission_id = truncate_utf8(&rej.mission_id, MAX_VALIDATE_PATH_BYTES).to_owned();
    if let Some(args) = rej
        .next_step
        .recommended_args
        .as_mut()
        .and_then(Value::as_object_mut)
        && let Some(mid) = args.get("mission_id").and_then(Value::as_str)
    {
        args.insert(
            "mission_id".into(),
            json!(truncate_utf8(mid, MAX_VALIDATE_PATH_BYTES)),
        );
    }
    let build = |rej: &CommitDagRejected| {
        json!({
            "client_request_id": rej.client_request_id,
            "phase": "rejected",
            "mission_id": rej.mission_id,
            "dry_run": rej.dry_run,
            "issue": {
                "code": rej.code.as_str_name(),
                "current_revision": rej.current_revision,
                "detail": rej.detail,
            },
            "diagnostics": rej.diagnostics,
            "diagnostics_total": rej.diagnostics_total,
            "diagnostics_truncated": rej.diagnostics_truncated,
            "metrics": metrics_json(&rej.metrics),
            "next_step": rej.next_step,
        })
    };
    let mut payload = build(&rej);
    while serde_json::to_string(&payload)
        .is_ok_and(|serialized| serialized.len() > MAX_COMMIT_DAG_RESPONSE_BYTES)
        && !rej.diagnostics.is_empty()
    {
        rej.diagnostics.pop();
        rej.diagnostics_truncated = true;
        payload = build(&rej);
    }
    if serde_json::to_string(&payload)
        .is_ok_and(|serialized| serialized.len() > MAX_COMMIT_DAG_RESPONSE_BYTES)
        && !rej.detail.is_empty()
    {
        let full = std::mem::take(&mut rej.detail);
        let mut lo = 0usize;
        let mut hi = full
            .len()
            .saturating_sub(1)
            .min(MAX_COMMIT_DAG_RESPONSE_BYTES);
        let mut best = String::new();
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let prefix = truncate_utf8(&full, mid);
            rej.detail = format!("{prefix}...");
            let candidate = build(&rej);
            if serde_json::to_string(&candidate)
                .is_ok_and(|s| s.len() <= MAX_COMMIT_DAG_RESPONSE_BYTES)
            {
                best = rej.detail.clone();
                lo = mid + 1;
            } else {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
        rej.detail = best;
        payload = build(&rej);
    }
    payload
}

pub(super) async fn dispatch_commit_dag(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, ALLOWED_KEYS)?;
    let mission_id = default_target(
        daemon,
        actor,
        opt_str(args, "mission_id")?,
        None,
        None,
        None,
        None,
    )
    .mission_id
    .filter(|s| !s.is_empty())
    .ok_or_else(|| McpError::InvalidArgument("mission_id is required".into()))?;
    let repo_id = opt_str(args, "repo_id")?.map(str::to_owned);
    let expected_revision = req_u64(args, "expected_revision")?;
    let dry_run = opt_bool(args, "dry_run")?.unwrap_or(false);
    let nodes: Vec<CommitDagNodeInput> = parse_array(args, "nodes", true)?;
    let edges: Vec<CommitDagEdgeInput> = parse_array(args, "edges", false)?;
    let contracts: Vec<CommitDagContractInput> = parse_array(args, "contracts", false)?;

    let input = CommitDagInput {
        mission_id,
        repo_id,
        expected_revision,
        client_request_id: request_id.to_owned(),
        nodes,
        edges,
        contracts,
        dry_run,
        quote: opt_str(args, "quote")?.map(str::to_owned),
    };
    match daemon
        .commit_dag(actor, input)
        .await
        .map_err(McpError::from)?
    {
        CommitDagOutcome::Accepted(ok) => Ok((bound_accepted_payload(ok), false)),
        CommitDagOutcome::Rejected(rej) => match rej.code {
            v1::IssueCode::PermissionDenied => Err(McpError::PermissionDenied(rej.detail)),
            v1::IssueCode::IdempotencyConflict => Err(McpError::Rejected {
                code: v1::IssueCode::IdempotencyConflict,
                message: rej.detail,
            }),
            _ => Ok((bound_rejected_payload(rej), true)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::handlers::dispatch_tests::open_daemon;
    use super::*;
    use crate::fixture::ids;
    use crate::state::MissionMeta;

    async fn seed_clean_mission(daemon: &AkortDaemon, mission_id: &str) {
        let mid = mission_id.to_owned();
        daemon
            .host(move |tx| {
                tx.internal().missions.insert(
                    mid.clone(),
                    MissionMeta {
                        owner_epoch: 1,
                        owner_environment_id: ids::ENV_LOCAL.into(),
                        ..Default::default()
                    },
                );
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", &mid, 1)),
                    project_id: format!("proj-{mid}"),
                    root_id: format!("root-{mid}"),
                    title: format!("Clean {mid}"),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    owner_epoch: 1,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed mission");
    }

    fn plan_revision(daemon: &AkortDaemon, mission_id: &str) -> u64 {
        daemon.read(|s| {
            s.internal
                .missions
                .get(mission_id)
                .map_or(0, |m| m.plan_revision)
        })
    }

    #[tokio::test]
    async fn commit_dag_dry_run_commit_and_replay_via_mcp() {
        let (daemon, dir) = open_daemon("commit-dag-mcp");
        let owner = Actor::owner();
        let mission_id = "mission-clean-mcp";
        seed_clean_mission(&daemon, mission_id).await;
        let rev = plan_revision(&daemon, mission_id);
        let dry_req = akort_proto::new_request_id();
        let commit_req = akort_proto::new_request_id();
        let dry = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": rev,
                "dry_run": true,
                "client_request_id": dry_req,
                "nodes": [
                    { "id": "cd-mcp-a", "title": "A", "kind": "lane", "owned_files": ["src/a.rs"] },
                    { "id": "cd-mcp-b", "title": "B", "kind": "lane", "owned_files": ["src/b.rs"] }
                ]
            }),
        )
        .await
        .expect("dry run");
        assert!(!dry.is_error);
        assert_eq!(dry.payload["phase"], "accepted");
        assert_eq!(dry.payload["dry_run"], true);
        assert_eq!(
            dry.payload["metrics"]["antichain_definition"],
            "exact_dilworth_max_ready_antichain"
        );
        assert_eq!(
            dry.payload["ready_node_ids"],
            json!(["cd-mcp-a", "cd-mcp-b"])
        );

        let args = json!({
            "action": "commit_dag",
            "mission_id": mission_id,
            "expected_revision": rev,
            "client_request_id": commit_req,
            "nodes": [
                { "id": "cd-mcp-a", "title": "A", "kind": "lane", "owned_files": ["src/a.rs"] }
            ]
        });
        let committed = dispatch_builtin_tool(&daemon, &owner, "akort.plan_manage", args.clone())
            .await
            .expect("commit");
        assert!(!committed.is_error);
        assert_eq!(committed.payload["replayed"], false);

        let replayed = dispatch_builtin_tool(&daemon, &owner, "akort.plan_manage", args)
            .await
            .expect("replay");
        assert!(!replayed.is_error);
        assert_eq!(replayed.payload["replayed"], true);

        let conflict = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": rev,
                "client_request_id": commit_req,
                "nodes": [
                    { "id": "cd-mcp-other", "title": "Other", "kind": "lane", "owned_files": ["src/o.rs"] }
                ]
            }),
        )
        .await
        .expect_err("idempotency conflict");
        assert_eq!(conflict.code(), "IDEMPOTENCY_CONFLICT");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn commit_dag_validates_args_and_preserves_rejection_next_step() {
        let (daemon, dir) = open_daemon("commit-dag-reject");
        let owner = Actor::owner();
        let mission_id = "mission-clean-reject";
        seed_clean_mission(&daemon, mission_id).await;
        let rev = plan_revision(&daemon, mission_id);

        let bad_kind = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": rev,
                "nodes": [{ "id": "x", "title": "X", "kind": "bogus" }]
            }),
        )
        .await
        .expect_err("unknown kind");
        assert_eq!(bad_kind.code(), "INVALID_ARGUMENT");

        let bad_edges = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": rev,
                "nodes": [],
                "edges": "not-an-array"
            }),
        )
        .await
        .expect_err("non-array edges");
        assert_eq!(bad_edges.code(), "INVALID_ARGUMENT");

        let rejected = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": rev,
                "dry_run": true,
                "nodes": [
                    { "id": "cd-cyc-1", "title": "1", "kind": "lane", "owned_files": ["src/1.rs"] },
                    { "id": "cd-cyc-2", "title": "2", "kind": "lane", "owned_files": ["src/2.rs"] }
                ],
                "edges": [
                    { "prerequisite_id": "cd-cyc-1", "dependent_id": "cd-cyc-2", "required_output": "contract:a@>=1" },
                    { "prerequisite_id": "cd-cyc-2", "dependent_id": "cd-cyc-1", "required_output": "contract:b@>=1" }
                ]
            }),
        )
        .await
        .expect("rejected payload");
        assert!(rejected.is_error);
        assert_eq!(rejected.payload["phase"], "rejected");
        assert!(rejected.payload["issue"]["code"].is_string());
        assert_eq!(
            rejected.payload["metrics"]["antichain_definition"],
            "exact_dilworth_max_ready_antichain"
        );
        let expected_hint = rejected.payload["next_step"]["hint"]
            .as_str()
            .expect("hint")
            .to_owned();

        let lead = Actor::agent(
            "tok-lead",
            ids::AGENT_COORDINATOR,
            "lead",
            ids::MISSION_LIVE,
            1,
            1,
        );
        let step = next_step::next_step_for(
            &daemon,
            &lead,
            Some(McpTool::PlanManage),
            Ok(&rejected.payload),
        )
        .await
        .expect("lead next_step");
        assert_eq!(step.hint, expected_hint);
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.plan_manage"));
        assert_eq!(
            step.recommended_args.as_ref().and_then(|a| a.get("action")),
            Some(&json!("commit_dag"))
        );

        let worker = Actor::agent(
            "tok-res",
            ids::AGENT_QUALITY,
            "researcher",
            ids::MISSION_LIVE,
            1,
            1,
        );
        let narrowed = next_step::next_step_for(
            &daemon,
            &worker,
            Some(McpTool::PlanManage),
            Ok(&rejected.payload),
        )
        .await
        .expect("researcher next_step");
        assert_eq!(narrowed.hint, expected_hint);
        assert_eq!(narrowed.recommended_tool, None);
        assert_eq!(narrowed.recommended_args, None);

        let researcher_tools = list_tools_for_role(CanonicalRole::Researcher);
        println!(
            "F183 researcher schema tokens = {}",
            estimate_schema_tokens(&researcher_tools)
        );
        let researcher_plan = researcher_tools
            .iter()
            .find(|t| t.name == "akort.plan_manage")
            .expect("plan_manage");
        assert!(
            !researcher_plan.input_schema["properties"]["action"]["enum"]
                .as_array()
                .expect("enum")
                .iter()
                .any(|v| v == "commit_dag")
        );
        for role in [
            CanonicalRole::Root,
            CanonicalRole::SubCoordinator,
            CanonicalRole::Lead,
        ] {
            let plan = list_tools_for_role(role)
                .into_iter()
                .find(|t| t.name == "akort.plan_manage")
                .expect("plan_manage");
            assert!(
                plan.input_schema["properties"]["action"]["enum"]
                    .as_array()
                    .expect("enum")
                    .iter()
                    .any(|v| v == "commit_dag"),
                "{} missing commit_dag",
                role.as_str()
            );
        }

        let denied = dispatch_commit_dag(
            &daemon,
            &worker,
            &json!({
                "action": "commit_dag",
                "mission_id": ids::MISSION_LIVE,
                "expected_revision": rev,
                "dry_run": true,
                "nodes": []
            })
            .as_object()
            .unwrap()
            .clone(),
            &akort_proto::new_request_id(),
        )
        .await
        .expect_err("researcher denied");
        assert_eq!(denied.code(), "PERMISSION_DENIED");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn commit_dag_bounds_large_responses_never_spills_dry_run_and_spill_keeps_next_step() {
        let (daemon, dir) = open_daemon("commit-dag-bounds");
        let owner = Actor::owner();
        let mission_id = "mission-clean-bounds";
        seed_clean_mission(&daemon, mission_id).await;
        let artifacts_before = daemon.read(|s| s.tables.artifacts.len());

        // 240 nodes with 100-byte IDs would exceed 32 KiB if both committed_node_ids and ready_node_ids were unbounded.
        let nodes: Vec<Value> = (0..240)
            .map(|i| {
                let id = format!("node-{i:04}-{}", "a".repeat(90));
                json!({
                    "id": id,
                    "title": format!("Node {i}"),
                    "kind": "lane",
                    "owned_files": [format!("src/f{i}.rs")]
                })
            })
            .collect();
        let dry = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": mission_id,
                "expected_revision": 0,
                "dry_run": true,
                "nodes": nodes,
            }),
        )
        .await
        .expect("large dry run");
        assert!(!dry.is_error);
        assert!(!dry.spilled);
        assert!(dry.artifact_ref.is_none());
        let encoded_len = serde_json::to_string(&dry.payload).unwrap().len();
        assert!(
            encoded_len <= MAX_COMMIT_DAG_RESPONSE_BYTES,
            "dry_run accepted payload {encoded_len} exceeds {MAX_COMMIT_DAG_RESPONSE_BYTES}"
        );
        assert_eq!(dry.payload["committed_node_ids_truncated"], true);
        assert_eq!(dry.payload["metrics"]["node_count"], 240);
        assert_eq!(
            daemon.read(|s| s.tables.artifacts.len()),
            artifacts_before,
            "dry_run must never persist spill artifacts"
        );

        // Oversized dry_run raw payload passed directly to finish_call must also never spill.
        let huge_dry = json!({
            "dry_run": true,
            "phase": "rejected",
            "blob": "x".repeat(SPILL_THRESHOLD_BYTES + 1024),
        });
        let dry_res = finish_call(
            &daemon,
            &owner,
            "akort.plan_manage",
            akort_proto::new_request_id(),
            huge_dry,
        )
        .await
        .expect("finish_call dry_run");
        assert!(!dry_res.spilled);
        assert_eq!(daemon.read(|s| s.tables.artifacts.len()), artifacts_before);

        // Oversized non-dry-run rejected payload preserves phase & next_step in spilled stub.
        let huge_err = json!({
            "phase": "rejected",
            "next_step": { "hint": "Keep this hint", "recommended_tool": "akort.plan_manage" },
            "blob": "y".repeat(SPILL_THRESHOLD_BYTES + 1024),
        });
        let (spilled, art_ref) = spill_payload_if_oversized(&daemon, &owner, huge_err)
            .await
            .expect("spill err");
        assert!(art_ref.is_some());
        assert_eq!(spilled["spilled"], true);
        assert_eq!(spilled["phase"], "rejected");
        assert_eq!(spilled["next_step"]["hint"], "Keep this hint");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_agent_hears_why_its_quote_did_not_count() {
        let (daemon, dir) = open_daemon("commit-dag-quote");
        let role = "coordinator";
        let agent =
            super::super::test_support::live_agent(&daemon, ids::AGENT_COORDINATOR, role).await;
        let committed = dispatch_builtin_tool(
            &daemon,
            &agent,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": ids::MISSION_LIVE,
                "expected_revision": plan_revision(&daemon, ids::MISSION_LIVE),
                "client_request_id": akort_proto::new_request_id(),
                "nodes": [{ "id": "cd-quote", "title": "Q", "kind": "lane", "owned_files": ["quote/q.rs"] }],
                "quote": "words the owner never said"
            }),
        )
        .await
        .expect("commit");
        assert!(!committed.is_error, "{}", committed.payload);
        let reason = committed.payload["quote_refused"].as_str().expect("reason");
        assert!(
            reason.contains("not in a message the owner wrote"),
            "{reason}"
        );
        let origin = daemon.read(|s| s.get::<v1::PlanNode>("cd-quote").expect("step").origin);
        assert_eq!(origin, None);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_answer_says_why_a_quote_did_not_count() {
        let mut committed = CommitDagCommitted {
            client_request_id: "req".into(),
            mission_id: "m".into(),
            revision: 1,
            dry_run: false,
            replayed: false,
            metrics: CommitDagMetrics::default(),
            ready_node_ids: Vec::new(),
            committed_node_ids: Vec::new(),
            edge_count: 0,
            contract_count: 0,
            quote_refused: None,
        };
        let payload = bound_accepted_payload(committed.clone());
        assert!(payload.get("quote_refused").is_none());
        committed.quote_refused = Some("too short".into());
        let payload = bound_accepted_payload(committed);
        assert_eq!(payload["phase"], "accepted");
        assert_eq!(payload["quote_refused"], "too short");
    }

    #[test]
    fn bound_rejected_payload_caps_oversized_detail_and_preserves_next_step() {
        let input = CommitDagInput {
            mission_id: "mission-huge-detail".into(),
            repo_id: None,
            expected_revision: 0,
            client_request_id: "req-huge-detail".into(),
            nodes: Vec::new(),
            edges: Vec::new(),
            contracts: Vec::new(),
            dry_run: true,
            quote: None,
        };
        let huge_detail = format!("{}é\"\\", "x".repeat(40 * 1024));
        let rej =
            CommitDagRejected::simple(&input, v1::IssueCode::InvalidArgument, None, huge_detail);
        let expected_hint = rej.next_step.hint.clone();
        let bounded = bound_rejected_payload(rej);
        let serialized = serde_json::to_string(&bounded).expect("serialize");
        assert!(
            serialized.len() <= MAX_COMMIT_DAG_RESPONSE_BYTES,
            "bounded rejected payload {} exceeds {}",
            serialized.len(),
            MAX_COMMIT_DAG_RESPONSE_BYTES
        );
        let detail = bounded["issue"]["detail"].as_str().expect("detail");
        assert!(detail.ends_with("..."), "expected ellipsis suffix");
        assert_eq!(bounded["next_step"]["hint"], expected_hint);
        assert_eq!(
            bounded["next_step"]["recommended_tool"],
            json!("akort.plan_manage")
        );
    }

    #[tokio::test]
    async fn commit_dag_rejected_dry_run_bounds_oversized_mission_id() {
        let (daemon, dir) = open_daemon("commit-dag-big-mid");
        let owner = Actor::owner();
        let big_mid = format!("mission-{}", "m".repeat(40 * 1024));
        let res = dispatch_builtin_tool(
            &daemon,
            &owner,
            "akort.plan_manage",
            json!({
                "action": "commit_dag",
                "mission_id": big_mid,
                "expected_revision": 0,
                "dry_run": true,
                "nodes": [
                    { "id": "n1", "title": "N1", "kind": "lane", "owned_files": ["src/n1.rs"] }
                ]
            }),
        )
        .await
        .expect("rejected dry run");
        assert!(res.is_error);
        assert_eq!(res.payload["phase"], "rejected");
        let encoded_len = serde_json::to_string(&res.payload)
            .expect("serialize")
            .len();
        assert!(
            encoded_len <= MAX_COMMIT_DAG_RESPONSE_BYTES,
            "rejected dry_run payload {encoded_len} exceeds {MAX_COMMIT_DAG_RESPONSE_BYTES}"
        );
        assert!(
            res.payload["mission_id"]
                .as_str()
                .expect("mission_id")
                .len()
                <= MAX_VALIDATE_PATH_BYTES
        );
        assert!(
            res.payload["next_step"]["recommended_args"]["mission_id"]
                .as_str()
                .expect("recommended mission_id")
                .len()
                <= MAX_VALIDATE_PATH_BYTES
        );
        assert_eq!(
            res.payload["next_step"]["recommended_tool"],
            json!("akort.plan_manage")
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
