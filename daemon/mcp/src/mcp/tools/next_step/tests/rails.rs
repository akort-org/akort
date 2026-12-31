use akort_daemon_authz::authz::{BuiltInTool, CanonicalRole};
use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde_json::{Value, json};

use super::{LEAD, WORKER, lane, meta, open, rail_for, rail_payload, seed, view};
use crate::daemon::{Actor, AkortDaemon};
use crate::fixture::ids;
use crate::mcp::McpError;
use crate::mcp::catalog::{McpTool, NextStep};
use crate::mcp::tools::next_step::{next_step_for, rejection_code};

#[tokio::test]
async fn rail_walks_verify_then_review_then_complete_for_a_lane() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Running,
        vec![(lane("lane-ns-a", WORKER), meta(false, true, None))],
    )
    .await;

    let worker = rail_for(&daemon, WORKER, CanonicalRole::Implementer, None);
    assert_eq!(
        worker.recommended_tool, None,
        "run_tests needs commands the rail cannot supply"
    );
    assert_eq!(worker.recommended_args, None);
    assert!(
        worker.hint.contains("akort.run_tests with commands[]")
            && worker.hint.contains("lane-ns-a"),
        "{worker:?}"
    );
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_ne!(
        lead.recommended_tool.as_deref(),
        Some("akort.run_tests"),
        "worker still running: {lead:?}"
    );

    daemon
        .host(|tx| {
            tx.internal()
                .nodes
                .get_mut("lane-ns-a")
                .unwrap()
                .attestation = meta(false, true, Some("sha1")).attestation;
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_eq!(
        lead.recommended_tool.as_deref(),
        Some("akort.request_review")
    );
    assert_eq!(
        lead.recommended_args,
        Some(json!({ "lane_id": "lane-ns-a", "head_sha": "sha1" }))
    );

    daemon
        .host(|tx| {
            let mut node = tx.get::<v1::PlanNode>("lane-ns-a").cloned().unwrap();
            node.verdict = Some(v1::Verdict::Approve as i32);
            node.reviewed_sha = Some("sha1".into());
            tx.put(node);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_eq!(
        lead.recommended_tool.as_deref(),
        Some("akort.lane_complete")
    );
    assert_eq!(
        rail_for(&daemon, LEAD, CanonicalRole::Lead, None),
        lead,
        "byte-stable"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn rail_names_untriaged_findings_and_ready_nodes_for_coordinators() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Queued,
        vec![
            (lane("lane-ns-b", WORKER), meta(false, false, None)),
            (lane("lane-ns-c", WORKER), meta(false, false, None)),
        ],
    )
    .await;
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_eq!(lead.hint, "ready plan_node_ids: lane-ns-b, lane-ns-c");
    assert_eq!(
        lead.recommended_args,
        Some(json!({
            "action": "run_ready",
            "mission_id": ids::MISSION_LIVE,
            "selection_ref": { "kind": "plan_nodes", "id": "lane-ns-b" },
        }))
    );
    let worker = rail_for(&daemon, WORKER, CanonicalRole::Implementer, None);
    assert!(!worker.hint.contains("ready plan_node_ids"), "{worker:?}");

    daemon
        .host(|tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-ns-1", 1)),
                lane_id: "lane-ns-c".into(),
                kind: Some(v1::FollowUpKind::default() as i32),
                summary: "x".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_eq!(lead.hint, "triage untriaged findings: finding-ns-1");
    assert_eq!(lead.recommended_tool, None, "triage needs a disposition");
    daemon.shutdown();
}

#[tokio::test]
async fn rail_recovers_typed_rejections_and_generic_errors() {
    let (_dir, daemon) = open();
    seed(&daemon, v1::AgentState::Running, vec![]).await;
    let slice = McpError::from_issue(&v1::Issue {
        code: Some(v1::IssueCode::SliceTooLarge as i32),
        ..Default::default()
    });
    let step = rail_for(&daemon, LEAD, CanonicalRole::Lead, Some(&slice));
    assert!(step.hint.starts_with("SLICE_TOO_LARGE"));
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));

    let mentions = McpError::GateBlocked("PLAN_UNREVIEWED: free text is not a typed code".into());
    assert_eq!(rejection_code(Err(&mentions)), None);
    let unreviewed = McpError::from(tonic::Status::failed_precondition(
        v1::IssueCode::PlanUnreviewed.as_str_name(),
    ));
    assert_eq!(
        rejection_code(Err(&unreviewed)),
        Some(v1::IssueCode::PlanUnreviewed)
    );
    let step = rail_for(&daemon, LEAD, CanonicalRole::Lead, Some(&unreviewed));
    assert_eq!(
        step.recommended_tool.as_deref(),
        Some("akort.request_spec_review")
    );
    assert_eq!(
        step.recommended_args,
        Some(json!({ "plan_id": ids::MISSION_LIVE }))
    );
    let step = rail_for(
        &daemon,
        WORKER,
        CanonicalRole::Implementer,
        Some(&unreviewed),
    );
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.ask_parent"));
    assert_asks(&step);
    assert!(step.hint.starts_with("PLAN_UNREVIEWED"), "{}", step.hint);

    let files: Vec<String> = (0..6).map(|i| format!("src/f{i}.rs")).collect();
    let args = json!({ "parent_id": LEAD, "task": "t" });
    let rejected = super::super::actions::check_slice(args.as_object().unwrap(), &files)
        .expect("check")
        .expect("typed rejection payload");
    assert_eq!(
        rejection_code(Ok(&rejected)),
        Some(v1::IssueCode::SliceTooLarge)
    );
    let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &rejected);
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));
    assert_eq!(step.recommended_args, Some(rejected["args"].clone()));
    assert!(step.hint.contains("2 remaining files"), "{}", step.hint);
    assert_eq!(rejection_code(Ok(&json!({ "phase": "completed" }))), None);

    let denied = McpError::PermissionDenied("nope".into());
    let step = rail_for(&daemon, WORKER, CanonicalRole::Implementer, Some(&denied));
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.ask_parent"));
    assert_asks(&step);

    let blocked = McpError::GateBlocked("lane gate".into());
    let step = rail_for(&daemon, WORKER, CanonicalRole::Implementer, Some(&blocked));
    assert_eq!(step.hint, "GATE_BLOCKED: re-read state before retrying");
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.plan_manage"));
    daemon.shutdown();
}

