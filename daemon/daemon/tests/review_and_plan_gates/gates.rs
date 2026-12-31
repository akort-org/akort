#![allow(unused_imports)]

use crate::common::*;
use akort_daemon_plan_engine::plan_engine::review_gates;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, IssueCode};

async fn add(daemon: &AkortDaemon, id: &str, kind: v1::PlanNodeKind, requires_pr: Option<bool>) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(kind as i32),
                owner: ids::AGENT_EVENTS.into(),
                requires_pr,
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut akort_daemon_kernel::storage::Tx) -> R + Send + 'static,
) -> R {
    daemon
        .host(move |tx| Ok(f(tx)))
        .await
        .expect("host")
        .expect("host decide")
}

async fn put_finding(
    daemon: &AkortDaemon,
    id: &str,
    lane: &str,
    source: &str,
    finding: v1::Finding,
) {
    let (id, lane, source) = (id.to_owned(), lane.to_owned(), source.to_owned());
    host(daemon, move |tx| {
        let r#ref = Some(tx.make_ref("findings", &id, 1));
        tx.put(v1::Finding {
            r#ref,
            lane_id: lane,
            source_lane_id: source,
            summary: "finding".into(),
            ..finding
        });
    })
    .await;
}

async fn mark_done(daemon: &AkortDaemon, id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                attestation: None,
            },
        )
        .await
        .expect("mark done")
}

async fn land(daemon: &AkortDaemon, id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::LandLaneRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                head_sha: "abc1234".into(),
                attestation_ref: None,
            },
        )
        .await
        .expect("land lane")
}

async fn triage(
    daemon: &AkortDaemon,
    finding: &str,
    disposition: v1::TriageDisposition,
    target: v1::Target,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::TriageFindingRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(finding.into()),
                        ..target
                    },
                    finding_revision(daemon, finding),
                ),
                disposition: Some(disposition as i32),
                reason: Some("because".into()),
                revisit_when: Some("later".into()),
                assignee: Some(ids::AGENT_EVENTS.into()),
                prerequisite: None,
            },
        )
        .await
        .expect("triage")
}

async fn resolve(daemon: &AkortDaemon, finding: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::UpdateFindingRequest {
                meta: meta(entity(finding), finding_revision(daemon, finding)),
                state: Some(v1::FindingState::Resolved as i32),
                evidence_ref: None,
            },
        )
        .await
        .expect("update finding")
}

async fn review(
    daemon: &AkortDaemon,
    id: &str,
    verdict: v1::Verdict,
    blocking: Vec<v1::FindingInput>,
) -> v1::Receipt {
    let generation = daemon.read(|s| {
        s.get::<v1::PlanNode>(id)
            .map(|n| n.review_generation)
            .expect("node")
    });
    daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                reviewed_sha: "abc1234".into(),
                review_slot_id: format!("slot-{id}"),
                review_generation: generation,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(verdict as i32),
                    blocking_findings: blocking,
                    follow_ups: vec![],
                    batch_ref: None,
                }),
            },
        )
        .await
        .expect("review submit")
}

fn p1(id: &str) -> v1::FindingInput {
    v1::FindingInput {
        severity: Some(v1::Severity::P1 as i32),
        summary: "production bug".into(),
        affected_node_id: id.into(),
        code_kind: Some(v1::CodeKind::Production as i32),
        ..Default::default()
    }
}

fn blocker_kind(receipt: &v1::Receipt) -> Option<String> {
    receipt
        .issue
        .as_ref()
        .and_then(|i| i.blockers.as_ref())
        .map(|b| b.kind.clone())
}

fn ledger(daemon: &AkortDaemon) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger")
}

fn reasons(daemon: &AkortDaemon, id: &str) -> Vec<String> {
    let sql = ledger(daemon);
    let mut out: Vec<String> = daemon.read(|s| {
        review_gates::compute_review_and_finding_blockers(s, &sql, ids::ENV_LOCAL, id)
            .expect("core")
            .into_iter()
            .map(|b| b.reason_code)
            .collect()
    });
    out.sort();
    out
}

fn finding_of(daemon: &AkortDaemon, lane: &str) -> String {
    daemon.read(|s| {
        s.tables
            .findings
            .iter()
            .find(|(_, f)| f.lane_id == lane)
            .map(|(id, _)| id.clone())
            .expect("finding")
    })
}

#[tokio::test]
async fn legacy_resolved_but_untriaged_finding_still_blocks_completion() {
    let dir = TestDir::new("gates-legacy");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "legacy", v1::PlanNodeKind::Build, None).await;
    put_finding(
        &daemon,
        "f-legacy",
        "legacy",
        "legacy",
        v1::Finding {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            state: Some(v1::FindingState::Resolved as i32),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(reasons(&daemon, "legacy"), ["untriaged_follow_up"]);
    let done = mark_done(&daemon, "legacy").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("lane_triage"));
}

#[tokio::test]
async fn triage_is_preserved_through_source_lane_id() {
    let dir = TestDir::new("gates-source");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "src-lane", v1::PlanNodeKind::Build, None).await;
    add(&daemon, "affected", v1::PlanNodeKind::Build, None).await;
    put_finding(
        &daemon,
        "f-src",
        "affected",
        "src-lane",
        v1::Finding {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            state: Some(v1::FindingState::Open as i32),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(reasons(&daemon, "src-lane"), ["untriaged_follow_up"]);
    assert_rejected(
        &mark_done(&daemon, "src-lane").await,
        IssueCode::GateBlocked,
    );
    let triaged = triage(
        &daemon,
        "f-src",
        v1::TriageDisposition::Deferred,
        node("src-lane"),
    )
    .await;
    assert_accepted(&triaged);
    assert!(reasons(&daemon, "src-lane").is_empty());
    assert_accepted(&mark_done(&daemon, "src-lane").await);
}

#[tokio::test]
async fn resolving_an_untriaged_finding_is_rejected() {
    let dir = TestDir::new("gates-resolve");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "res", v1::PlanNodeKind::Build, None).await;
    put_finding(
        &daemon,
        "f-res",
        "res",
        "res",
        v1::Finding {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            state: Some(v1::FindingState::Open as i32),
            ..Default::default()
        },
    )
    .await;
    let rejected = resolve(&daemon, "f-res").await;
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&rejected).as_deref(), Some("lane_triage"));
}

