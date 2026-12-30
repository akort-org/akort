use crate::common;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, IssueCode};
use common::*;

fn land(daemon: &akort_daemon_runtime::daemon::AkortDaemon) -> v1::LandLaneRequest {
    v1::LandLaneRequest {
        meta: meta(
            node(ids::NODE_MAP_VIEW),
            node_revision(daemon, ids::NODE_MAP_VIEW),
        ),
        head_sha: ids::HEAD_248.into(),
        attestation_ref: None,
    }
}

fn ledger(daemon: &akort_daemon_runtime::daemon::AkortDaemon) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger")
}

/// Stands in for the landing worker settling a merged lane (no consumer exists yet).
async fn settle_landed(daemon: &akort_daemon_runtime::daemon::AkortDaemon, node_id: &str) {
    let node_id = node_id.to_owned();
    daemon
        .host(move |tx| {
            tx.internal().nodes.entry(node_id).or_default().done = true;
            Ok(())
        })
        .await
        .expect("host")
        .expect("settle landed");
}

fn gate(daemon: &akort_daemon_runtime::daemon::AkortDaemon) -> v1::LaneGate {
    let sql = ledger(daemon);
    daemon.read(|s| {
        akort_daemon_plan_engine::plan_engine::lane_gate(
            s,
            &sql,
            ids::ENV_LOCAL,
            &node(ids::NODE_MAP_VIEW),
        )
        .expect("gate query")
        .expect("gate")
    })
}

