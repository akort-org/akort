use crate::common;
use akort_daemon_mission::effects::SettleOutcome;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, IssueCode};
use common::*;
use prost::Message;

async fn add_lane(daemon: &akort_daemon_runtime::daemon::AkortDaemon, id: &str) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

async fn mark_done(daemon: &akort_daemon_runtime::daemon::AkortDaemon, id: &str) {
    let receipt = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                attestation: None,
            },
        )
        .await
        .expect("mark done");
    assert_accepted(&receipt);
}

#[tokio::test]
async fn mark_done_persists_its_witness_atomically_and_refuses_what_it_cannot_persist() {
    let dir = TestDir::new("mark-done-evidence");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "evidence-lane").await;
    let sha = "a".repeat(40);
    let record = v1::RedBeforeGreen {
        test_command: "cargo test".into(),
        red_at_sha: sha.clone(),
        red_exit_code: 101,
        red_output_digest: "red".into(),
        green_at_sha: sha.clone(),
        green_output_digest: "green".into(),
        ..Default::default()
    };
    let with_record = v1::LaneAttestation {
        head_sha: sha.clone(),
        red_before_green: Some(record.clone()),
        ..Default::default()
    };
    let sha_and_diffstat = v1::LaneAttestation {
        head_sha: sha,
        diffstat: " 1 file changed, 2 insertions(+)".into(),
        tests_passed: 3,
        ..Default::default()
    };
    let submit = |attestation: v1::LaneAttestation, revision_skew: u64| {
        let daemon = &daemon;
        async move {
            daemon
                .submit(
                    &owner(),
                    v1::MarkDoneRequest {
                        meta: meta(
                            node("evidence-lane"),
                            node_revision(daemon, "evidence-lane") + revision_skew,
                        ),
                        attestation: Some(attestation),
                    },
                )
                .await
                .expect("submit")
        }
    };
    let witnesses = || count(&daemon, "SELECT COUNT(*) FROM lane_completion_witnesses");
    for attestation in [sha_and_diffstat, v1::LaneAttestation::default()] {
        assert_rejected(&submit(attestation, 0).await, IssueCode::Unsupported);
    }
    let mut invalid = with_record.clone();
    invalid
        .red_before_green
        .as_mut()
        .expect("record")
        .green_exit_code = 1;
    assert_rejected(&submit(invalid, 0).await, IssueCode::InvalidArgument);
    assert_eq!(witnesses(), 0, "refused evidence writes nothing");
    let stale = submit(with_record.clone(), 7).await;
    assert_ne!(phase(&stale), v1::ReceiptPhase::Accepted, "{stale:?}");
    assert_eq!(witnesses(), 0, "a rejected MarkDone writes no witness");
    assert_accepted(&submit(with_record, 0).await);
    assert_eq!(witnesses(), 1, "the accepted MarkDone writes exactly one");
}

fn compact(milestone: &str, selection: &[(&str, u64)]) -> v1::CompactPlanRequest {
    v1::CompactPlanRequest {
        meta: meta(entity(milestone), 0),
        milestone_id: milestone.into(),
        selection: selection
            .iter()
            .map(|(id, rev)| v1::NodeRevisionPrecondition {
                node_id: (*id).into(),
                expected_revision: *rev,
            })
            .collect(),
        selection_ref: None,
    }
}

