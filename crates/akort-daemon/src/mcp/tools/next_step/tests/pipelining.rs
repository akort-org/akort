//! The rail for lanes that owe a reconcile step to a `code_ready` upstream.

use super::*;
use crate::plan_engine::pipelining::{
    NeedsReconcile, Proof, ReconcileBaseline, ReconcileReason, ReconcileState, SpeculativeDep,
    Upstream, store,
};

const LANE: &str = "lane-ns-spec";
const UPSTREAM: &str = "lane-ns-up";

fn conflicted() -> Upstream {
    Upstream::Speculative(SpeculativeDep {
        base_sha: "c1".repeat(20),
        consumed_contracts: Default::default(),
        final_sha: Some("f1".repeat(20)),
        proof: None,
        bump: None,
        state: ReconcileState::NeedsReconcile(NeedsReconcile {
            reason: ReconcileReason::Conflict,
            detail: "conflict".into(),
            paths: vec!["src/a.rs".into()],
            paths_total: 1,
            bumped_contracts: Vec::new(),
        }),
    })
}

async fn seed_lane(daemon: &AkortDaemon, attestation: Option<&str>, approved: bool) {
    let mut node = lane(LANE, WORKER);
    if approved {
        node.verdict = Some(v1::Verdict::Approve as i32);
        node.reviewed_sha = attestation.map(str::to_owned);
    }
    seed(
        daemon,
        v1::AgentState::Done,
        vec![
            (lane(UPSTREAM, WORKER), meta(true, false, None)),
            (node, meta(false, true, attestation)),
        ],
    )
    .await;
}

async fn owe_reconcile(daemon: &AkortDaemon) {
    daemon
        .host(|tx| store::put_upstream(tx, LANE, UPSTREAM, conflicted()))
        .await
        .expect("host")
        .expect("upstream row");
}

fn assert_reconcile(step: &NextStep, stage: &str) {
    assert!(step.hint.contains(LANE), "{stage}: {step:?}");
    assert!(step.hint.contains("src/a.rs"), "{stage}: {step:?}");
    assert_eq!(
        step.recommended_tool.as_deref(),
        Some("akort.lane_complete"),
        "{stage}: {step:?}"
    );
    assert_eq!(
        step.recommended_args,
        Some(json!({ "action": "reconcile_upstream", "node_id": LANE })),
        "{stage}"
    );
}

#[tokio::test]
async fn reconcile_outranks_verify_review_and_landing() {
    for (stage, attestation, approved, usual) in [
        ("verify", None, false, "no passing verification"),
        ("review", Some("sha1"), false, "request review"),
        ("landing", Some("sha1"), true, "mark it done"),
    ] {
        let (_dir, daemon) = open();
        seed_lane(&daemon, attestation, approved).await;
        let before = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert!(before.hint.contains(usual), "{stage}: {before:?}");

        owe_reconcile(&daemon).await;
        let after = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_reconcile(&after, stage);
        daemon.shutdown();
    }
}

#[tokio::test]
async fn reconcile_outranks_a_use_land_lane_rejection() {
    let (_dir, daemon) = open();
    seed_lane(&daemon, Some("sha1"), true).await;
    let payload = gate_blocked_payload(plan_engine::review_gates::USE_LAND_LANE, LANE);
    let before = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
    assert!(before.hint.starts_with("use_land_lane"), "{before:?}");

    owe_reconcile(&daemon).await;
    let after = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
    assert_reconcile(&after, "use_land_lane");
    daemon.shutdown();
}

#[tokio::test]
async fn roles_without_lane_complete_get_the_reconcile_hint_only() {
    let (_dir, daemon) = open();
    seed_lane(&daemon, None, false).await;
    owe_reconcile(&daemon).await;
    let step = rail_for(&daemon, WORKER, CanonicalRole::Implementer, None);
    assert!(step.hint.contains("src/a.rs"), "{step:?}");
    assert_eq!(step.recommended_tool, None);
    assert_eq!(step.recommended_args, None);
    daemon.shutdown();
}