#[tokio::test]
async fn p0_deferral_is_rejected() {
    let dir = TestDir::new("gates-p0");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "p0", v1::PlanNodeKind::Build, None).await;
    put_finding(
        &daemon,
        "f-p0",
        "p0",
        "p0",
        v1::Finding {
            severity: Some(v1::Severity::P0 as i32),
            state: Some(v1::FindingState::Open as i32),
            ..Default::default()
        },
    )
    .await;
    let deferred = triage(&daemon, "f-p0", v1::TriageDisposition::Deferred, local()).await;
    assert_rejected(&deferred, IssueCode::GateBlocked);
}

#[tokio::test]
async fn fix_now_invalidates_approve_until_a_fresh_approve() {
    let dir = TestDir::new("gates-fixnow");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "fx", v1::PlanNodeKind::Build, None).await;
    assert_accepted(&review(&daemon, "fx", v1::Verdict::RequestChanges, vec![p1("fx")]).await);
    let finding = finding_of(&daemon, "fx");
    let generation = |d: &AkortDaemon| {
        d.read(|s| {
            s.get::<v1::PlanNode>("fx")
                .map(|n| n.review_generation)
                .expect("fx")
        })
    };
    let before = generation(&daemon);
    assert_accepted(&triage(&daemon, &finding, v1::TriageDisposition::FixNow, local()).await);
    assert_eq!(generation(&daemon), before + 1);
    assert!(daemon.read(|s| {
        s.get::<v1::PlanNode>("fx")
            .is_some_and(|n| n.verdict.is_none() && n.reviewed_sha.is_none())
    }));
    assert_accepted(&resolve(&daemon, &finding).await);
    assert_eq!(reasons(&daemon, "fx"), ["fix_now_rereview_required"]);
    assert_rejected(&mark_done(&daemon, "fx").await, IssueCode::GateBlocked);
    assert_accepted(&review(&daemon, "fx", v1::Verdict::Approve, vec![]).await);
    assert!(reasons(&daemon, "fx").is_empty());
    assert_accepted(&mark_done(&daemon, "fx").await);
}

#[tokio::test]
async fn mark_done_succeeds_on_non_pr_nodes() {
    let dir = TestDir::new("gates-nonpr");
    let daemon = open_seeded(&dir, clock());
    for (id, kind, requires_pr) in [
        ("n-seam", v1::PlanNodeKind::Seam, None),
        ("n-build", v1::PlanNodeKind::Build, None),
        ("n-decision", v1::PlanNodeKind::Decision, None),
        ("n-review", v1::PlanNodeKind::Review, None),
        ("n-lane-nopr", v1::PlanNodeKind::Lane, Some(false)),
    ] {
        add(&daemon, id, kind, requires_pr).await;
        assert_accepted(&mark_done(&daemon, id).await);
    }
}

#[tokio::test]
async fn pr_nodes_complete_only_through_land_lane() {
    let dir = TestDir::new("gates-pr");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "pr-lane", v1::MergeQueueState::Queued).await;
    add(&daemon, "pr-build", v1::PlanNodeKind::Build, Some(true)).await;
    add(&daemon, "plain", v1::PlanNodeKind::Build, None).await;
    let done = mark_done(&daemon, "pr-lane").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("use_land_lane"));
    let done = mark_done(&daemon, "pr-build").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("lane_blockers"));
    assert_rejected(&land(&daemon, "plain").await, IssueCode::InvalidArgument);
}

async fn put_unmet_stage_check(daemon: &AkortDaemon, stage: &str) {
    let stage = stage.to_owned();
    host(daemon, move |tx| {
        let mut agent = tx
            .get::<v1::Agent>(ids::AGENT_EVENTS)
            .cloned()
            .expect("owner");
        let stage_ref = tx.make_ref("stages", &stage, 1);
        let owner = agent.r#ref.clone();
        agent.stage_ref = Some(stage_ref.clone());
        tx.put(agent);
        tx.put(v1::Stage {
            r#ref: Some(stage_ref),
            owner,
            name: stage.clone(),
            required: 1,
            ..Default::default()
        });
        let r#ref = Some(tx.make_ref("stage_checks", &format!("check-{stage}"), 1));
        tx.put(v1::StageCheck {
            r#ref,
            stage_id: stage,
            name: "tests green".into(),
            required: true,
            ..Default::default()
        });
    })
    .await;
}

#[tokio::test]
async fn mark_done_falls_through_to_the_normal_gate_when_no_nudge_is_written() {
    let dir = TestDir::new("gates-stage");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "staged", v1::PlanNodeKind::Build, None).await;
    put_unmet_stage_check(&daemon, "stage-gate").await;
    put_finding(
        &daemon,
        "f-staged",
        "staged",
        "staged",
        v1::Finding {
            severity: Some(v1::Severity::P1 as i32),
            state: Some(v1::FindingState::Open as i32),
            disposition: Some(v1::TriageDisposition::BoundLane as i32),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        reasons(&daemon, "staged"),
        ["blocking_finding_open", review_gates::STAGE_CHECK_UNMET]
    );
    // The first attempt commits this turn's nudge; later attempts are rejected by Track B's
    // completion_gate on the spent nudge, before the normal blocker set.
    let _nudge = mark_done(&daemon, "staged").await;
    let done = mark_done(&daemon, "staged").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("stages"));
    assert_eq!(blocker_count(&done), 1);
    assert_accepted(&resolve(&daemon, "f-staged").await);
    assert_eq!(
        reasons(&daemon, "staged"),
        [review_gates::STAGE_CHECK_UNMET]
    );
    let done = mark_done(&daemon, "staged").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert!(!daemon.read(|s| s.internal.nodes["staged"].done));
}