#[tokio::test]
async fn plan_compact_rejects_live_claims_grants_and_leases_then_folds_atomically() {
    let dir = TestDir::new("compact");
    let daemon = open_seeded(&dir, clock());
    for id in ["fold-a", "fold-b", "fold-c", "live-d"] {
        add_lane(&daemon, id).await;
    }
    daemon
        .plan_add_edge("fold-a", "fold-b")
        .await
        .expect("edge a-b");
    daemon
        .plan_add_edge("fold-b", "fold-c")
        .await
        .expect("edge b-c");
    daemon
        .plan_add_edge("fold-c", "live-d")
        .await
        .expect("edge c-d");
    let cycle = daemon.plan_add_edge("live-d", "fold-a").await;
    assert!(cycle.is_err(), "cycles are rejected");
    for id in ["fold-a", "fold-b", "fold-c"] {
        mark_done(&daemon, id).await;
    }

    // Per-node revisions: editing an unrelated node never moves the selected nodes' revisions.
    let live_d_revision = node_revision(&daemon, "live-d");
    let fold_revisions = ["fold-a", "fold-b", "fold-c"].map(|id| node_revision(&daemon, id));
    let edit = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("live-d"), live_d_revision),
                patch_ref: Some(v1::Ref {
                    kind: "owner".into(),
                    id: ids::AGENT_CLIENT.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("edit");
    assert_accepted(&edit);
    let stale_edit = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("live-d"), live_d_revision),
                patch_ref: Some(v1::Ref {
                    kind: "owner".into(),
                    id: "someone".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("stale edit");
    assert_rejected(&stale_edit, IssueCode::RevisionConflict);
    assert_eq!(
        ["fold-a", "fold-b", "fold-c"].map(|id| node_revision(&daemon, id)),
        fold_revisions
    );
    let selection = || ["fold-a", "fold-b", "fold-c"].map(|id| (id, node_revision(&daemon, id)));

    // Unsettled effect claim blocks the whole fold.
    daemon
        .claim_effect("effect-fold-b-cleanup", "fold-b")
        .await
        .expect("claim");
    let rejected = daemon
        .submit(&owner(), compact("milestone-02", &selection()))
        .await
        .expect("compact");
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert_eq!(
        rejected
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("effect_ledger")
    );
    assert_eq!(
        daemon
            .settle_effect("effect-fold-b-cleanup", "obs-1", "ok")
            .await
            .expect("settle"),
        SettleOutcome::Settled
    );

    // Active file grant blocks the fold.
    let grant = daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node("fold-a"), 0),
                repo_id: "atlas-app".into(),
                ownership_version: 0,
                paths: vec!["./src//delivery/eta.rs".into()],
                batch_ref: None,
            },
        )
        .await
        .expect("grant");
    assert_accepted(&grant);
    let conflicting = daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node(ids::NODE_FALLBACK_MARKER), 0),
                repo_id: "atlas-app".into(),
                ownership_version: 0,
                paths: vec![
                    "src/location/stream.rs".into(),
                    "src/delivery/other.rs".into(),
                ],
                batch_ref: None,
            },
        )
        .await
        .expect("conflicting grant");
    assert_rejected(&conflicting, IssueCode::GateBlocked);
    assert!(
        daemon.read(|s| s
            .get::<v1::FileLock>("atlas-app:src/delivery/other.rs")
            .is_none()),
        "all or none"
    );
    let rejected = daemon
        .submit(&owner(), compact("milestone-02", &selection()))
        .await
        .expect("compact");
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert_eq!(
        rejected
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("file_locks")
    );
    let released = daemon
        .submit(
            &owner(),
            v1::ReleaseFilesRequest {
                meta: meta(node("fold-a"), 0),
                grant_ref: grant.result.clone(),
                repo_id: String::new(),
                ownership_version: 0,
            },
        )
        .await
        .expect("release");
    assert_accepted(&released);

    // Active runtime lease blocks the fold.
    let lease = daemon
        .submit(
            &owner(),
            v1::AcquireLeaseRequest {
                meta: meta(local(), 0),
                resource_key: "cargo-build".into(),
                holder_id: "fold-c".into(),
                slots: 1,
                phase: None,
                plan_node_id: String::new(),
            },
        )
        .await
        .expect("lease");
    assert_accepted(&lease);
    let rejected = daemon
        .submit(&owner(), compact("milestone-02", &selection()))
        .await
        .expect("compact");
    assert_eq!(
        rejected
            .issue
            .as_ref()
            .and_then(|i| i.blockers.as_ref())
            .map(|b| b.kind.as_str()),
        Some("leases")
    );
    let lease_ref = lease.result.clone().expect("lease ref");
    let released = daemon
        .submit(
            &owner(),
            v1::ReleaseLeaseRequest {
                meta: meta(local(), 0),
                lease_id: lease_ref.id,
                fence: lease_ref.revision,
            },
        )
        .await
        .expect("release lease");
    assert_accepted(&released);

    // Stale, duplicate or implicit selections are rejected.
    let stale = daemon
        .submit(
            &owner(),
            compact("milestone-02", &[("fold-a", 1), ("fold-b", 2)]),
        )
        .await
        .expect("stale");
    assert_rejected(&stale, IssueCode::RevisionConflict);
    let duplicate = daemon
        .submit(
            &owner(),
            compact("milestone-02", &[selection()[0], selection()[0]]),
        )
        .await
        .expect("dup");
    assert_rejected(&duplicate, IssueCode::InvalidArgument);
    let unverified = daemon
        .submit(
            &owner(),
            compact(
                "milestone-02",
                &[("live-d", node_revision(&daemon, "live-d"))],
            ),
        )
        .await
        .expect("unverified");
    assert_rejected(&unverified, IssueCode::GateBlocked);

    // Clean verified interior folds in one commit.
    let fold_selection = selection();
    let folded = daemon
        .submit(&owner(), compact("milestone-02", &fold_selection))
        .await
        .expect("fold");
    assert_accepted(&folded);
    for id in ["fold-a", "fold-b", "fold-c"] {
        assert!(
            daemon.read(|s| s.get::<v1::PlanNode>(id).is_none()),
            "{id} left live indexes"
        );
    }
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM archived_plan_nodes WHERE milestone_id = 'milestone-02'"
        ),
        3
    );
    let boundary = daemon.read(|s| {
        s.tables
            .edges
            .values()
            .find(|edge| edge.dependent_id == "live-d")
            .map(|edge| edge.prerequisite_id.clone())
    });
    assert_eq!(
        boundary.as_deref(),
        Some("milestone-02"),
        "boundary edge preserved against the milestone"
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM effect_ledger WHERE effect_key = 'effect-fold-b-cleanup' AND target_id = 'fold-b'"
        ),
        1,
        "effect target lookup survives folding"
    );

    // Late completion redelivered twice: one archived observation, no resurrection, no new effect.
    let outbox_before = count(&daemon, "SELECT COUNT(*) FROM outbox");
    let first = daemon
        .settle_effect("effect-fold-b-cleanup", "obs-late", "ok")
        .await
        .expect("late");
    assert_eq!(
        first,
        SettleOutcome::ArchivedObservation { conflicting: false }
    );
    let second = daemon
        .settle_effect("effect-fold-b-cleanup", "obs-late", "ok")
        .await
        .expect("late again");
    assert_eq!(second, SettleOutcome::AlreadyObserved);
    assert_eq!(
        daemon
            .settle_effect("effect-fold-b-cleanup", "obs-1", "ok")
            .await
            .expect("original"),
        SettleOutcome::AlreadyObserved
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM effect_observations WHERE archived = 1"
        ),
        1
    );
    assert!(daemon.read(|s| s.get::<v1::PlanNode>("fold-b").is_none()));
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM outbox"), outbox_before);

    // A claim racing after the fold fails; the milestone cannot be folded twice.
    assert!(
        daemon
            .claim_effect("effect-fold-a-late", "fold-a")
            .await
            .is_err()
    );
    let again = daemon
        .submit(&owner(), compact("milestone-02", &fold_selection))
        .await
        .expect("refold");
    assert_rejected(&again, IssueCode::RevisionConflict);

    // History stays readable by range.
    let range = daemon
        .query_ledger(|conn| {
            akort_daemon_plan_engine::plan_engine::read_milestone_range(conn, "milestone-02", 0, 0)
        })
        .await
        .expect("range");
    let ids: Vec<&str> = range.iter().map(|node| node.node_id.as_str()).collect();
    assert_eq!(ids, ["fold-a", "fold-b", "fold-c"]);
    assert!(
        range
            .iter()
            .zip(&fold_selection)
            .all(|(node, (_, revision))| node.final_revision == *revision)
    );
}