#[tokio::test]
async fn reconcile_state_stays_hidden_without_plan_read() {
    let (_dir, daemon) = open();
    seed_lane(&daemon, None, false).await;
    owe_reconcile(&daemon).await;
    let allow = [BuiltInTool::LaneComplete.name().to_owned()];
    let mut narrowed = view(LEAD, CanonicalRole::Lead);
    narrowed.allow = Some(&allow);
    assert!(!narrowed.can(BuiltInTool::PlanRead));
    let payload = gate_blocked_payload(plan_engine::review_gates::USE_LAND_LANE, LANE);
    for outcome in [json!({}), payload] {
        let step =
            daemon.read(|state| rail(state, &narrowed, Some(McpTool::Implement), Ok(&outcome)));
        assert!(!step.hint.contains("src/a.rs"), "{step:?}");
        assert_eq!(step.recommended_args, None);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn a_lane_complete_payload_keeps_its_own_next_step() {
    let (_dir, daemon) = open();
    let args = json!({ "action": "mark_done", "node_id": LANE });
    let own = json!({
        "phase": "completed",
        "next_step": {
            "hint": "own hint",
            "recommended_tool": "akort.lane_complete",
            "recommended_args": args,
        },
    });
    let step = |tool, role, agent, payload: &Value| {
        daemon.read(|state| rail(state, &view(agent, role), Some(tool), Ok(payload)))
    };
    let lead = step(McpTool::LaneComplete, CanonicalRole::Lead, LEAD, &own);
    assert_eq!(lead.hint, "own hint");
    assert_eq!(
        lead.recommended_tool.as_deref(),
        Some("akort.lane_complete")
    );
    assert_eq!(lead.recommended_args, Some(args));

    let worker = step(
        McpTool::LaneComplete,
        CanonicalRole::Implementer,
        WORKER,
        &own,
    );
    assert_eq!(worker.hint, "own hint");
    assert_eq!(worker.recommended_tool, None);

    let accepted_plan = step(McpTool::PlanManage, CanonicalRole::Lead, LEAD, &own);
    assert_ne!(accepted_plan.hint, "own hint");
    let plain = json!({ "phase": "completed" });
    assert_eq!(
        step(McpTool::LaneComplete, CanonicalRole::Lead, LEAD, &plain),
        step(McpTool::PlanManage, CanonicalRole::Lead, LEAD, &plain)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn local_tip_rejections_name_the_way_out() {
    let (_dir, daemon) = open();
    seed_lane(&daemon, Some("sha1"), true).await;
    for (kind, way_out) in [
        ("local_tip_moved", "verify and approve the tip"),
        ("local_tip_unresolved", "bind its worktree"),
        ("current_pr_unknown", "link the PR that lands it again"),
    ] {
        let payload = gate_blocked_payload(kind, LANE);
        let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
        assert!(step.hint.starts_with(kind), "{step:?}");
        assert!(step.hint.contains(LANE), "{step:?}");
        assert!(step.hint.contains(way_out), "{step:?}");
        assert_eq!(step.recommended_tool, None);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn a_reconciled_lane_is_sent_to_verification_not_back_to_reconcile() {
    let (_dir, daemon) = open();
    seed_lane(&daemon, None, false).await;
    let Upstream::Speculative(dep) = conflicted() else {
        unreachable!("conflicted is speculative")
    };
    let tip = "c2".repeat(20);
    let reconciled = Upstream::Speculative(SpeculativeDep {
        proof: Some(Proof {
            upstream_sha: "f1".repeat(20),
            tip: tip.clone(),
        }),
        state: ReconcileState::Reconciled {
            reconciled_sha: tip.clone(),
        },
        ..dep
    });
    daemon
        .host(move |tx| {
            store::put_upstream(tx, LANE, UPSTREAM, reconciled)?;
            let computed = ReconcileBaseline {
                sha: "f1".repeat(20),
                conflicts: Vec::new(),
            };
            store::put_baseline(tx, LANE, computed)
        })
        .await
        .expect("host")
        .expect("upstream row");
    let verify = json!({ "action": "verify", "node_id": LANE, "head_sha": tip });
    for (agent, role) in [
        (LEAD, CanonicalRole::Lead),
        (WORKER, CanonicalRole::Implementer),
    ] {
        let step = rail_for(&daemon, agent, role, None);
        assert!(step.hint.contains(&tip), "{step:?}");
        let tool = step.recommended_tool.as_deref();
        assert_eq!(tool, Some("akort.lane_verify"), "{step:?}");
        assert_eq!(step.recommended_args.as_ref(), Some(&verify), "{step:?}");
    }

    let allow = [BuiltInTool::LaneVerify.name().to_owned()];
    let mut narrowed = view(WORKER, CanonicalRole::Implementer);
    narrowed.allow = Some(&allow);
    assert!(!narrowed.can(BuiltInTool::PlanRead));
    let hidden = daemon.read(|state| rail(state, &narrowed, None, Ok(&json!({}))));
    assert!(!hidden.hint.contains(&tip), "{hidden:?}");
    assert_eq!(hidden.recommended_args, None);
    daemon.shutdown();
}

/// The gate refuses evidence measured against its own head, so an approved lane still needs a verification.
#[tokio::test]
async fn evidence_the_gate_refuses_sends_an_obliged_lane_back_to_verification() {
    let (_dir, daemon) = open();
    let head = "c2".repeat(20);
    seed_lane(&daemon, Some(&head), true).await;
    let own_head = head.clone();
    daemon
        .host(move |tx| {
            tx.internal().nodes.modify(LANE, |meta| {
                meta.attestation.as_mut().expect("attested").baseline_id = own_head;
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("self-measured");
    let ordinary = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert!(ordinary.hint.contains("mark it done"), "{ordinary:?}");

    let Upstream::Speculative(dep) = conflicted() else {
        unreachable!("conflicted is speculative")
    };
    let settled = SpeculativeDep {
        proof: Some(Proof {
            upstream_sha: "f1".repeat(20),
            tip: head.clone(),
        }),
        state: ReconcileState::Reconciled {
            reconciled_sha: head,
        },
        ..dep
    };
    daemon
        .host(|tx| store::put_upstream(tx, LANE, UPSTREAM, Upstream::Speculative(settled)))
        .await
        .expect("host")
        .expect("upstream row");
    for (agent, role) in [
        (LEAD, CanonicalRole::Lead),
        (WORKER, CanonicalRole::Implementer),
    ] {
        let step = rail_for(&daemon, agent, role, None);
        assert!(step.hint.contains("lane_verify"), "{step:?}");
        assert!(!step.hint.contains("mark it done"), "{step:?}");
    }
    daemon.shutdown();
}