fn assert_asks(step: &NextStep) {
    let args = step.recommended_args.as_ref().expect("complete args");
    let question = args["question"].as_str().expect("question");
    assert!(question.ends_with('?'), "{question}");
}

pub(super) fn gate_blocked_payload(kind: &str, id: &str) -> Value {
    json!({
        "phase": "rejected",
        "issue": {
            "code": v1::IssueCode::GateBlocked.as_str_name(),
            "blockers": { "kind": kind, "id": id },
        },
    })
}

async fn put_request(
    daemon: &AkortDaemon,
    id: &str,
    context: v1::Ref,
    route: v1::Ref,
    resolved: bool,
) {
    let request = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: "requests".into(),
            id: id.into(),
            revision: 1,
            ..Default::default()
        }),
        source_id: LEAD.into(),
        route_ref: Some(route),
        body: Some(v1::owner_request::Body::Escalation(v1::EscalationBody {
            from_agent_id: LEAD.into(),
            question: "quota".into(),
            context_ref: Some(context),
        })),
        resolution: resolved.then(v1::RequestResolution::default),
        ..Default::default()
    };
    daemon
        .host(move |tx| {
            tx.put(request);
            Ok(())
        })
        .await
        .expect("host")
        .expect("put request");
}

#[tokio::test]
async fn rail_escalates_a_cross_family_quota_wait() {
    let (_dir, daemon) = open();
    seed(&daemon, v1::AgentState::Running, vec![]).await;
    let payload = gate_blocked_payload(
        plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA,
        "agent-author",
    );
    let waits = |daemon: &AkortDaemon| {
        let step = rail_payload(daemon, LEAD, CanonicalRole::Lead, &payload);
        assert!(
            step.hint.starts_with("waiting_on_cross_family_quota")
                && step.hint.ends_with("wait for reviewer quota, then retry"),
            "{}",
            step.hint
        );
        assert_eq!(step.recommended_tool, None, "{step:?}");
        assert_eq!(step.recommended_args, None);
    };
    waits(&daemon);
    let block = |id: &str| v1::Ref {
        kind: plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.into(),
        id: id.into(),
        ..Default::default()
    };
    let parent = v1::Ref {
        kind: "agents".into(),
        id: ids::AGENT_COORDINATOR.into(),
        ..Default::default()
    };
    let owner = v1::Ref {
        kind: "environments".into(),
        id: "env".into(),
        ..Default::default()
    };
    put_request(
        &daemon,
        "req-unrelated",
        block("agent-other"),
        parent.clone(),
        false,
    )
    .await;
    put_request(&daemon, "req-owner", block("agent-author"), owner, false).await;
    put_request(
        &daemon,
        "req-closed",
        block("agent-author"),
        parent.clone(),
        true,
    )
    .await;
    waits(&daemon);
    put_request(&daemon, "req-tied", block("agent-author"), parent, false).await;
    let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
    assert!(step.hint.ends_with("; escalate"), "{}", step.hint);
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.escalate"));
    assert_eq!(
        step.recommended_args,
        Some(json!({ "request_id": "req-tied" }))
    );
    let other = gate_blocked_payload("not_a_known_blocker", "agent-author");
    let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &other);
    assert!(!step.hint.contains("escalate"), "{}", step.hint);
    daemon.shutdown();
}