async fn stage_rows<M: prost::Message>(
    daemon: &akort_daemon_runtime::daemon::AkortDaemon,
    purpose: v1::StagePurpose,
    rows: &[M],
) -> v1::Ref {
    let mut body = Vec::new();
    for row in rows {
        row.encode_length_delimited(&mut body).expect("encode row");
    }
    let receipt = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(local(), 0),
                batch_id: rid(),
                purpose: Some(purpose as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&body),
                chunk: body,
                final_chunk: true,
            },
        )
        .await
        .expect("stage batch");
    assert_accepted(&receipt);
    receipt.result.expect("sealed batch ref")
}

#[tokio::test]
async fn compact_plan_supports_staged_selection_blocks_pending_verify_and_guards_archived_ids() {
    let dir = TestDir::new("compact-staged");
    let daemon = open_seeded(&dir, clock());
    for id in ["stage-a", "stage-b"] {
        add_lane(&daemon, id).await;
        mark_done(&daemon, id).await;
    }

    let preconditions = vec![
        v1::NodeRevisionPrecondition {
            node_id: "stage-a".into(),
            expected_revision: node_revision(&daemon, "stage-a"),
        },
        v1::NodeRevisionPrecondition {
            node_id: "stage-b".into(),
            expected_revision: node_revision(&daemon, "stage-b"),
        },
    ];
    let wrong_purpose = stage_rows(&daemon, v1::StagePurpose::MessageBody, &preconditions).await;
    let bad_compact = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-staged"), 0),
                milestone_id: "milestone-staged".into(),
                selection: vec![],
                selection_ref: Some(wrong_purpose),
            },
        )
        .await
        .expect("wrong purpose");
    assert_rejected(&bad_compact, IssueCode::InvalidArgument);

    let staged_ref = stage_rows(
        &daemon,
        v1::StagePurpose::PlanCompactSelection,
        &preconditions,
    )
    .await;

    let verify_stage_a = || async {
        let verify = daemon
            .submit(
                &owner(),
                v1::PlanVerifyLaneRequest {
                    meta: meta(node("stage-a"), 0),
                    head_sha: "abc1234abc1234abc1234abc1234abc1234abc12".into(),
                    baseline_ref: Some(v1::Ref {
                        kind: "baselines".into(),
                        id: "0123456789abcdef0123456789abcdef01234567".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("verify lane");
        assert_accepted(&verify);
        verify.result.as_ref().expect("attestation ref").id.clone()
    };
    let attempt_id = verify_stage_a().await;

    let pending_blocked = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-staged"), 0),
                milestone_id: "milestone-staged".into(),
                selection: vec![],
                selection_ref: Some(staged_ref.clone()),
            },
        )
        .await
        .expect("compact while verify pending");
    assert_rejected(&pending_blocked, IssueCode::GateBlocked);

    daemon
        .record_verification("stage-a", &attempt_id, false)
        .await
        .expect("record failed verify");
    let failed_blocked = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-staged"), 0),
                milestone_id: "milestone-staged".into(),
                selection: vec![],
                selection_ref: Some(staged_ref.clone()),
            },
        )
        .await
        .expect("compact while verify failed");
    assert_rejected(&failed_blocked, IssueCode::GateBlocked);

    daemon
        .record_verification("stage-a", &attempt_id, true)
        .await
        .expect_err("a settled attempt never settles again");
    let retry_attempt_id = verify_stage_a().await;
    assert_ne!(retry_attempt_id, attempt_id, "a retry is a new attempt");
    daemon
        .record_verification("stage-a", &retry_attempt_id, true)
        .await
        .expect("record passed verify");

    let review_blocker = daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(node("stage-b"), node_revision(&daemon, "stage-b")),
                reviewed_sha: "abc1234".into(),
                review_slot_id: "slot-stage-b".into(),
                review_generation: 0,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::RequestChanges as i32),
                    blocking_findings: vec![v1::FindingInput {
                        severity: Some(v1::Severity::P0 as i32),
                        summary: "must resolve before fold".into(),
                        affected_node_id: "stage-b".into(),
                        evidence_ref: None,
                        anchors: vec![],
                        code_kind: None,
                        silent_false_pass: false,
                    }],
                    follow_ups: vec![],
                    batch_ref: None,
                }),
            },
        )
        .await
        .expect("review submit");
    assert_accepted(&review_blocker);

    let preconditions_updated = vec![
        v1::NodeRevisionPrecondition {
            node_id: "stage-a".into(),
            expected_revision: node_revision(&daemon, "stage-a"),
        },
        v1::NodeRevisionPrecondition {
            node_id: "stage-b".into(),
            expected_revision: node_revision(&daemon, "stage-b"),
        },
    ];
    let updated_ref = stage_rows(
        &daemon,
        v1::StagePurpose::PlanCompactSelection,
        &preconditions_updated,
    )
    .await;
    let finding_blocked = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-staged"), 0),
                milestone_id: "milestone-staged".into(),
                selection: vec![],
                selection_ref: Some(updated_ref.clone()),
            },
        )
        .await
        .expect("compact with open P0 finding");
    assert_rejected(&finding_blocked, IssueCode::GateBlocked);

    let finding_id = daemon.read(|s| {
        s.tables
            .findings
            .iter()
            .find(|(_, f)| f.lane_id == "stage-b")
            .map(|(id, _)| id.clone())
            .expect("blocking finding")
    });
    // Wave 3C: a finding is triaged before it can be resolved.
    let triaged = daemon
        .submit(
            &owner(),
            v1::TriageFindingRequest {
                meta: meta(entity(&finding_id), finding_revision(&daemon, &finding_id)),
                disposition: Some(v1::TriageDisposition::FixNow as i32),
                reason: None,
                revisit_when: None,
                assignee: Some(ids::AGENT_EVENTS.into()),
                prerequisite: None,
            },
        )
        .await
        .expect("triage finding");
    assert_accepted(&triaged);
    let resolved = daemon
        .submit(
            &owner(),
            v1::UpdateFindingRequest {
                meta: meta(entity(&finding_id), finding_revision(&daemon, &finding_id)),
                state: Some(v1::FindingState::Resolved as i32),
                evidence_ref: None,
            },
        )
        .await
        .expect("resolve finding");
    assert_accepted(&resolved);
    let refolded_ref = stage_rows(
        &daemon,
        v1::StagePurpose::PlanCompactSelection,
        &[
            v1::NodeRevisionPrecondition {
                node_id: "stage-a".into(),
                expected_revision: node_revision(&daemon, "stage-a"),
            },
            v1::NodeRevisionPrecondition {
                node_id: "stage-b".into(),
                expected_revision: node_revision(&daemon, "stage-b"),
            },
        ],
    )
    .await;

    let folded = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-staged"), 0),
                milestone_id: "milestone-staged".into(),
                selection: vec![],
                selection_ref: Some(refolded_ref),
            },
        )
        .await
        .expect("compact with staged selection");
    assert_accepted(&folded);

    let archived_lease = daemon
        .submit(
            &owner(),
            v1::AcquireLeaseRequest {
                meta: meta(local(), 0),
                resource_key: "cargo-build".into(),
                holder_id: "stage-a".into(),
                slots: 1,
                phase: None,
                plan_node_id: String::new(),
            },
        )
        .await
        .expect("lease for archived node");
    assert_rejected(&archived_lease, IssueCode::GateBlocked);

    let recreate = daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: "stage-a".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect_err("recreating archived node id must fail");
    assert_eq!(recreate.code(), tonic::Code::FailedPrecondition);
    assert!(recreate.message().contains("ISSUE_CODE_REVISION_CONFLICT"));
}