#[tokio::test]
async fn first_incomplete_stage_attempt_commits_the_nudge_despite_other_blockers() {
    let dir = TestDir::new("gates-nudge");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "nudge-prereq", v1::PlanNodeKind::Build, None).await;
    add(&daemon, "nudged", v1::PlanNodeKind::Build, None).await;
    daemon
        .plan_add_edge("nudge-prereq", "nudged")
        .await
        .expect("edge");
    put_unmet_stage_check(&daemon, "stage-nudge").await;
    assert_eq!(
        reasons(&daemon, "nudged"),
        ["prerequisite_unmet", review_gates::STAGE_CHECK_UNMET]
    );
    let first = mark_done(&daemon, "nudged").await;
    assert_eq!(phase(&first), v1::ReceiptPhase::Accepted);
    assert_eq!(
        first.result.as_ref().map(|r| r.kind.as_str()),
        Some("stage_check_unmet")
    );
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM stage_nudges"), 1);
    assert!(!daemon.read(|s| s.internal.nodes["nudged"].done));
    assert_rejected(&mark_done(&daemon, "nudged").await, IssueCode::GateBlocked);
}

#[tokio::test]
async fn untriaged_rejection_wins_over_an_unmet_stage() {
    let dir = TestDir::new("gates-stage-untriaged");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "both", v1::PlanNodeKind::Build, None).await;
    put_unmet_stage_check(&daemon, "stage-both").await;
    put_finding(
        &daemon,
        "f-both",
        "both",
        "both",
        v1::Finding {
            state: Some(v1::FindingState::Open as i32),
            ..Default::default()
        },
    )
    .await;
    let done = mark_done(&daemon, "both").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("lane_triage"));
}

#[tokio::test]
async fn triaged_open_production_p1_blocks_whatever_its_kind_or_disposition() {
    let dir = TestDir::new("gates-blocking");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "blk", v1::PlanNodeKind::Build, None).await;
    let cases = [
        ("f-prod", v1::CodeKind::Production, false, true),
        ("f-unspec", v1::CodeKind::Unspecified, false, true),
        ("f-harness", v1::CodeKind::TestHarness, false, false),
        ("f-harness-silent", v1::CodeKind::TestHarness, true, true),
    ];
    for (id, code_kind, silent_false_pass, _) in cases {
        put_finding(
            &daemon,
            id,
            "blk",
            "blk",
            v1::Finding {
                kind: Some(v1::FollowUpKind::Invariant as i32),
                disposition: Some(v1::TriageDisposition::BoundLane as i32),
                severity: Some(v1::Severity::P1 as i32),
                state: Some(v1::FindingState::Assigned as i32),
                code_kind: Some(code_kind as i32),
                silent_false_pass,
                ..Default::default()
            },
        )
        .await;
    }
    let blocking: Vec<String> = daemon.read(|s| {
        let mut ids: Vec<String> = review_gates::blocking_findings(s, "blk")
            .into_iter()
            .map(|f| f.r#ref.as_ref().expect("ref").id.clone())
            .collect();
        ids.sort();
        ids
    });
    let mut expected: Vec<String> = cases
        .iter()
        .filter(|case| case.3)
        .map(|case| case.0.to_owned())
        .collect();
    expected.sort();
    assert_eq!(blocking, expected);
    assert_eq!(
        reasons(&daemon, "blk"),
        vec!["blocking_finding_open"; expected.len()]
    );
    assert_rejected(&mark_done(&daemon, "blk").await, IssueCode::GateBlocked);
}

/// A review of `id` by a fresh bound reviewer on its own slot, through authz.
async fn bound_review(
    daemon: &AkortDaemon,
    id: &str,
    slot: &str,
    verdict: v1::Verdict,
    blocking: Vec<v1::FindingInput>,
) -> v1::Receipt {
    let reviewer = super::cross_family::bound_reviewer(daemon, id, Some(slot), false).await;
    super::cross_family::bound_submit(daemon, &reviewer, id, verdict, blocking)
        .await
        .expect("bound review submit")
}