#[tokio::test]
async fn land_lane_requires_triage_of_every_follow_up_and_green_checks() {
    let dir = TestDir::new("triage");
    let daemon = open_seeded(&dir, clock());

    let initial = gate(&daemon);
    assert!(!initial.eligible);
    assert_eq!(
        initial.blocker_count, 3,
        "two untriaged follow-ups plus the failing replay check"
    );

    let blocked = daemon.submit(&owner(), land(&daemon)).await.expect("land");
    assert_rejected(&blocked, IssueCode::GateBlocked);
    assert_eq!(blocker_count(&blocked), 2);
    assert_eq!(
        blocked
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("lane_triage")
    );
    let done = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(
                    node(ids::NODE_MAP_VIEW),
                    node_revision(&daemon, ids::NODE_MAP_VIEW),
                ),
                attestation: None,
            },
        )
        .await
        .expect("mark done");
    assert_rejected(&done, IssueCode::GateBlocked);
    assert_eq!(blocker_count(&done), 2);

    // A typed review submission materializes untriaged findings; an untyped follow-up is rejected.
    let untyped = daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(
                    node(ids::NODE_LOCATION_STREAM),
                    node_revision(&daemon, ids::NODE_LOCATION_STREAM),
                ),
                reviewed_sha: "e0f1a2b".into(),
                review_slot_id: "slot-location".into(),
                review_generation: 1,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::Approve as i32),
                    blocking_findings: vec![],
                    follow_ups: vec![v1::FollowUp {
                        kind: None,
                        summary: "prose only".into(),
                        affected_node_id: ids::NODE_LOCATION_STREAM.into(),
                        evidence_ref: None,
                        anchors: vec![],
                        code_kind: None,
                        silent_false_pass: false,
                    }],
                    batch_ref: None,
                }),
            },
        )
        .await
        .expect("untyped");
    assert_rejected(&untyped, IssueCode::InvalidArgument);
    let typed = daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(
                    node(ids::NODE_LOCATION_STREAM),
                    node_revision(&daemon, ids::NODE_LOCATION_STREAM),
                ),
                reviewed_sha: "e0f1a2b".into(),
                review_slot_id: "slot-location".into(),
                review_generation: 1,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::Approve as i32),
                    blocking_findings: vec![],
                    follow_ups: vec![v1::FollowUp {
                        kind: Some(v1::FollowUpKind::Invariant as i32),
                        summary: "Stream offsets stay monotonic".into(),
                        affected_node_id: ids::NODE_LOCATION_STREAM.into(),
                        evidence_ref: None,
                        anchors: vec![],
                        code_kind: None,
                        silent_false_pass: false,
                    }],
                    batch_ref: None,
                }),
            },
        )
        .await
        .expect("typed");
    assert_accepted(&typed);
    let materialized = daemon.read(|s| {
        akort_daemon_plan_engine::plan_engine::untriaged(s, ids::NODE_LOCATION_STREAM).len()
    });
    assert_eq!(materialized, 1);
    assert_eq!(
        gate(&daemon).blocker_count,
        3,
        "another lane's review leaves this gate unchanged"
    );

    // Deferred needs actor, reason and revisit condition.
    let missing_reason = daemon
        .submit(
            &owner(),
            v1::TriageFindingRequest {
                meta: meta(entity(ids::FOLLOW_UP_RECONNECT_TIMER), 1),
                disposition: Some(v1::TriageDisposition::Deferred as i32),
                reason: None,
                revisit_when: Some("after GA".into()),
                assignee: None,
                prerequisite: None,
            },
        )
        .await
        .expect("missing reason");
    assert_rejected(&missing_reason, IssueCode::InvalidArgument);
    let deferred = daemon
        .submit(
            &owner(),
            v1::TriageFindingRequest {
                meta: meta(
                    entity(ids::FOLLOW_UP_RECONNECT_TIMER),
                    finding_revision(&daemon, ids::FOLLOW_UP_RECONNECT_TIMER),
                ),
                disposition: Some(v1::TriageDisposition::Deferred as i32),
                reason: Some("flap guard ships with the reconnect rewrite".into()),
                revisit_when: Some("reconnect rewrite lands".into()),
                assignee: None,
                prerequisite: None,
            },
        )
        .await
        .expect("defer");
    assert_accepted(&deferred);
    let one_left = daemon.submit(&owner(), land(&daemon)).await.expect("land");
    assert_rejected(&one_left, IssueCode::GateBlocked);
    assert_eq!(
        blocker_count(&one_left),
        1,
        "disposing one leaves one blocker"
    );

    // Hotfix disposition spawns a linked hotfix node that must finish before landing.
    let hotfix = daemon
        .submit(
            &owner(),
            v1::TriageFindingRequest {
                meta: meta(
                    entity(ids::FOLLOW_UP_REPLAY_TEST),
                    finding_revision(&daemon, ids::FOLLOW_UP_REPLAY_TEST),
                ),
                disposition: Some(v1::TriageDisposition::HotfixSpawned as i32),
                reason: None,
                revisit_when: None,
                assignee: Some(ids::AGENT_REPLAY_TESTS.into()),
                prerequisite: None,
            },
        )
        .await
        .expect("hotfix");
    assert_accepted(&hotfix);
    let hotfix_id = daemon
        .read(|s| {
            s.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST)
                .and_then(|f| f.prerequisite.clone())
        })
        .expect("hotfix prerequisite")
        .id;
    let prerequisite = daemon.submit(&owner(), land(&daemon)).await.expect("land");
    assert_rejected(&prerequisite, IssueCode::GateBlocked);
    assert_eq!(
        prerequisite
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("lane_blockers")
    );
    // Wave 3C: a HOTFIX requires a PR; with none linked yet MarkDone blocks on the missing PR. The landing settlement is simulated.
    let hotfix_done = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node(&hotfix_id), node_revision(&daemon, &hotfix_id)),
                attestation: None,
            },
        )
        .await
        .expect("hotfix done");
    assert_rejected(&hotfix_done, IssueCode::GateBlocked);
    assert_eq!(
        hotfix_done
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("lane_blockers")
    );
    settle_landed(&daemon, &hotfix_id).await;

    // Triage is clear; the failing check alone still prevents landing.
    let check_blocked = daemon.submit(&owner(), land(&daemon)).await.expect("land");
    assert_rejected(&check_blocked, IssueCode::GateBlocked);
    assert_eq!(blocker_count(&check_blocked), 1);
    let sql = ledger(&daemon);
    let blockers = daemon.read(|s| {
        akort_daemon_plan_engine::plan_engine::lane_blockers(
            s,
            &sql,
            ids::ENV_LOCAL,
            ids::NODE_MAP_VIEW,
            Some(ids::HEAD_248),
        )
        .expect("blockers")
    });
    assert_eq!(
        blockers
            .iter()
            .map(|b| b.reason_code.as_str())
            .collect::<Vec<_>>(),
        ["check_failed"]
    );

    // A stale head never lands.
    let stale = daemon
        .submit(
            &owner(),
            v1::LandLaneRequest {
                meta: meta(
                    node(ids::NODE_MAP_VIEW),
                    node_revision(&daemon, ids::NODE_MAP_VIEW),
                ),
                head_sha: "0000000".into(),
                attestation_ref: None,
            },
        )
        .await
        .expect("stale land");
    assert_rejected(&stale, IssueCode::GateBlocked);

    daemon
        .observe_check(
            ids::PR_248,
            "replay_keeps_marker",
            ids::HEAD_248,
            v1::CheckStatus::Success,
        )
        .await
        .expect("check green");
    assert!(gate(&daemon).eligible);
    let landed = daemon.submit(&owner(), land(&daemon)).await.expect("land");
    assert_eq!(phase(&landed), v1::ReceiptPhase::Accepted);
    let stages = daemon.read(|s| {
        s.tables
            .landing_stages
            .values()
            .filter(|stage| stage.lane_id == ids::NODE_MAP_VIEW && stage.head_sha == ids::HEAD_248)
            .count()
    });
    assert_eq!(stages, 3, "verify, merge and cleanup tracked independently");
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE intent_key = 'land:atlas-app:248:b21a4dc'"
        ),
        1
    );

    // The pending landing intent targets the lane, so the lane cannot be folded out from under it.
    let lane_done = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(
                    node(ids::NODE_MAP_VIEW),
                    node_revision(&daemon, ids::NODE_MAP_VIEW),
                ),
                attestation: None,
            },
        )
        .await
        .expect("lane done");
    assert_rejected(&lane_done, IssueCode::GateBlocked);
    settle_landed(&daemon, ids::NODE_MAP_VIEW).await;
    let grants: std::collections::BTreeMap<String, v1::Ref> = daemon.read(|s| {
        s.tables
            .file_locks
            .values()
            .filter(|lock| lock.holder_lane_id == ids::NODE_MAP_VIEW)
            .filter_map(|lock| lock.grant_ref.clone())
            .map(|grant| (grant.id.clone(), grant))
            .collect()
    });
    for grant in grants.into_values() {
        let released = daemon
            .submit(
                &owner(),
                v1::ReleaseFilesRequest {
                    meta: meta(node(ids::NODE_MAP_VIEW), 0),
                    grant_ref: Some(grant),
                    repo_id: String::new(),
                    ownership_version: 0,
                },
            )
            .await
            .expect("release grant");
        assert_accepted(&released);
    }
    let fold = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-landing"), 0),
                milestone_id: "milestone-landing".into(),
                selection: vec![v1::NodeRevisionPrecondition {
                    node_id: ids::NODE_MAP_VIEW.into(),
                    expected_revision: node_revision(&daemon, ids::NODE_MAP_VIEW),
                }],
                selection_ref: None,
            },
        )
        .await
        .expect("compact during landing");
    assert_rejected(&fold, IssueCode::GateBlocked);
    assert_eq!(
        fold.issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("outbox")
    );
    assert_eq!(blocker_count(&fold), 1);
    assert!(daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).is_some()));
}