fn compact_ref(milestone: &str, selection_ref: v1::Ref) -> v1::CompactPlanRequest {
    v1::CompactPlanRequest {
        meta: meta(entity(milestone), 0),
        milestone_id: milestone.into(),
        selection: vec![],
        selection_ref: Some(selection_ref),
    }
}

fn stage_chunk(
    target: v1::Target,
    batch_id: &str,
    ordinal: u64,
    chunk: Vec<u8>,
    digest: &str,
    final_chunk: bool,
) -> v1::StageBatchRequest {
    v1::StageBatchRequest {
        meta: meta(target, 0),
        batch_id: batch_id.into(),
        purpose: Some(v1::StagePurpose::PlanCompactSelection as i32),
        ordinal,
        digest: digest.into(),
        chunk,
        final_chunk,
    }
}

#[tokio::test]
async fn staged_batches_bind_principal_host_and_target_from_the_first_chunk() {
    let dir = TestDir::new("stage-binding");
    let daemon = open_seeded(&dir, clock());
    for id in ["bind-a", "bind-b"] {
        add_lane(&daemon, id).await;
        mark_done(&daemon, id).await;
    }
    let mut body = Vec::new();
    for id in ["bind-a", "bind-b"] {
        v1::NodeRevisionPrecondition {
            node_id: id.into(),
            expected_revision: node_revision(&daemon, id),
        }
        .encode_length_delimited(&mut body)
        .expect("encode");
    }
    let digest = akort_daemon_kernel::staging::digest(&body);
    let (head, tail) = body.split_at(body.len() / 2);
    let principal_b = akort_daemon_kernel::identity::Actor::new("principal-b", owner().device);
    let batch = rid();

    let first = daemon
        .submit(
            &owner(),
            stage_chunk(
                entity("milestone-x"),
                &batch,
                0,
                head.to_vec(),
                &digest,
                false,
            ),
        )
        .await
        .expect("first chunk");
    assert_accepted(&first);
    let foreign_chunk = daemon
        .submit(
            &principal_b,
            stage_chunk(
                entity("milestone-x"),
                &batch,
                1,
                tail.to_vec(),
                &digest,
                true,
            ),
        )
        .await
        .expect("chunk from another principal");
    assert_rejected(&foreign_chunk, IssueCode::PermissionDenied);
    let retargeted_chunk = daemon
        .submit(
            &owner(),
            stage_chunk(
                entity("milestone-y"),
                &batch,
                1,
                tail.to_vec(),
                &digest,
                true,
            ),
        )
        .await
        .expect("chunk for another target");
    assert_rejected(&retargeted_chunk, IssueCode::PermissionDenied);
    let sealed = daemon
        .submit(
            &owner(),
            stage_chunk(
                entity("milestone-x"),
                &batch,
                1,
                tail.to_vec(),
                &digest,
                true,
            ),
        )
        .await
        .expect("final chunk");
    assert_accepted(&sealed);
    let sealed = sealed.result.expect("sealed ref");

    let other_principal = daemon
        .submit(&principal_b, compact_ref("milestone-x", sealed.clone()))
        .await
        .expect("principal B consumes");
    assert_rejected(&other_principal, IssueCode::PermissionDenied);
    let other_target = daemon
        .submit(&owner(), compact_ref("milestone-y", sealed.clone()))
        .await
        .expect("target Y consumes");
    assert_rejected(&other_target, IssueCode::PermissionDenied);
    assert!(daemon.read(|s| s.get::<v1::PlanNode>("bind-a").is_some()));

    let folded = daemon
        .submit(&owner(), compact_ref("milestone-x", sealed))
        .await
        .expect("bound consumer");
    assert_accepted(&folded);
    assert!(daemon.read(|s| s.get::<v1::PlanNode>("bind-a").is_none()));
}