#[tokio::test]
async fn third_review_round_needs_production_blocker_and_override() {
    let dir = TestDir::new("gates-rounds");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "rounds", v1::PlanNodeKind::Build, None).await;
    let rounds = |slot| bound_review(&daemon, "rounds", slot, v1::Verdict::RequestChanges, vec![]);
    assert_accepted(&rounds("slot-1").await);
    assert_accepted(
        &bound_review(
            &daemon,
            "rounds",
            "slot-2",
            v1::Verdict::RequestChanges,
            vec![p1("rounds")],
        )
        .await,
    );
    let capped = rounds("slot-3").await;
    assert_rejected(&capped, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&capped).as_deref(), Some("review_round_cap"));
    let edit = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("rounds"), node_revision(&daemon, "rounds")),
                patch_ref: Some(v1::Ref {
                    kind: "review_round_override".into(),
                    id: "P1 regression needs a third look".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("override");
    assert_accepted(&edit);
    assert_accepted(&rounds("slot-4").await);
    assert!(review_gates::rewrite_vs_patch_due(
        &daemon.read(|s| s.clone()),
        "rounds"
    ));
    let fourth = rounds("slot-5").await;
    assert_rejected(&fourth, IssueCode::GateBlocked);
}

#[tokio::test]
async fn lane_gate_and_mark_done_share_one_blocker_set() {
    let dir = TestDir::new("gates-same");
    let daemon = open_seeded(&dir, clock());
    for id in ["same", "pre-a", "pre-b"] {
        add(&daemon, id, v1::PlanNodeKind::Build, None).await;
    }
    daemon.plan_add_edge("pre-a", "same").await.expect("edge a");
    daemon.plan_add_edge("pre-b", "same").await.expect("edge b");
    let sql = ledger(&daemon);
    let (gate, listed) = daemon.read(|s| {
        let gate = akort_daemon_plan_engine::plan_engine::lane_gate(
            s,
            &sql,
            ids::ENV_LOCAL,
            &node("same"),
        )
        .expect("gate")
        .expect("node");
        let listed = akort_daemon_plan_engine::plan_engine::blockers_for(
            s,
            &sql,
            ids::ENV_LOCAL,
            gate.blockers_ref.as_ref().expect("ref"),
        )
        .expect("blockers");
        (gate, listed)
    });
    let done = mark_done(&daemon, "same").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(gate.blocker_count, 2);
    assert_eq!(blocker_count(&done), gate.blocker_count);
    assert_eq!(listed.len() as u64, gate.blocker_count);
    let rejected_ref = done
        .issue
        .as_ref()
        .and_then(|i| i.blockers.clone())
        .expect("blockers ref");
    let gate_ref = gate.blockers_ref.expect("gate ref");
    assert_eq!(
        (rejected_ref.kind, rejected_ref.id),
        (gate_ref.kind, gate_ref.id)
    );
}

#[tokio::test]
async fn lane_gate_and_mark_done_both_report_open_scope_criteria() {
    let dir = TestDir::new("gates-scope");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "scoped", v1::PlanNodeKind::Build, None).await;
    let mut target = mission(ids::MISSION_LIVE);
    target.entity_id = Some(ids::AGENT_EVENTS.into());
    let scope = daemon
        .submit(
            &owner(),
            v1::UpdateScopeRequest {
                meta: meta(target, 0),
                expected_revision: 0,
                patch: Some(v1::LeadScopePatch {
                    plan_node_id: Some("scoped".into()),
                    criteria: vec![v1::ScopeCriterion {
                        id: "c-open".into(),
                        description: "still open".into(),
                        state: Some(v1::ScopeCriterionState::Open as i32),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("scope ledger");
    assert_accepted(&scope);
    assert_eq!(reasons(&daemon, "scoped"), ["scope_criteria_open"]);
    let done = mark_done(&daemon, "scoped").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_count(&done), 1);
}

#[tokio::test]
async fn rejected_mark_done_leaves_an_untriaged_guardrail_row() {
    let dir = TestDir::new("gates-guardrail");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "guarded", v1::PlanNodeKind::Build, None).await;
    put_finding(
        &daemon,
        "f-guard",
        "guarded",
        "guarded",
        v1::Finding {
            kind: Some(v1::FollowUpKind::Invariant as i32),
            state: Some(v1::FindingState::Open as i32),
            ..Default::default()
        },
    )
    .await;
    assert_rejected(&mark_done(&daemon, "guarded").await, IssueCode::GateBlocked);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'untriaged_finding_blocked' AND plan_node_id = 'guarded'"
        ),
        1
    );
}

/// A PR-requiring node approved at `abc1234` with a linked PR at that head, one passing CI check there, attested at the current evidence revision.
async fn landable_pr_node(daemon: &AkortDaemon, id: &str, queue_state: v1::MergeQueueState) {
    add(daemon, id, v1::PlanNodeKind::Lane, None).await;
    assert_accepted(&review(daemon, id, v1::Verdict::Approve, vec![]).await);
    let id = id.to_owned();
    host(daemon, move |tx| {
        let evidence_revision = tx
            .get::<v1::PlanNode>(&id)
            .map_or(0, |n| n.evidence_revision);
        let pr_id = format!("pr-{id}");
        let r#ref = Some(tx.make_ref("prs", &pr_id, 1));
        tx.put(v1::PullRequest {
            r#ref,
            repo_id: "atlas-app".into(),
            number: 9,
            lane_id: id.clone(),
            head_sha: "abc1234".into(),
            queue_state: Some(queue_state as i32),
            ..Default::default()
        });
        let check_ref = Some(tx.make_ref("pr_checks", &format!("check-{id}"), 1));
        tx.put(v1::PrCheck {
            r#ref: check_ref,
            pr_id,
            name: "ci".into(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: "abc1234".into(),
            ..Default::default()
        });
        tx.internal().nodes.entry(id).or_default().attestation =
            Some(akort_daemon_kernel::state::Attestation {
                head_sha: "abc1234".into(),
                passed: Some(true),
                evidence_revision,
                ..Default::default()
            });
    })
    .await;
}

fn mark_done_reasons(daemon: &AkortDaemon, id: &str) -> Vec<String> {
    let sql = ledger(daemon);
    let mut out: Vec<String> = daemon.read(|s| {
        review_gates::mark_done_blockers(s, &sql, ids::ENV_LOCAL, id)
            .expect("mark_done blockers")
            .into_iter()
            .map(|b| b.reason_code)
            .collect()
    });
    out.sort();
    out
}

#[tokio::test]
async fn mark_done_completes_a_pr_node_once_its_pr_merged_and_the_gate_passes() {
    let dir = TestDir::new("gates-merged");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "merged", v1::MergeQueueState::Merged).await;
    assert!(mark_done_reasons(&daemon, "merged").is_empty());
    assert_accepted(&mark_done(&daemon, "merged").await);
    assert!(daemon.read(|s| s.internal.nodes["merged"].done));
}

#[tokio::test]
async fn no_ci_observed_at_head_blocks_until_a_check_lands() {
    let dir = TestDir::new("gates-ci");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "no-ci", v1::MergeQueueState::Merged).await;
    host(&daemon, |tx| {
        tx.remove::<v1::PrCheck>("check-no-ci")
            .expect("seeded check");
    })
    .await;
    assert_eq!(mark_done_reasons(&daemon, "no-ci"), ["ci_evidence_missing"]);
    assert_rejected(&mark_done(&daemon, "no-ci").await, IssueCode::GateBlocked);
    host(&daemon, |tx| {
        let r#ref = Some(tx.make_ref("pr_checks", "check-other-head", 1));
        tx.put(v1::PrCheck {
            r#ref,
            pr_id: "pr-no-ci".into(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: "0ld5ha".into(),
            ..Default::default()
        });
    })
    .await;
    assert_eq!(mark_done_reasons(&daemon, "no-ci"), ["ci_evidence_missing"]);
    host(&daemon, |tx| {
        let r#ref = Some(tx.make_ref("pr_checks", "check-at-head", 1));
        tx.put(v1::PrCheck {
            r#ref,
            pr_id: "pr-no-ci".into(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: "abc1234".into(),
            ..Default::default()
        });
    })
    .await;
    assert!(mark_done_reasons(&daemon, "no-ci").is_empty());
    assert_accepted(&mark_done(&daemon, "no-ci").await);
}

#[tokio::test]
async fn pr_node_without_a_linked_pr_is_blocked_on_the_pr_not_use_land_lane() {
    let dir = TestDir::new("gates-no-pr");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "pr-less", v1::PlanNodeKind::Lane, None).await;
    let reasons = mark_done_reasons(&daemon, "pr-less");
    assert!(reasons.contains(&"no_linked_pr".to_owned()));
    assert!(!reasons.contains(&"use_land_lane".to_owned()));
    let done = mark_done(&daemon, "pr-less").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("lane_blockers"));
}

#[tokio::test]
async fn lane_gate_and_mark_done_agree_after_merge() {
    let dir = TestDir::new("gates-agree");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "agree", v1::MergeQueueState::Merged).await;
    let sql = ledger(&daemon);
    let gate = daemon.read(|s| {
        review_gates::lane_gate(s, &sql, ids::ENV_LOCAL, &node("agree"))
            .expect("lane gate")
            .expect("gate")
    });
    assert!(gate.eligible);
    assert_eq!(gate.blocker_count, 0);
    assert!(mark_done_reasons(&daemon, "agree").is_empty());
    assert_accepted(&mark_done(&daemon, "agree").await);
    host(&daemon, |tx| {
        tx.internal()
            .nodes
            .entry("agree".into())
            .or_default()
            .attestation = None;
    })
    .await;
    let gate = daemon.read(|s| {
        review_gates::lane_gate(s, &sql, ids::ENV_LOCAL, &node("agree"))
            .expect("lane gate")
            .expect("gate")
    });
    assert!(!gate.eligible);
    assert_eq!(
        gate.blocker_count,
        mark_done_reasons(&daemon, "agree").len() as u64
    );
}