#[tokio::test]
async fn rail_routes_use_land_lane_to_land_lane() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Running,
        vec![(lane("lane-ns-pr", WORKER), meta(false, true, None))],
    )
    .await;
    daemon
        .host(|tx| {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", "pr-ns-1", 1)),
                lane_id: "lane-ns-pr".into(),
                head_sha: "sha-pr-1".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let payload = gate_blocked_payload(plan_engine::review_gates::USE_LAND_LANE, "lane-ns-pr");
    let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
    assert!(step.hint.starts_with("use_land_lane"), "{}", step.hint);
    assert!(step.hint.contains("lane-ns-pr"), "{}", step.hint);
    assert_eq!(
        step.recommended_tool.as_deref(),
        Some("akort.lane_complete")
    );
    assert_eq!(
        step.recommended_args,
        Some(json!({ "action": "land_lane", "node_id": "lane-ns-pr", "head_sha": "sha-pr-1" }))
    );
    daemon.shutdown();
}

#[tokio::test]
async fn rail_names_the_pr_gap_only_when_the_rejection_names_it() {
    let (_dir, daemon) = open();
    let mut pr_lane = lane("lane-ns-pr", WORKER);
    pr_lane.requires_pr = Some(true);
    let mut plain = lane("lane-ns-plain", WORKER);
    plain.requires_pr = Some(false);
    seed(
        &daemon,
        v1::AgentState::Running,
        vec![
            (pr_lane, meta(false, true, None)),
            (plain, meta(false, true, None)),
        ],
    )
    .await;
    let ci =
        "ci_evidence_missing: no CI observed at head; wait for checks or set requires_pr=false";
    let step = |payload: &Value| rail_payload(&daemon, LEAD, CanonicalRole::Lead, payload);

    let direct = step(&gate_blocked_payload("no_linked_pr", "lane-ns-pr"));
    assert!(direct.hint.starts_with("no_linked_pr"), "{}", direct.hint);
    assert_eq!(direct.recommended_tool, None);
    let direct = step(&gate_blocked_payload("ci_evidence_missing", "lane-ns-pr"));
    assert_eq!(direct.hint, ci);
    assert_eq!(direct.recommended_tool, None);

    // A `lane_blockers` ref carries no reason codes (a compaction rejected for findings looks the same), so
    // the rail never infers a PR or CI gap from plan state, whatever that state is.
    let gate = gate_blocked_payload("lane_blockers", "lane-ns-pr");
    let silent = |gate: &Value| {
        let hint = step(gate).hint;
        assert!(
            !hint.starts_with("ci_evidence_missing") && !hint.starts_with("no_linked_pr"),
            "{hint}"
        );
    };
    silent(&gate);
    daemon
        .host(|tx| {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", "pr-ns-1", 1)),
                lane_id: "lane-ns-pr".into(),
                head_sha: "sha-pr-1".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    silent(&gate);
    silent(&gate_blocked_payload("lane_blockers", "lane-ns-plain"));
    daemon.shutdown();
}

#[test]
fn rail_permits_served_wave3c_actions_by_role() {
    let root = view(LEAD, CanonicalRole::Root);
    assert!(root.permits(
        McpTool::PlanManage,
        Some(&json!({ "action": "review_delta" }))
    ));
    let worker = view(WORKER, CanonicalRole::Implementer);
    assert!(worker.has(McpTool::AskParent));
    assert!(worker.permits(McpTool::StageUpdate, None));
    assert!(!worker.permits(
        McpTool::PlanManage,
        Some(&json!({ "action": "review_delta" }))
    ));
}

async fn lead_rail(daemon: &AkortDaemon) -> String {
    let lead = Actor::agent("tok-lead", LEAD, "lead", ids::MISSION_LIVE, 1, 0);
    let step = next_step_for(daemon, &lead, None, Ok(&json!({})))
        .await
        .expect("next_step");
    serde_json::to_string(&step).expect("serialize")
}

#[tokio::test]
async fn rail_without_plan_read_emits_no_lane_finding_or_sha() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Done,
        vec![(
            lane("lane-ns-verified", WORKER),
            meta(false, false, Some("sha-secret-1")),
        )],
    )
    .await;
    let narrowed = json!({
        "allowed_builtin_tools": BuiltInTool::ALL
            .iter()
            .filter(|cap| **cap != BuiltInTool::PlanRead)
            .map(|cap| cap.name())
            .collect::<Vec<_>>()
    })
    .to_string();
    let forbidden = ["lane-ns", "finding-ns", "sha-secret"];

    let open_view = lead_rail(&daemon).await;
    assert!(open_view.contains("lane-ns-verified"), "{open_view}");
    assert!(open_view.contains("sha-secret-1"), "{open_view}");
    daemon
        .host(|tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-ns-1", 1)),
                lane_id: "lane-ns-verified".into(),
                kind: Some(v1::FollowUpKind::default() as i32),
                summary: "x".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let open_view = lead_rail(&daemon).await;
    assert!(open_view.contains("finding-ns-1"), "{open_view}");

    daemon
        .host(move |tx| {
            crate::storage::set_meta(
                tx.sql,
                &format!(
                    "{}lead",
                    akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                ),
                &narrowed,
            )
            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("narrow lead");
    let blind = lead_rail(&daemon).await;
    for needle in forbidden {
        assert!(!blind.contains(needle), "{needle} leaked: {blind}");
    }
    daemon.shutdown();
}