#[tokio::test]
async fn staged_compaction_selection_is_not_capped_like_inline_rows() {
    let dir = TestDir::new("compact-large");
    let daemon = open_seeded(&dir, clock());
    let total = akort_daemon_authz::selection::MAX_COMPACT_SELECTION + 4;
    let ids: Vec<String> = (0..total).map(|i| format!("bulk-{i:05}")).collect();
    let seeded = ids.clone();
    daemon
        .host(move |tx| {
            for id in seeded {
                tx.internal().nodes.insert(
                    id.clone(),
                    akort_daemon_kernel::state::NodeMeta {
                        mission_id: ids::MISSION_LIVE.into(),
                        done: true,
                        running: false,
                        repo_id: "atlas-app".into(),
                        attestation: None,
                        ownership_version: 0,
                        review_rounds: 0,
                        review_round_override: None,
                        rereview_after_generation: None,
                        last_approve_generation: None,
                        approved_ownership_version: None,
                    },
                );
                tx.put(v1::PlanNode {
                    id,
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    revision: 1,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed bulk lanes");
    let selection: Vec<v1::NodeRevisionPrecondition> = ids
        .iter()
        .map(|id| v1::NodeRevisionPrecondition {
            node_id: id.clone(),
            expected_revision: 1,
        })
        .collect();

    let inline = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("milestone-bulk"), 0),
                milestone_id: "milestone-bulk".into(),
                selection: selection.clone(),
                selection_ref: None,
            },
        )
        .await
        .expect("inline over cap");
    assert_rejected(&inline, IssueCode::InvalidArgument);

    let mut body = Vec::new();
    for row in &selection {
        row.encode_length_delimited(&mut body).expect("encode");
    }
    let staged = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(entity("milestone-bulk"), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::PlanCompactSelection as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&body),
                chunk: body,
                final_chunk: true,
            },
        )
        .await
        .expect("stage selection");
    assert_accepted(&staged);
    let folded = daemon
        .submit(
            &owner(),
            compact_ref("milestone-bulk", staged.result.expect("sealed")),
        )
        .await
        .expect("staged compact");
    assert_accepted(&folded);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM archived_plan_nodes WHERE milestone_id = 'milestone-bulk'"
        ),
        total as i64
    );
}