#[tokio::test]
async fn mark_done_on_an_unmerged_pr_node_lists_its_blockers_and_use_land_lane() {
    let dir = TestDir::new("gates-unmerged");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "unmerged", v1::MergeQueueState::Queued).await;
    assert_eq!(mark_done_reasons(&daemon, "unmerged"), ["use_land_lane"]);
    host(&daemon, |tx| {
        let mut node = tx.internal().nodes.entry("unmerged".into()).or_default();
        node.attestation = None;
    })
    .await;
    assert_eq!(
        mark_done_reasons(&daemon, "unmerged"),
        ["use_land_lane", "verification_missing"]
    );
    let done = mark_done(&daemon, "unmerged").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("use_land_lane"));
    assert_eq!(blocker_count(&done), 2);
    assert!(!daemon.read(|s| s.internal.nodes["unmerged"].done));
}

#[tokio::test]
async fn attestation_from_an_older_evidence_revision_blocks_completion() {
    let dir = TestDir::new("gates-evidence");
    let daemon = open_seeded(&dir, clock());
    landable_pr_node(&daemon, "stale-ev", v1::MergeQueueState::Merged).await;
    host(&daemon, |tx| {
        let mut node = tx.get::<v1::PlanNode>("stale-ev").cloned().expect("node");
        node.evidence_revision += 1;
        tx.put(node);
    })
    .await;
    assert_eq!(
        mark_done_reasons(&daemon, "stale-ev"),
        ["verification_missing"]
    );
    assert_rejected(
        &mark_done(&daemon, "stale-ev").await,
        IssueCode::GateBlocked,
    );
}