#[tokio::test]
async fn run_ready_enforces_pause_and_prerequisite_gates() {
    let dir = TestDir::new("run-ready-gates");
    let daemon = open_seeded(&dir, clock());

    for (id, owner_id) in [
        ("rr-a", ids::AGENT_CLIENT),
        ("rr-b", ids::AGENT_REPLAY_TESTS),
    ] {
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: id.into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    owner: owner_id.into(),
                    ..Default::default()
                },
            )
            .await
            .expect("add node");
    }
    daemon
        .plan_add_edge("rr-a", "rr-b")
        .await
        .expect("edge rr-a -> rr-b");

    // Pause mission: RunReady must be rejected with GateBlocked.
    let mission_rev = daemon
        .read(|s| {
            s.get::<v1::Mission>(ids::MISSION_LIVE)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
        })
        .expect("mission rev");
    let pause = daemon
        .submit(
            &owner(),
            v1::PauseTreeRequest {
                meta: meta(mission(ids::MISSION_LIVE), mission_rev),
            },
        )
        .await
        .expect("pause");
    assert_accepted(&pause);
    let paused_run = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "rr-a".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run while paused");
    assert_rejected(&paused_run, IssueCode::GateBlocked);

    let paused_rev = daemon
        .read(|s| {
            s.get::<v1::Mission>(ids::MISSION_LIVE)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
        })
        .expect("paused rev");
    let resume = daemon
        .submit(
            &owner(),
            v1::ResumeTreeRequest {
                meta: meta(mission(ids::MISSION_LIVE), paused_rev),
            },
        )
        .await
        .expect("resume");
    assert_accepted(&resume);

    // Stage selection of [rr-a, rr-b]: only rr-a is ready because rr-b waits on rr-a.
    let mut selection_body = Vec::new();
    for id in ["rr-a", "rr-b"] {
        v1::NodeRevisionPrecondition {
            node_id: id.into(),
            expected_revision: node_revision(&daemon, id),
        }
        .encode_length_delimited(&mut selection_body)
        .expect("encode");
    }
    let staged = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::RunSelection as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&selection_body),
                chunk: selection_body,
                final_chunk: true,
            },
        )
        .await
        .expect("stage run selection");
    assert_accepted(&staged);

    let launched = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: staged.result.clone(),
            },
        )
        .await
        .expect("run ready");
    assert_eq!(phase(&launched), v1::ReceiptPhase::Accepted);
    assert_eq!(launched.revision, 1);
    assert_eq!(node_revision(&daemon, "rr-a"), 3);
    assert_eq!(node_revision(&daemon, "rr-b"), 2);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>(ids::AGENT_CLIENT).and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );

    // Repeating RunReady for rr-b before rr-a finishes launches 0 nodes.
    let blocked_b = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "rr-b".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run rr-b early");
    assert_eq!(blocked_b.revision, 0);

    mark_done(&daemon, "rr-a").await;
    let launched_b = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "rr-b".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run rr-b after prereq done");
    assert_eq!(launched_b.revision, 1);
    assert_eq!(node_revision(&daemon, "rr-b"), 3);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Agent>(ids::AGENT_REPLAY_TESTS)
            .and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );
}