#[tokio::test]
async fn spec_reviewer_binds_to_the_plan_id_and_structural_revision_not_head_sha() {
    let dir = TestDir::new("gates-spec-binding");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "spec-plan", v1::PlanNodeKind::Build, None).await;
    let spawned = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(v1::Target {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        ..local()
                    }),
                    expected_revision: 0,
                    device_id: owner().device,
                }),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "spec_reviewer".into(),
                action: Some(v1::SpawnAction::RequestSpecReview as i32),
                lane_id: "spec-plan".into(),
                ..Default::default()
            },
        )
        .await
        .expect("spawn spec reviewer");
    let reviewer = spawned.result.expect("spec reviewer").id;
    let binding = daemon.read(|s| {
        s.internal.agents[&reviewer]
            .review_binding
            .clone()
            .expect("binding")
    });
    assert_eq!(binding.plan_id, "spec-plan");
    assert!(binding.lane_id.is_empty());
    let (epoch, pin_generation) = daemon.read(|s| {
        (
            s.internal.missions[ids::MISSION_LIVE].owner_epoch,
            s.tables.pins.get(&reviewer).map_or(0, |p| p.generation),
        )
    });
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked) VALUES ('tok-spec', ?1, 'spec_reviewer', ?2, ?3, ?4, 'digest', 0)",
            rusqlite::params![reviewer, ids::MISSION_LIVE, epoch as i64, pin_generation as i64],
        )
        .expect("seed spec reviewer token");
    let submit = |reviewed_sha: &'static str| {
        let daemon = daemon.clone();
        let (reviewer, binding) = (reviewer.clone(), binding.clone());
        async move {
            let generation = daemon.read(|s| {
                s.get::<v1::PlanNode>("spec-plan")
                    .map_or(0, |n| n.review_generation)
            });
            let actor = akort_daemon_kernel::identity::Actor::agent(
                "tok-spec",
                reviewer.as_str(),
                "spec_reviewer",
                ids::MISSION_LIVE,
                epoch,
                pin_generation,
            );
            daemon
                .submit(
                    &actor,
                    v1::ReviewSubmitRequest {
                        meta: Some(v1::CommandMeta {
                            client_request_id: rid(),
                            target: Some(node("spec-plan")),
                            expected_revision: node_revision(&daemon, "spec-plan"),
                            device_id: actor.device.clone(),
                        }),
                        reviewed_sha: reviewed_sha.into(),
                        review_slot_id: binding.review_slot_id.clone(),
                        review_generation: generation,
                        review_round: binding.round,
                        verdict: Some(v1::ReviewVerdict {
                            verdict: Some(v1::Verdict::RequestChanges as i32),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .expect("spec review submit")
        }
    };
    assert_accepted(&submit("any-sha-the-spec-reviewer-saw").await);
    host(&daemon, |tx| {
        let mut node = tx.get::<v1::PlanNode>("spec-plan").cloned().expect("node");
        node.structural_revision += 1;
        tx.put(node);
    })
    .await;
    let stale = submit("another-sha").await;
    assert_rejected(&stale, IssueCode::RevisionConflict);
    assert!(
        stale
            .issue
            .as_ref()
            .and_then(|i| i.winner.as_ref())
            .is_none(),
        "the structural revision, not round admission, rejects it"
    );
}

/// Fences one claimed Send intent of `agent` as uncertain, as recovery reconciliation does.
async fn fence_send(daemon: &AkortDaemon, agent: &str, intent_key: &str) {
    let mut payload =
        serde_json::to_value(akort_daemon_mission::mission::AgentOutboxPayload::Send {
            agent_id: agent.into(),
            thread_id: format!("thread-{agent}"),
            turn_id: "turn-1".into(),
            turn_generation: 1,
            payload_text: "hello".into(),
            attachments: Vec::new(),
            command_id: "cmd-1".into(),
            actor: "owner".into(),
            device_id: String::new(),
            target_bytes: vec![],
            result_ref_bytes: vec![],
            revision: 1,
        })
        .expect("payload");
    payload["origin"] = serde_json::json!({ "turn_gen": 1, "pin_gen": 1 });
    let payload = payload.to_string().into_bytes();
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', 1, 1)",
            rusqlite::params![
                intent_key,
                akort_daemon_kernel::outbox::OUTBOX_KIND_SEND,
                agent,
                payload
            ],
        )
        .expect("seed claimed intent");
    let key = intent_key.to_owned();
    host(daemon, move |tx| {
        tx.internal()
            .uncertain_outbox_intents
            .insert(key, "reconcile_unknown".into());
    })
    .await;
}

fn fenced_request(mission_id: &str) -> v1::ListBlockersRequest {
    v1::ListBlockersRequest {
        window: Some(v1::Window {
            target: Some(local()),
            page: Some(v1::PageRequest {
                page_size: 10,
                page_token: String::new(),
            }),
            ..Default::default()
        }),
        blockers: Some(v1::Ref {
            kind: review_gates::MISSION_FENCED.into(),
            id: mission_id.into(),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn uncertain_fenced_intent_is_listed_as_a_mission_blocker_across_restarts() {
    use akort_rpc::v1::mission_service_server::MissionService;
    let dir = TestDir::new("gates-fenced");
    let daemon = open_seeded(&dir, clock());
    fence_send(&daemon, ids::AGENT_MAP_VIEW, "send:fenced-1").await;
    drop(daemon);
    let daemon = open_seeded(&dir, clock());
    let service = akort_daemon_runtime::server::AkortService::new(daemon.clone());
    let rows = service
        .list_blockers(owner_request(&daemon, fenced_request(ids::MISSION_LIVE)))
        .await
        .expect("list fenced")
        .into_inner()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason_code, "uncertain_fenced");
    assert_eq!(
        rows[0].r#ref.as_ref().map(|r| r.id.as_str()),
        Some("send:fenced-1")
    );
    assert_eq!(
        rows[0].blocking.as_ref().map(|r| r.id.as_str()),
        Some("send:fenced-1")
    );
}

#[tokio::test]
async fn mission_fenced_blockers_deny_a_caller_from_another_mission() {
    use akort_rpc::v1::mission_service_server::MissionService;
    let dir = TestDir::new("gates-fenced-denied");
    let daemon = open_seeded(&dir, clock());
    fence_send(&daemon, ids::AGENT_MAP_VIEW, "send:fenced-2").await;
    let (agent, role, mission, epoch, pin_generation) = daemon.read(|s| {
        let (agent, meta) = s
            .internal
            .agents
            .iter()
            .find(|(id, meta)| {
                !meta.mission_id.is_empty()
                    && meta.mission_id != ids::MISSION_LIVE
                    && s.get::<v1::Agent>(id).is_some()
            })
            .expect("an agent of another mission");
        let role = s
            .get::<v1::Agent>(agent)
            .map(|a| a.role_key.clone())
            .expect("agent");
        (
            agent.clone(),
            role,
            meta.mission_id.clone(),
            s.internal.missions[&meta.mission_id].owner_epoch,
            s.tables.pins.get(agent).map_or(0, |pin| pin.generation),
        )
    });
    let pin_generation = if pin_generation == 0 {
        let pinned = agent.clone();
        host(&daemon, move |tx| {
            let route = tx
                .get::<v1::Pin>(ids::AGENT_MAP_VIEW)
                .and_then(|pin| pin.route.clone());
            let r#ref = Some(tx.make_ref("pins", &pinned, 1));
            tx.put(v1::Pin {
                r#ref,
                agent_id: pinned,
                generation: 1,
                route,
                ..Default::default()
            });
        })
        .await;
        1
    } else {
        pin_generation
    };
    let bearer = format!(
        "{}tok-other:abcd",
        akort_daemon_kernel::identity::AGENT_TOKEN_PREFIX
    );
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked) VALUES ('tok-other', ?1, ?2, ?3, ?4, ?5, ?6, 0)",
            rusqlite::params![
                agent,
                role,
                mission,
                epoch as i64,
                pin_generation as i64,
                akort_daemon_kernel::identity::token_digest_hex(&bearer)
            ],
        )
        .expect("seed token");
    let mut request = tonic::Request::new(fenced_request(ids::MISSION_LIVE));
    let metadata = request.metadata_mut();
    metadata.insert(
        akort_daemon_runtime::server::ACTOR_HEADER,
        agent.parse().expect("actor header"),
    );
    metadata.insert(
        akort_daemon_runtime::server::DEVICE_HEADER,
        akort_daemon_kernel::identity::agent_device_id(&agent)
            .parse()
            .expect("device header"),
    );
    metadata.insert(
        akort_daemon_runtime::server::CREDENTIAL_HEADER,
        bearer.parse().expect("credential header"),
    );
    let service = akort_daemon_runtime::server::AkortService::new(daemon.clone());
    let mut own = tonic::Request::new(fenced_request(&mission));
    *own.metadata_mut() = request.metadata().clone();
    let own_rows = service
        .list_blockers(own)
        .await
        .expect("the same authenticated agent reads its own mission")
        .into_inner()
        .rows;
    assert!(
        own_rows.is_empty(),
        "the fenced intent belongs to another mission"
    );
    let denied = service
        .list_blockers(request)
        .await
        .expect_err("another mission's caller");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
}

async fn bind_resource(daemon: &AkortDaemon, id: &str, resource: &str) {
    let (id, resource) = (id.to_owned(), resource.to_owned());
    host(daemon, move |tx| {
        let mut node = tx.get::<v1::PlanNode>(&id).cloned().expect("node");
        node.exclusive_resource = Some(resource);
        tx.put(node);
    })
    .await;
}

async fn declare_rig(daemon: &AkortDaemon, key: &str) {
    let declared = daemon
        .submit(
            &owner(),
            v1::DeclareResourceRequest {
                meta: meta(local(), 0),
                resource_key: key.into(),
                capacity: 1,
            },
        )
        .await
        .expect("declare resource");
    assert_accepted(&declared);
}

async fn hold_lease(daemon: &AkortDaemon, key: &str, lease_phase: v1::LeasePhase, node_id: &str) {
    host(daemon, |tx| {
        let r#ref = Some(tx.make_ref("agents", "agent-gate", 1));
        tx.put(v1::Agent {
            r#ref,
            parent_id: Some(ids::AGENT_COORDINATOR.into()),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        let meta = akort_daemon_kernel::state::AgentMeta {
            mission_id: ids::MISSION_LIVE.into(),
            turn_settled: true,
            ..Default::default()
        };
        tx.internal().agents.insert("agent-gate".into(), meta);
    })
    .await;
    let leased = daemon
        .submit(
            &owner(),
            v1::AcquireLeaseRequest {
                meta: meta(local(), 0),
                resource_key: key.into(),
                holder_id: "agent-gate".into(),
                slots: 1,
                phase: Some(lease_phase as i32),
                plan_node_id: node_id.into(),
            },
        )
        .await
        .expect("acquire lease");
    assert_eq!(phase(&leased), v1::ReceiptPhase::Completed, "{leased:?}");
}

fn assert_lease_required(receipt: &v1::Receipt, resource: &str) {
    assert_rejected(receipt, IssueCode::GateBlocked);
    assert_eq!(
        blocker_kind(receipt).as_deref(),
        Some("exclusive_resource_lease_required")
    );
    assert_eq!(
        receipt
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.id.as_str()),
        Some(resource)
    );
}

#[tokio::test]
async fn mark_done_needs_a_gate_lease_on_an_exclusive_resource_node() {
    let dir = TestDir::new("gates-lease-mark-done");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-md").await;
    add(&daemon, "bound", v1::PlanNodeKind::Build, None).await;
    bind_resource(&daemon, "bound", "rig-md").await;

    assert_lease_required(&mark_done(&daemon, "bound").await, "rig-md");
    assert!(!daemon.read(|s| s.internal.nodes.get("bound").is_some_and(|n| n.done)));

    hold_lease(&daemon, "rig-md", v1::LeasePhase::Build, "bound").await;
    assert_lease_required(&mark_done(&daemon, "bound").await, "rig-md");

    host(&daemon, |tx| {
        let id = tx
            .rows::<v1::Lease>()
            .values()
            .find(|l| l.plan_node_id == "bound")
            .and_then(|l| l.r#ref.as_ref().map(|r| r.id.clone()))
            .expect("build lease");
        tx.remove::<v1::Lease>(&id).expect("drop build lease");
    })
    .await;
    hold_lease(&daemon, "rig-md", v1::LeasePhase::Gate, "bound").await;
    assert_accepted(&mark_done(&daemon, "bound").await);
    assert!(daemon.read(|s| s.internal.nodes["bound"].done));
}

#[tokio::test]
async fn a_gate_lease_leaves_the_normal_gate_in_force() {
    let dir = TestDir::new("gates-lease-normal-gate");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-ng").await;
    add(&daemon, "leased", v1::PlanNodeKind::Build, None).await;
    bind_resource(&daemon, "leased", "rig-ng").await;
    hold_lease(&daemon, "rig-ng", v1::LeasePhase::Gate, "leased").await;
    put_finding(
        &daemon,
        "f-leased",
        "leased",
        "leased",
        v1::Finding {
            severity: Some(v1::Severity::P1 as i32),
            state: Some(v1::FindingState::Open as i32),
            disposition: Some(v1::TriageDisposition::BoundLane as i32),
            ..Default::default()
        },
    )
    .await;
    let done = mark_done(&daemon, "leased").await;
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_kind(&done).as_deref(), Some("lane_blockers"));
}

#[tokio::test]
async fn land_lane_needs_a_gate_lease_on_an_exclusive_resource_node() {
    let dir = TestDir::new("gates-lease-land");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-ll").await;
    landable_pr_node(&daemon, "pr-bound", v1::MergeQueueState::Queued).await;
    bind_resource(&daemon, "pr-bound", "rig-ll").await;

    assert_lease_required(&land(&daemon, "pr-bound").await, "rig-ll");
    hold_lease(&daemon, "rig-ll", v1::LeasePhase::Verify, "pr-bound").await;
    assert_lease_required(&land(&daemon, "pr-bound").await, "rig-ll");
}

#[tokio::test]
async fn land_lane_proceeds_with_a_gate_lease() {
    let dir = TestDir::new("gates-lease-land-ok");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-ok").await;
    landable_pr_node(&daemon, "pr-ok", v1::MergeQueueState::Queued).await;
    bind_resource(&daemon, "pr-ok", "rig-ok").await;
    hold_lease(&daemon, "rig-ok", v1::LeasePhase::Gate, "pr-ok").await;
    assert_accepted(&land(&daemon, "pr-ok").await);
}

#[tokio::test]
async fn mark_done_on_a_merged_pr_node_needs_a_gate_lease() {
    let dir = TestDir::new("gates-lease-pr-mark-done");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-pm").await;
    landable_pr_node(&daemon, "pr-merged", v1::MergeQueueState::Merged).await;
    bind_resource(&daemon, "pr-merged", "rig-pm").await;
    assert_eq!(
        mark_done_reasons(&daemon, "pr-merged"),
        [review_gates::EXCLUSIVE_RESOURCE_LEASE_REQUIRED]
    );
    assert_lease_required(&mark_done(&daemon, "pr-merged").await, "rig-pm");
    hold_lease(&daemon, "rig-pm", v1::LeasePhase::Gate, "pr-merged").await;
    assert_accepted(&mark_done(&daemon, "pr-merged").await);
}

#[tokio::test]
async fn lane_gate_and_mark_done_agree_on_a_missing_gate_lease() {
    let dir = TestDir::new("gates-lease-agree");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-ag").await;
    add(&daemon, "lease-only", v1::PlanNodeKind::Build, None).await;
    bind_resource(&daemon, "lease-only", "rig-ag").await;
    let gate = |daemon: &AkortDaemon| {
        let sql = ledger(daemon);
        daemon.read(|s| {
            review_gates::lane_gate(s, &sql, ids::ENV_LOCAL, &node("lease-only"))
                .expect("lane gate")
                .expect("gate")
        })
    };
    let blocked = gate(&daemon);
    assert!(!blocked.eligible);
    assert_eq!(
        reasons(&daemon, "lease-only"),
        [review_gates::EXCLUSIVE_RESOURCE_LEASE_REQUIRED]
    );
    assert_lease_required(&mark_done(&daemon, "lease-only").await, "rig-ag");
    hold_lease(&daemon, "rig-ag", v1::LeasePhase::Gate, "lease-only").await;
    let clear = gate(&daemon);
    assert!(clear.eligible);
    assert_eq!(clear.blocker_count, 0);
    assert_accepted(&mark_done(&daemon, "lease-only").await);
}

#[tokio::test]
async fn the_read_gate_projects_an_unmet_required_stage_check() {
    let dir = TestDir::new("gates-stage-read");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "stage-read", v1::PlanNodeKind::Build, None).await;
    put_unmet_stage_check(&daemon, "stage-read-gate").await;
    let sql = ledger(&daemon);
    let rows = daemon.read(|s| {
        review_gates::compute_review_and_finding_blockers(s, &sql, ids::ENV_LOCAL, "stage-read")
            .expect("core")
    });
    let [row] = rows.as_slice() else {
        panic!("one blocker per unmet check: {rows:?}");
    };
    assert_eq!(row.reason_code, review_gates::STAGE_CHECK_UNMET);
    assert_eq!(
        row.blocked.as_ref().map(|r| r.id.as_str()),
        Some(ids::AGENT_EVENTS)
    );
    let blocking = row.blocking.as_ref().expect("stage check ref");
    assert_eq!(
        (blocking.kind.as_str(), blocking.id.as_str()),
        ("stage_checks", "check-stage-read-gate")
    );
    let gate = daemon.read(|s| {
        review_gates::lane_gate(s, &sql, ids::ENV_LOCAL, &node("stage-read"))
            .expect("lane gate")
            .expect("gate")
    });
    assert!(!gate.eligible);
}

#[tokio::test]
async fn a_node_without_an_exclusive_resource_completes_without_a_lease() {
    let dir = TestDir::new("gates-lease-unbound");
    let daemon = open_seeded(&dir, clock());
    declare_rig(&daemon, "rig-un").await;
    add(&daemon, "unbound", v1::PlanNodeKind::Build, None).await;
    assert_accepted(&mark_done(&daemon, "unbound").await);
    landable_pr_node(&daemon, "pr-unbound", v1::MergeQueueState::Queued).await;
    assert_accepted(&land(&daemon, "pr-unbound").await);
}