#[tokio::test]
async fn watch_pr_approve_pr_head_sha_fence_and_review_threads() {
    let dir = TestDir::new("pr-commands");
    let daemon = open_seeded(&dir, clock());

    let watched = daemon
        .submit(
            &owner(),
            v1::WatchPrRequest {
                meta: meta(entity(ids::PR_248), 0),
                enabled: true,
            },
        )
        .await
        .expect("watch pr");
    assert_accepted(&watched);
    assert_eq!(
        daemon.read(|s| s.get::<v1::PullRequest>(ids::PR_248).map(|p| p.watched)),
        Some(true)
    );

    let unwatched = daemon
        .submit(
            &owner(),
            v1::WatchPrRequest {
                meta: meta(entity(ids::PR_248), 0),
                enabled: false,
            },
        )
        .await
        .expect("unwatch pr");
    assert_accepted(&unwatched);
    assert_eq!(
        daemon.read(|s| s.get::<v1::Watcher>(ids::WATCHER_PRS).map(|w| w.enabled)),
        Some(false)
    );
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Agent>(ids::AGENT_PR_WATCH)
            .and_then(|a| a.state)),
        Some(v1::AgentState::Stopped as i32)
    );

    let stale_approve = daemon
        .submit(
            &owner(),
            v1::ApprovePrRequest {
                meta: meta(entity(ids::PR_248), 0),
                head_sha: "deadbeef".into(),
            },
        )
        .await
        .expect("stale approve");
    assert_rejected(&stale_approve, IssueCode::RevisionConflict);
    assert_eq!(
        stale_approve
            .issue
            .as_ref()
            .and_then(|i| i.winner.as_ref())
            .map(|w| w.id.as_str()),
        Some(ids::PR_248)
    );

    let approved = daemon
        .submit(
            &owner(),
            v1::ApprovePrRequest {
                meta: meta(entity(ids::PR_248), 0),
                head_sha: ids::HEAD_248.into(),
            },
        )
        .await
        .expect("approve pr");
    assert_accepted(&approved);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::PullRequest>(ids::PR_248)
            .and_then(|p| p.approved_head_sha.clone())),
        Some(ids::HEAD_248.into())
    );

    // ReviewThread: stale head_sha rejected with StaleTurn, valid Reply increments comment_count, ResolveThread updates PR unresolved_count.
    let stale_reply = daemon
        .submit(
            &owner(),
            v1::ReplyRequest {
                meta: meta(entity("thread-193-1"), 0),
                thread_id: "thread-193-1".into(),
                head_sha: "wrong-sha".into(),
                message_ref: Some(v1::Ref {
                    kind: "messages".into(),
                    id: "Addressed in latest commit".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("stale reply");
    assert_rejected(&stale_reply, IssueCode::StaleTurn);

    let replied = daemon
        .submit(
            &owner(),
            v1::ReplyRequest {
                meta: meta(entity("thread-193-1"), 0),
                thread_id: "thread-193-1".into(),
                head_sha: "4e7a913".into(),
                message_ref: Some(v1::Ref {
                    kind: "messages".into(),
                    id: "Addressed in latest commit".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("reply");
    assert_accepted(&replied);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::ReviewThread>("thread-193-1")
            .map(|t| t.comment_count)),
        Some(3)
    );

    let resolved = daemon
        .submit(
            &owner(),
            v1::ResolveThreadRequest {
                meta: meta(entity("thread-193-1"), 0),
                thread_id: "thread-193-1".into(),
                resolved: true,
            },
        )
        .await
        .expect("resolve thread");
    assert_accepted(&resolved);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::ReviewThread>("thread-193-1")
            .map(|t| t.resolved)),
        Some(true)
    );
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::PullRequest>(ids::PR_193)
            .map(|p| p.unresolved_count)),
        Some(0)
    );
}
